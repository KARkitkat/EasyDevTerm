//! MCP server: expose serial/telnet sessions to local AI clients over
//! Streamable HTTP (POST /mcp, single JSON response, no SSE - the stateless
//! subset of the spec). Hand-rolled like everything else here; pure logic
//! (buffer, JSON-RPC dispatch) lives in mcp_core.rs, which hosttest tests.

use std::collections::HashMap;
use std::io::{Read as _, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;

pub use crate::mcp_core::McpSession;
use crate::mcp_core::{
    arg_u64, handle_rpc, normalize_newlines, read_advance, read_collect, strip_ansi, ToolBackend,
    SessionBuffer, READ_TIMEOUT_CAP_MS,
};
use crate::serial::{base64_decode, EventSink};
use crate::session::{SessionManager, SessionState};

/// A pending open request the frontend should execute (UI-delegated open):
/// the GUI creates the tab via its normal openTelnet/openSerial path, so the
/// session looks exactly like a user-made one.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpOpenReq {
    pub req_id: u64,
    pub kind: String, // "serial" | "telnet"
    pub host: String, // telnet: hostname; serial: port name
    pub port: u16,    // telnet: tcp port (0 for serial)
    pub baud: u32,    // serial: baud rate (0 for telnet)
}

type OpenResultTx = std::sync::mpsc::SyncSender<Result<u32, String>>;

/// Everything a tool call can touch: the app's session manager plus the
/// mirror buffers that turn channel events into readable output.
pub struct McpState {
    pub mgr: Arc<SessionManager>,
    sessions: Mutex<HashMap<u32, McpSession>>,
    /// Open requests waiting for the frontend to claim and execute.
    pending: Mutex<HashMap<u64, McpOpenReq>>,
    /// Claimed-but-unreported requests (result channel parked here).
    claimed: Mutex<HashMap<u64, OpenResultTx>>,
    next_req: std::sync::atomic::AtomicU64,
}

impl McpState {
    pub fn new(mgr: Arc<SessionManager>) -> Self {
        Self {
            mgr,
            sessions: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            claimed: Mutex::new(HashMap::new()),
            next_req: std::sync::atomic::AtomicU64::new(1),
        }
    }

    /// Enqueue an open request and wait (bounded) for the frontend to run it
    /// through the GUI path. Returns the new session id or the GUI's error.
    pub fn request_open(
        &self,
        kind: &str,
        host: &str,
        port: u16,
        baud: u32,
    ) -> Result<u32, String> {
        let req_id = self
            .next_req
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.pending.lock().unwrap().insert(
            req_id,
            McpOpenReq {
                req_id,
                kind: kind.into(),
                host: host.into(),
                port,
                baud,
            },
        );
        self.claimed.lock().unwrap().insert(req_id, tx);
        const OPEN_WAIT: Duration = Duration::from_secs(10);
        match rx.recv_timeout(OPEN_WAIT) {
            Ok(r) => r,
            Err(_) => {
                // Timed out: drop the parked channel so a late mcp_open_done
                // is a no-op, and make sure neither map holds the entry.
                self.claimed.lock().unwrap().remove(&req_id);
                self.pending.lock().unwrap().remove(&req_id);
                Err(format!(
                    "打开请求超时(UI 未响应, {OPEN_WAIT:?});稍后可用 session_list 查看是否实际已建立"
                ))
            }
        }
    }

    /// Frontend claim: take all pending requests (they move to `claimed`,
    /// where the result channels are parked).
    pub fn take_pending(&self) -> Vec<McpOpenReq> {
        let mut pending = self.pending.lock().unwrap();
        let reqs: Vec<McpOpenReq> = pending.values().cloned().collect();
        pending.clear();
        reqs
    }

    /// Frontend reports the outcome of a claimed open. Unknown req_id (e.g.
    /// after a timeout) is silently dropped.
    pub fn finish_open(&self, req_id: u64, result: Result<u32, String>) {
        if let Some(tx) = self.claimed.lock().unwrap().remove(&req_id) {
            let _ = tx.send(result);
        }
    }

