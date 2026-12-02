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
    arg_u64, handle_rpc, wait_for_output, ToolBackend, READ_TIMEOUT_CAP_MS,
};
use crate::serial::{base64_decode, base64_encode, EventSink};
use crate::session::{SessionManager, SessionState};

/// Everything a tool call can touch: the app's session manager plus the
/// mirror buffers that turn channel events into readable output.
pub struct McpState {
    pub mgr: Arc<SessionManager>,
    sessions: Mutex<HashMap<u32, McpSession>>,
}

impl McpState {
    pub fn new(mgr: Arc<SessionManager>) -> Self {
        Self {
            mgr,
            sessions: Mutex::new(HashMap::new()),
        }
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

impl<'a> ToolBackend for ToolDispatch<'a> {
    fn serial_list(&self) -> Result<serde_json::Value, String> {
        Ok(serde_json::to_value(crate::serial::serial_list()).unwrap())
    }

    fn serial_open(&self, args: &serde_json::Value) -> Result<serde_json::Value, String> {
        let port = args
            .get("port")
            .and_then(|v| v.as_str())
            .ok_or("missing port")?;
        let parsed = json!({
            "port": port,
            "baud_rate": arg_u64(args, "baud_rate").unwrap_or(115200),
            "data_bits": arg_u64(args, "data_bits").unwrap_or(8),
            "stop_bits": arg_u64(args, "stop_bits").unwrap_or(1),
            "parity": args.get("parity").and_then(|v| v.as_str()).unwrap_or("none"),
            "label": args.get("label").and_then(|v| v.as_str()).unwrap_or(""),
        });
        let a: crate::serial::SerialOpenArgs = serde_json::from_value(parsed)
            .map_err(|e| format!("bad args: {e}"))?;
        let label = a
            .label
            .clone()
            .unwrap_or_else(|| format!("{} @ {}", a.port, a.baud_rate));
        let sink = Arc::new(MirrorSink { sess: McpSession::new() });
        let sess = sink.sess.clone();
        let id = crate::serial::serial_open_impl(&self.state.mgr, a, sink)?;
        self.state.mirror_insert(id, sess);
        Ok(json!({ "session_id": id, "label": label }))
    }

    fn telnet_open(&self, args: &serde_json::Value) -> Result<serde_json::Value, String> {
        let host = args
            .get("host")
            .and_then(|v| v.as_str())
            .ok_or("missing host")?;
        let parsed = json!({
            "host": host,
            "port": arg_u64(args, "port").unwrap_or(23),
            "label": args.get("label").and_then(|v| v.as_str()).unwrap_or(""),
        });
        let a: crate::telnet::TelnetOpenArgs =
            serde_json::from_value(parsed).map_err(|e| format!("bad args: {e}"))?;
        let label = a
            .label
            .clone()
            .unwrap_or_else(|| format!("telnet {}", a.host));
        let sink = Arc::new(MirrorSink { sess: McpSession::new() });
        let sess = sink.sess.clone();
        // Blocking connect (up to 5s): tool calls come from our HTTP worker
        // threads, dedicated per connection, so a bounded block here is fine.
        let id = crate::telnet::telnet_open_impl(&self.state.mgr, a, sink)?;
        self.state.mirror_insert(id, sess);
        Ok(json!({ "session_id": id, "label": label }))
    }

    fn session_list(&self) -> Result<serde_json::Value, String> {
        let infos = self.state.mgr.list();
        let out: Vec<_> = infos
            .iter()
            .map(|i| {
                let st = match i.state {
                    SessionState::Connecting => "connecting",
                    SessionState::Open => "open",
                    SessionState::Closed => "closed",
                    SessionState::Error => "error",
                };
                json!({
                    "id": i.id,
                    "kind": i.kind,
                    "label": i.label,
                    "state": st,
                })
            })
            .collect();
        Ok(json!(out))
    }

    fn session_write(&self, args: &serde_json::Value) -> Result<serde_json::Value, String> {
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
        let q = crate::serial::PORT_REGISTRY
            .lock()
            .unwrap()
            .get(&id)
            .cloned();
        if let Some(entry) = q {
            let entry = entry.lock().unwrap();
            entry
                .write_tx
                .try_send(data)
                .map_err(|e| format!("队列写入失败: {e}"))?;
            return Ok(json!({ "ok": true }));
        }
        let q = crate::telnet::TELNET_REGISTRY.lock().unwrap().get(&id).cloned();
        if let Some(tx) = q {
            tx.try_send(data).map_err(|e| format!("队列写入失败: {e}"))?;
            return Ok(json!({ "ok": true }));
        }
        Err(not_found(id))
    }

    fn session_read(&self, args: &serde_json::Value) -> Result<serde_json::Value, String> {
        let id = arg_u64(args, "id").ok_or("missing id")? as u32;
        let timeout_ms = arg_u64(args, "timeout_ms")
            .unwrap_or(1000)
            .min(READ_TIMEOUT_CAP_MS);
        let after = arg_u64(args, "after").unwrap_or(0);
        let sess = self.state.mirror(id).ok_or_else(|| not_found(id))?;
        let snap = wait_for_output(&sess, after, Duration::from_millis(timeout_ms));
        let (offset, skipped, bytes) = snap.read_from(after);
        Ok(json!({
            "bytes_b64": base64_encode(&bytes),
            "text": String::from_utf8_lossy(&bytes),
            "offset": offset,
            "skipped": skipped,
            "state": snap.state,
            "reason": snap.close_reason,
        }))
    }

    fn session_close(&self, args: &serde_json::Value) -> Result<serde_json::Value, String> {
        let id = arg_u64(args, "id").ok_or("missing id")? as u32;
        // Retire write queues first (same order as the GUI path), then tell
        // the IO loop to stop; the loop's final state event marks the mirror
        // closed before we drop it. If the loop is already gone, close is a
        // no-op that still reports ok.
        crate::serial::PORT_REGISTRY.lock().unwrap().remove(&id);
        crate::telnet::TELNET_REGISTRY.lock().unwrap().remove(&id);
        let closed = self.state.mgr.close(id);
        Ok(json!({ "ok": true, "closed": closed }))
    }
}