    /// Session ids with recent AI activity (touched within the decay
    /// window). The frontend badges those tabs; silence lets them fade.
    pub fn session_ids(&self) -> Vec<u32> {
        self.sessions
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, s)| s.is_active())
            .map(|(id, _)| *id)
            .collect()
    }

    fn mirror(&self, id: u32) -> Option<McpSession> {
        self.sessions.lock().unwrap().get(&id).cloned()
    }

    pub fn mirror_insert(&self, id: u32, s: McpSession) {
        self.sessions.lock().unwrap().insert(id, s);
    }
}

/// EventSink that mirrors session events into an McpSession buffer. The
/// session IO loop calls this from its own thread.
pub struct MirrorSink {
    pub sess: McpSession,
}

/// Parse a sink event message (double-JSON-encoded by Channel) into its
/// event object.
fn parse_event(msg: &str) -> Option<serde_json::Value> {
    let inner: serde_json::Value = serde_json::from_str(msg).ok()?;
    match inner {
        serde_json::Value::String(s) => serde_json::from_str(&s).ok(),
        v => Some(v),
    }
}

impl EventSink for MirrorSink {
    fn send(&self, msg: String) {
        let Some(ev) = parse_event(&msg) else { return };
        match ev.get("event").and_then(|v| v.as_str()) {
            Some("data") => {
                if let Some(b64) = ev.get("bytes").and_then(|v| v.as_str()) {
                    if let Some(bytes) = base64_decode(b64) {
                        self.sess.push_data(&bytes);
                    }
                }
            }
            Some("state") => {
                let state = ev.get("state").and_then(|v| v.as_str()).unwrap_or("");
                let reason = ev.get("reason").and_then(|v| v.as_str()).unwrap_or("");
                match state {
                    "open" => self.sess.set_state("open", ""),
                    "closed" | "error" => self.sess.set_state(state, reason),
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

/// GUI path: forward everything to the frontend Channel AND feed the MCP
/// mirror, so sessions opened in the UI are readable by AI clients too.
pub struct TeeSink {
    pub channel: crate::serial::ChannelSink,
    pub mirror: McpSession,
}

impl EventSink for TeeSink {
    fn send(&self, msg: String) {
        self.channel.send(msg.clone());
        if let Some(ev) = parse_event(&msg) {
            match ev.get("event").and_then(|v| v.as_str()) {
                Some("data") => {
                    if let Some(b64) = ev.get("bytes").and_then(|v| v.as_str()) {
                        if let Some(bytes) = base64_decode(b64) {
                            self.mirror.push_data(&bytes);
                        }
                    }
                }
                Some("state") => {
                    let state = ev.get("state").and_then(|v| v.as_str()).unwrap_or("");
                    let reason = ev.get("reason").and_then(|v| v.as_str()).unwrap_or("");
                    match state {
                        "open" => self.mirror.set_state("open", ""),
                        "closed" | "error" => self.mirror.set_state(state, reason),
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }
}

/// Raw HTTP request pieces we care about.
struct Req {
    path: String,
    authorization: Option<String>,
    body: Vec<u8>,
}

/// Read one HTTP request off a blocking stream.
const BODY_CAP: usize = 2 * 1024 * 1024;

fn read_request(stream: &mut std::net::TcpStream) -> Option<Req> {
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .ok();
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 4096];
    // Headers end at \r\n\r\n.
    let hdr_end = loop {
        match stream.read(&mut tmp) {
            Ok(0) => return None,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(p) = find_subsequence(&buf, b"\r\n\r\n") {
                    break p;
                }
                if buf.len() > 64 * 1024 {
                    return None;
                }
            }
            Err(_) => return None,
        }
    };
    let headers = String::from_utf8_lossy(&buf[..hdr_end]);
    let mut lines = headers.lines();
    // Request line: METHOD /path HTTP/x.y
    let req_line = lines.next()?;
    let path = req_line.split_whitespace().nth(1)?.to_string();
    let mut content_length = 0usize;
    let mut authorization = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim();
            let v = v.trim();
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("authorization") {
                authorization = Some(v.to_string());
            }
        }
    }
    if content_length > BODY_CAP {
        return None;
    }
    let mut body = buf[hdr_end + 4..].to_vec();
    while body.len() < content_length {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => body.extend_from_slice(&tmp[..n]),
            Err(_) => return None,
        }
    }
    body.truncate(content_length);
    Some(Req {
        path,
        authorization,
        body,
    })
}

fn find_subsequence(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn http_response(status: &str, body: &str, extra: &[(&str, &str)]) -> Vec<u8> {
    let mut s = format!(
        "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        status,
        body.len()
    );
    for (k, v) in extra {
        s.push_str(k);
        s.push_str(": ");
        s.push_str(v);
        s.push_str("\r\n");
    }
    s.push_str("\r\n");
    s.push_str(body);
    s.into_bytes()
}

/// Reflects whether a listener is currently bound (drives the settings UI).
pub static MCP_LISTENING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The watcher's view of `mcp_enabled` - lets `mcp_status` tell "starting"
/// (desired on, not yet bound) apart from "off".
pub static MCP_DESIRED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Last bind failure message, empty when none. Cleared on the next
/// bind/unbind attempt so the settings panel can show why the port is down.
pub static MCP_LAST_ERROR: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// Settings-panel status: ("on" | "starting" | "off" | "failed", detail).
/// Exposed as a command via the wrapper in lib.rs.
pub fn mcp_status() -> (String, String) {
    let on = MCP_LISTENING.load(std::sync::atomic::Ordering::Relaxed);
    let desired = MCP_DESIRED.load(std::sync::atomic::Ordering::Relaxed);
    let err = MCP_LAST_ERROR.lock().unwrap().clone();
    let state = if on {
        "on"
    } else if desired {
        if err.is_empty() { "starting" } else { "failed" }
    } else {
        "off"
    };
    (state.to_string(), err)
}

/// One nonblocking accept attempt; spawns a worker thread on success. The
/// watcher loop in lib.rs calls this every tick while the service is enabled.
pub fn poll_accept(listener: &TcpListener, state: Arc<McpState>, token: &str) {
    match listener.accept() {
        Ok((stream, _)) => {
            let _ = stream.set_nonblocking(false);
            let token = token.to_string();
            std::thread::spawn(move || handle_stream(&state, &token, stream));
        }
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
        Err(e) => log::debug!("MCP: accept error: {e}"),
    }
}

/// Serve one connection. `Connection: close`: exactly one request per
/// connection. Body cap keeps a runaway client honest.
fn handle_stream(state: &Arc<McpState>, token: &str, mut stream: std::net::TcpStream) {
    let Some(req) = read_request(&mut stream) else {
        let _ = stream.write_all(&http_response("400 Bad Request", "{}", &[]));
        return;
    };
    if !req.path.starts_with("/mcp") {
        let _ = stream.write_all(&http_response("404 Not Found", "{}", &[]));
        return;
    }
    // Optional shared secret: when set, every request must carry it.
    if !token.is_empty()
        && req.authorization.as_deref() != Some(&format!("Bearer {token}"))
    {
        let _ = stream.write_all(&http_response(
            "401 Unauthorized",
            "{}",
            &[("WWW-Authenticate", "Bearer")],
        ));
        return;
    }
    let resp = match handle_conn(state, &req.body) {
        Ok(Some(v)) => http_response("200 OK", &v.to_string(), &[]),
        Ok(None) => http_response("202 Accepted", "", &[]),
        Err((code, msg)) => {
            let status = if code == -32700 || code == -32600 {
                "400 Bad Request"
            } else {
                "200 OK" // JSON-RPC app errors ride on HTTP 200
            };
            let body = json!({ "jsonrpc": "2.0", "id": null, "error": {
                "code": code, "message": msg } }).to_string();
            http_response(status, &body, &[])
        }
    };
    let _ = stream.write_all(&resp);
}

/// Handle one request body. Ok(None) = notification, no response body.
fn handle_conn(
    state: &Arc<McpState>,
    body: &[u8],
) -> Result<Option<serde_json::Value>, (i64, String)> {
    let msg: serde_json::Value =
        serde_json::from_slice(body).map_err(|e| (-32700, format!("parse error: {e}")))?;
    // Batch requests were dropped in protocol revision 2025-06-18; we accept
    // a single object only, like most servers.
    let method = msg
        .get("method")
        .and_then(|v| v.as_str())
        .ok_or((-32600, "not a request: missing method".to_string()))?;
    let params = msg.get("params").cloned().unwrap_or(json!({}));
    let id = msg.get("id").cloned();
    // Notifications (no id) get no response.
    if id.is_none() {
        return Ok(None);
    }
    let result = handle_rpc(&ToolDispatch { state }, method, params)
        .map_err(|e| (e["code"].as_i64().unwrap_or(-32603), e["message"].as_str().unwrap_or("internal error").to_string()))?;
    Ok(Some(
        json!({ "jsonrpc": "2.0", "id": id, "result": result }),
    ))
}

/// The real backend: wires tool JSON args to session-manager calls.
struct ToolDispatch<'a> {
    state: &'a Arc<McpState>,
}

fn not_found(id: u32) -> String {
    format!("session not found: {id}")
}

/// Shared cleanup for AI-facing output (session_read and session_write's
/// wait_ms collection): ANSI off, CRLF -> LF, plus the same conditional
/// footnotes for close/buffer-drop. `explicit_after` = the caller pinned its
/// own read position (replay); it knows its position, so the skipped
/// footnote keys on the drop alone for it, on the cursor otherwise.
fn format_read_text(snap: &SessionBuffer, bytes: &[u8], explicit_after: bool) -> String {
    let mut text = normalize_newlines(&strip_ansi(bytes));
    if snap.state == "closed" || snap.state == "error" {
        let reason = if snap.close_reason.is_empty() { "unknown" } else { &snap.close_reason };
        text.push_str(&format!("\n[devterm: session {} ({reason})]", snap.state));
    }
    let window_start = snap.total - snap.len() as u64;
    if snap.dropped > 0 && (explicit_after || snap.cursor > window_start) {
        text.push_str(&format!(
            "\n[devterm: skipped {} bytes (buffer cap)]",
            snap.dropped
        ));
    }
    text
}

impl<'a> ToolBackend for ToolDispatch<'a> {
    fn serial_list(&self) -> Result<String, String> {
        let ports = crate::serial::serial_list();
        // One port per line: NAME  kind  desc  vid/pid(十六进制)
        let mut out = String::new();
        for p in ports {
            out.push_str(&p.name);
            out.push_str("  ");
            out.push_str(&p.kind);
            if let Some(d) = &p.desc {
                out.push_str("  ");
                out.push_str(d);
            }
            if let (Some(v), Some(pd)) = (p.vid, p.pid) {
                out.push_str(&format!("  vid={v:04x} pid={pd:04x}"));
            }
            out.push('\n');
        }
        // Trailing newline is noise for a single item; trim once.
        Ok(out.trim_end().to_string())
    }

    fn serial_open(&self, args: &serde_json::Value) -> Result<String, String> {
        let port = args
            .get("port")
            .and_then(|v| v.as_str())
            .ok_or("missing port")?
            .to_string();
        let baud = arg_u64(args, "baud_rate").unwrap_or(115200) as u32;
        // UI-delegated: the frontend opens it through the normal GUI path, so
        // the tab appears in the UI just like a user-made connection.
        let id = self.state.request_open("serial", &port, 0, baud)?;
        Ok(format!("session_id={id}"))
    }

    fn telnet_open(&self, args: &serde_json::Value) -> Result<String, String> {
        let host = args
            .get("host")
            .and_then(|v| v.as_str())
            .ok_or("missing host")?
            .to_string();
        let port = arg_u64(args, "port").unwrap_or(23) as u16;
        // UI-delegated: the frontend opens it through the normal GUI path, so
        // the tab appears in the UI just like a user-made connection.
        let id = self.state.request_open("telnet", &host, port, 0)?;
        Ok(format!("session_id={id}"))
    }

    fn session_list(&self) -> Result<String, String> {
        let infos = self.state.mgr.list();
        // One session per line: ID  kind  label  state
        let mut out = String::new();
        for i in infos {
            let st = match i.state {
                SessionState::Connecting => "connecting",
                SessionState::Open => "open",
                SessionState::Closed => "closed",
                SessionState::Error => "error",
            };
            let kind = match i.kind {
                crate::session::SessionKind::Serial => "serial",
                crate::session::SessionKind::Telnet => "telnet",
                crate::session::SessionKind::Ssh => "ssh",
            };
            out.push_str(&format!("{}  {kind}  {}  {st}\n", i.id, i.label));
        }
        Ok(out.trim_end().to_string())
    }

    fn session_write(&self, args: &serde_json::Value) -> Result<String, String> {
        let id = arg_u64(args, "id").ok_or("missing id")? as u32;
        let data: Vec<u8> = if let Some(b64) = args.get("data_base64").and_then(|v| v.as_str()) {
            base64_decode(b64).ok_or("bad base64")?
        } else if let Some(text) = args.get("data_text").and_then(|v| v.as_str()) {
            let nl = args
                .get("append_newline")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let mut b = text.as_bytes().to_vec();
            if nl && !b.ends_with(b"\n") {
                b.extend_from_slice(b"\r\n");
            }
            b
        } else {
            return Err("need data_text or data_base64".into());
        };
        let wait_ms = arg_u64(args, "wait_ms").unwrap_or(0).min(READ_TIMEOUT_CAP_MS);
        let send = |tx: &std::sync::mpsc::SyncSender<Vec<u8>>| -> Result<(), String> {
            tx.try_send(data.clone()).map_err(|e| format!("队列写入失败: {e}"))
        };
        let q = crate::serial::PORT_REGISTRY
            .lock()
            .unwrap()
            .get(&id)
            .cloned();
        if let Some(entry) = q {
            let entry = entry.lock().unwrap();
            send(&entry.write_tx)?;
        } else {
            let q = crate::telnet::TELNET_REGISTRY.lock().unwrap().get(&id).cloned();
            if let Some(tx) = q {
                send(&tx)?;
            } else {
                return Err(not_found(id));
            }
        }
        self.state.mirror(id).map(|m| m.mark_touched());
        if wait_ms == 0 {
            return Ok("ok".into());
        }
        // wait_ms > 0: collect the window's output into the reply itself.
        // Blocking here is fine: we're on the HTTP worker thread (one per
        // connection), not the Tauri IPC UI thread.
        match self.state.mirror(id) {
            Some(m) => {
                let (snap, bytes) = read_collect(&m, Duration::from_millis(wait_ms));
                if bytes.is_empty() {
                    Ok("ok".into())
                } else {
                    m.mark_touched();
                    Ok(format_read_text(&snap, &bytes, false))
                }
            }
            None => Ok("ok (no mirror buffer; output not collected)".into()),
        }
    }

    fn session_read(&self, args: &serde_json::Value) -> Result<String, String> {
        let id = arg_u64(args, "id").ok_or("missing id")? as u32;
        let timeout_ms = arg_u64(args, "timeout_ms")
            .unwrap_or(1000)
            .min(READ_TIMEOUT_CAP_MS);
        // Omitted after: resume from the server-side cursor (auto-advance).
        let after = arg_u64(args, "after");
        let sess = self.state.mirror(id).ok_or_else(|| not_found(id))?;
        let (snap, bytes) = read_advance(&sess, after, Duration::from_millis(timeout_ms));
        // A read counts as "touched" once it returned any bytes; empty reads
        // (probing) leave the badge off.
        if !bytes.is_empty() {
            sess.mark_touched();
        }
        Ok(format_read_text(&snap, &bytes, after.is_some()))
    }

    fn session_close(&self, args: &serde_json::Value) -> Result<String, String> {
        let id = arg_u64(args, "id").ok_or("missing id")? as u32;
        // Retire write queues first (same order as the GUI path), then tell
        // the IO loop to stop; the loop's final state event marks the mirror
        // closed before we drop it. If the loop is already gone, close is a
        // no-op that still reports ok.
        crate::serial::PORT_REGISTRY.lock().unwrap().remove(&id);
        crate::telnet::TELNET_REGISTRY.lock().unwrap().remove(&id);
        let closed = self.state.mgr.close(id);
        if closed {
            Ok("ok".into())
        } else {
            Ok(format!("ok (session {id} already gone)"))
        }
    }
}
