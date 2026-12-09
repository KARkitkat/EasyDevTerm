//! MCP server pure logic: session output ring buffer + JSON-RPC dispatch.
//! No tauri dependency here: tools/hosttest includes this file by path and
//! runs its unit tests on the host (windows-gnu target can't run tests).

use std::collections::VecDeque;
use std::sync::Condvar;
use std::time::{Duration, Instant};

/// Cap on one session's buffered output. Older bytes are dropped (counted)
/// once the ring would exceed this.
pub const SESSION_BUF_CAP: usize = 256 * 1024;
/// Hard bound for a session_read wait, whatever the caller asked for.
pub const READ_TIMEOUT_CAP_MS: u64 = 10_000;
/// The tab AI badge decays this long after the last AI operation.
pub const AI_ACTIVITY_TIMEOUT_MS: u64 = 30_000;

/// Buffered output of one live session, plus its state as seen by MCP.
/// Readers wait on the condvar; the channel pump pushes and notifies.
///
/// Offsets are ABSOLUTE: `total` counts every byte ever pushed, drops from
/// the front don't shift it. A reader passes `after` = last seen absolute
/// end; if that data was already dropped it gets what remains plus `skipped`.
/// `cursor` is the server-side read position: a read that omits `after`
/// resumes from it and advances it, so AI callers need no bookkeeping.
#[derive(Clone)]
pub struct SessionBuffer {
    bytes: VecDeque<u8>,
    /// Bytes dropped from the front because of the cap.
    pub dropped: u64,
    /// Total bytes ever pushed (absolute end offset).
    pub total: u64,
    /// Server-side read position (absolute); advances on after-less reads.
    pub cursor: u64,
    /// Set when the AI actually touched this session (read past empty or
    /// wrote). The GUI badges only touched sessions - merely being visible
    /// to MCP doesn't count.
    pub touched: bool,
    /// When `touched` was last set (millis, runtime-relative). The GUI lets
    /// the badge decay after AI_ACTIVITY_TIMEOUT_MS of silence.
    pub touched_at_ms: u64,
    /// "connecting" | "open" | "closed" | "error"
    pub state: String,
    /// Why the session ended, when state left open/connecting.
    pub close_reason: String,
}

impl Default for SessionBuffer {
    fn default() -> Self {
        Self {
            bytes: VecDeque::new(),
            dropped: 0,
            total: 0,
            cursor: 0,
            touched: false,
            touched_at_ms: 0,
            state: "connecting".into(),
            close_reason: String::new(),
        }
    }
}

impl SessionBuffer {
    pub fn push(&mut self, data: &[u8]) {
        self.bytes.extend(data.iter().copied());
        self.total += data.len() as u64;
        let overflow = self.bytes.len().saturating_sub(SESSION_BUF_CAP);
        if overflow > 0 {
            self.dropped += overflow as u64;
            self.bytes.drain(..overflow);
        }
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Read from absolute offset `after`. Returns (new absolute end, skipped,
    /// bytes). `skipped` > 0 means data between `after` and the buffer start
    /// was dropped by the cap.
    pub fn read_from(&self, after: u64) -> (u64, u64, Vec<u8>) {
        let avail_from = self.total - self.len() as u64;
        let start = after.max(avail_from);
        if start >= self.total {
            return (self.total, 0, Vec::new());
        }
        let skip = (start - avail_from) as usize;
        let take = self.len() - skip;
        (
            self.total,
            start - after, // requested bytes lost to the cap
            self.bytes.iter().skip(skip).take(take).copied().collect(),
        )
    }
}

/// Shared handle for one MCP-visible session.
#[derive(Clone, Default)]
pub struct McpSession {
    pub inner: std::sync::Arc<(std::sync::Mutex<SessionBuffer>, Condvar)>,
}

impl McpSession {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_data(&self, data: &[u8]) {
        let (lock, cv) = &*self.inner;
        lock.lock().unwrap().push(data);
        cv.notify_all();
    }

    pub fn set_state(&self, state: &str, reason: &str) {
        let (lock, cv) = &*self.inner;
        let mut b = lock.lock().unwrap();
        b.state = state.into();
        b.close_reason = reason.into();
        cv.notify_all();
    }

    /// Mark that the AI actually interacted (badge semantics).
    pub fn mark_touched(&self) {
        let mut b = self.inner.0.lock().unwrap();
        b.touched = true;
        b.touched_at_ms = now_ms();
    }

    pub fn is_touched(&self) -> bool {
        self.inner.0.lock().unwrap().touched
    }

    /// Touched AND the last touch is within the decay window. The frontend
    /// polls this to show/hide the tab AI badge.
    pub fn is_active(&self) -> bool {
        let b = self.inner.0.lock().unwrap();
        b.touched && now_ms().saturating_sub(b.touched_at_ms) <= AI_ACTIVITY_TIMEOUT_MS
    }

    fn snapshot(&self) -> SessionBuffer {
        self.inner.0.lock().unwrap().clone()
    }
}

/// Milliseconds since the first call (process-lifetime monotonic clock).
fn now_ms() -> u64 {
    static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    EPOCH.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// Wait until output past `after` exists or the deadline passes, then return
/// the snapshot (state transitions also wake the waiter).
pub fn wait_for_output(sess: &McpSession, after: u64, timeout: Duration) -> SessionBuffer {
    let (lock, cv) = &*sess.inner;
    let deadline = Instant::now() + timeout;
    let mut guard = lock.lock().unwrap();
    loop {
        if guard.total > after || guard.state == "closed" || guard.state == "error" {
            return guard.clone();
        }
        let now = Instant::now();
        if now >= deadline {
            return guard.clone();
        }
        let _ = cv.wait_timeout(guard, deadline - now).unwrap();
        guard = lock.lock().unwrap();
    }
}

/// Read pending output for the AI: when `after` is None, read from the
/// server-side cursor and advance it (the common case - no bookkeeping for
/// the caller); with an explicit `after`, read from there and leave the
/// cursor alone (replay). Returns the snapshot BEFORE the read plus the raw
/// bytes; text cleanup happens outside the lock.
pub fn read_advance(sess: &McpSession, after: Option<u64>, timeout: Duration) -> (SessionBuffer, Vec<u8>) {
    let (lock, cv) = &*sess.inner;
    let deadline = Instant::now() + timeout;
    let mut guard = lock.lock().unwrap();
    // Wait for data beyond the effective read start (cursor or explicit).
    let mut effective = after.unwrap_or_else(|| guard.cursor);
    loop {
        if guard.total > effective || guard.state == "closed" || guard.state == "error" {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let _ = cv.wait_timeout(guard, deadline - now).unwrap();
        guard = lock.lock().unwrap();
        effective = after.unwrap_or_else(|| guard.cursor);
    }
    let snap_start = guard.total - guard.len() as u64;
    let start = effective.max(snap_start);
    if start >= guard.total {
        if after.is_none() {
            guard.cursor = guard.total;
        }
        return (guard.clone(), Vec::new());
    }
    let skip = (start - snap_start) as usize;
    let take = guard.len() - skip;
    let bytes: Vec<u8> = guard.bytes.iter().skip(skip).take(take).copied().collect();
    if after.is_none() {
        guard.cursor = guard.total;
    }
    (guard.clone(), bytes)
}

/// Collect output for `wait` milliseconds from the server-side cursor:
/// read_advance until the deadline, accumulating bytes. Ends when a read
/// finds nothing - either the window expired untouched, or data already
/// came and a trailing empty read confirms no more is coming (so a fast
/// command's reply isn't stretched to the full window).
pub fn read_collect(sess: &McpSession, wait: Duration) -> (SessionBuffer, Vec<u8>) {
    let deadline = Instant::now() + wait;
    let mut out = Vec::new();
    let mut snap = None;
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let (s, bytes) = read_advance(sess, None, deadline - now);
        snap = Some(s);
        if bytes.is_empty() {
            break; // window over, or no more data after what we got
        }
        out.extend_from_slice(&bytes);
    }
    (snap.unwrap_or_else(|| sess.snapshot()), out)
}

/// Strip ANSI escape sequences: CSI (ESC[...final), OSC (ESC]...BEL or
/// ESC\), and two-byte ESC sequences. Text bytes pass through untouched.
pub fn strip_ansi(input: &[u8]) -> Vec<u8> {
    const ESC: u8 = 0x1b;
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] != ESC {
            out.push(input[i]);
            i += 1;
            continue;
        }
        // Escape sequence; consume it without emitting.
        let Some(&next) = input.get(i + 1) else { break };
        match next {
            b'[' => {
                // CSI: ESC [ params(0x30-0x3f) intermediates(0x20-0x2f) final(0x40-0x7e)
                let mut j = i + 2;
                while j < input.len() && !(0x40..=0x7e).contains(&input[j]) {
                    j += 1;
                }
                i = (j + 1).min(input.len());
            }
            b']' => {
                // OSC: terminated by BEL or ESC \
                let mut j = i + 2;
                while j < input.len() {
                    if input[j] == 0x07 {
                        j += 1;
                        break;
                    }
                    if input[j] == ESC && input.get(j + 1) == Some(&b'\\') {
                        j += 2;
                        break;
                    }
                    j += 1;
                }
                i = j;
            }
            _ => {
                // Two-byte sequence (ESC 7, ESC (, ESC M, ...): drop ESC+one.
                i += 2;
            }
        }
    }
    out
}

/// Normalize line endings for AI consumption: CRLF -> LF, lone CR dropped.
pub fn normalize_newlines(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        match input[i] {
            b'\r' if input.get(i + 1) == Some(&b'\n') => {
                out.push('\n');
                i += 2;
            }
            b'\r' => i += 1,
            b => {
                out.push(b as char);
                i += 1;
            }
        }
    }
    out
}

/// What the JSON-RPC layer can call, implemented for real in mcp.rs and by a
/// fake in hosttest. Ok(String) is the final content text verbatim (plain
/// text for the AI, no JSON wrapping); Err is a human-readable failure.
pub trait ToolBackend {
    fn serial_list(&self) -> Result<String, String>;
    fn serial_open(&self, args: &serde_json::Value) -> Result<String, String>;
    fn telnet_open(&self, args: &serde_json::Value) -> Result<String, String>;
    fn session_list(&self) -> Result<String, String>;
    fn session_write(&self, args: &serde_json::Value) -> Result<String, String>;
    fn session_read(&self, args: &serde_json::Value) -> Result<String, String>;
    fn session_close(&self, args: &serde_json::Value) -> Result<String, String>;
}

/// JSON-RPC error object.
pub fn rpc_error(code: i64, message: &str) -> serde_json::Value {
    serde_json::json!({ "code": code, "message": message })
}

/// One JSON-RPC request in, one result out. Ok for a result, Err for a
/// JSON-RPC error object.
pub fn handle_rpc(
    backend: &dyn ToolBackend,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, serde_json::Value> {
    match method {
        "initialize" => Ok(handle_initialize(
            params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or(""),
        )),
        "tools/list" => Ok(serde_json::json!({ "tools": tools_schema() })),
        "tools/call" => handle_tools_call(backend, params),
        "ping" => Ok(serde_json::json!({})),
        _ => Err(rpc_error(-32601, &format!("method not found: {method}"))),
    }
}

/// Latest protocol version we share with the client; fall back to 2025-03-26.
fn negotiate_version(client: &str) -> &'static str {
    const SUPPORTED: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
    for v in SUPPORTED {
        if client == v {
            return v;
        }
    }
    "2025-03-26"
}

fn handle_initialize(client_version: &str) -> serde_json::Value {
    serde_json::json!({
        "protocolVersion": negotiate_version(client_version),
        "capabilities": { "tools": {} },
        "serverInfo": {
            "name": "devterm",
            "version": env!("CARGO_PKG_VERSION"),
        },
    })
}

/// The 7 tools. Schemas are plain JSON built here so tools/list needs no
/// derive machinery.
pub fn tools_schema() -> Vec<serde_json::Value> {
    fn schema(
        name: &str,
        desc: &str,
        props: serde_json::Value,
        required: &[&str],
    ) -> serde_json::Value {
        serde_json::json!({
            "name": name,
            "description": desc,
            "inputSchema": {
                "type": "object",
                "properties": props,
                "required": required,
            },
        })
    }
    vec![
        schema(
            "serial_list",
            "列出本机可用串口(名称、USB 描述、VID/PID)",
            serde_json::json!({}),
            &[],
        ),
        schema(
            "serial_open",
            "打开串口会话(界面同步出现新标签页),返回 session_id",
            serde_json::json!({
                "port": { "type": "string", "description": "串口名,如 COM4 或 /dev/ttyUSB0" },
                "baud_rate": { "type": "integer", "description": "波特率,默认 115200" },
            }),
            &["port"],
        ),
        schema(
            "telnet_open",
            "打开 telnet 会话(界面同步出现新标签页),返回 session_id",
            serde_json::json!({
                "host": { "type": "string", "description": "主机名或 IP" },
                "port": { "type": "integer", "description": "端口,默认 23" },
            }),
            &["host"],
        ),
        schema(
            "session_list",
            "列出全部活动会话(含 GUI 手动打开的): id/类型/标签/状态",
            serde_json::json!({}),
            &[],
        ),
        schema(
            "session_write",
            "向会话写数据。data_text 发文本(默认末尾补 \\r\\n,append_newline=false 不补),data_base64 发原始字节。wait_ms>0 时写完等待并收集该窗口内的输出直接返回(推荐发命令时带 wait_ms=1000~2000,一次拿结果,无需再 session_read);窗口不够时末尾无提示符,再调 session_read 补读。wait_ms 缺省 0:仅发送,返回 ok",
            serde_json::json!({
                "id": { "type": "integer", "description": "会话 id" },
                "data_text": { "type": "string", "description": "要发送的文本" },
                "append_newline": { "type": "boolean", "description": "data_text 末尾追加 \\r\\n,默认 true" },
                "data_base64": { "type": "string", "description": "base64 编码的原始字节(与 data_text 二选一)" },
                "wait_ms": { "type": "integer", "description": "写后等待并收集输出的毫秒数,默认 0 不等待,上限 10000;>0 时结果直接是期间收到的输出文本" },
            }),
            &["id"],
        ),
        schema(
            "session_read",
            "读取会话新输出,返回纯文本(ANSI 转义已剥离,CRLF 已规整为 LF)。空文本=无新数据。省略 after:从上次读取处继续(服务端记游标);after=0 回放全部;显式 after 从该绝对位置读。会话关闭或缓冲丢弃时末尾附 [devterm: ...] 一行。发命令后调用它拿设备回显",
            serde_json::json!({
                "id": { "type": "integer", "description": "会话 id" },
                "timeout_ms": { "type": "integer", "description": "最长等待毫秒数,默认 1000,上限 10000" },
                "after": { "type": "integer", "description": "省略则续读;显式传绝对偏移用于回放" },
            }),
            &["id"],
        ),
        schema(
            "session_close",
            "关闭会话并释放串口/连接",
            serde_json::json!({
                "id": { "type": "integer", "description": "会话 id" },
            }),
            &["id"],
        ),
    ]
}

/// Extract an integer arg, tolerating float-encoded integers from clients.
pub fn arg_u64(args: &serde_json::Value, key: &str) -> Option<u64> {
    let v = args.get(key)?;
    v.as_u64().or_else(|| {
        v.as_f64().and_then(|f| {
            if f.fract() == 0.0 && f >= 0.0 {
                Some(f as u64)
            } else {
                None
            }
        })
    })
}

/// Dispatch tools/call. Tool failures (device gone, bad id) come back as
/// isError content, not protocol errors.
fn handle_tools_call(
    backend: &dyn ToolBackend,
    params: serde_json::Value,
) -> Result<serde_json::Value, serde_json::Value> {
    let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or(serde_json::json!({}));
    let result = match name {
        "serial_list" => backend.serial_list(),
        "serial_open" => backend.serial_open(&args),
        "telnet_open" => backend.telnet_open(&args),
        "session_list" => backend.session_list(),
        "session_write" => backend.session_write(&args),
        "session_read" => backend.session_read(&args),
        "session_close" => backend.session_close(&args),
        "" => return Err(rpc_error(-32602, "missing tool name")),
        other => return Err(rpc_error(-32602, &format!("unknown tool: {other}"))),
    };
    match result {
        Ok(v) => {
            // Plain text straight into content; isError defaults to false in
            // the protocol, so omit it on success to save context tokens.
            Ok(serde_json::json!({
                "content": [{ "type": "text", "text": v }],
            }))
        }
        Err(msg) => Ok(serde_json::json!({
            "content": [{ "type": "text", "text": msg }],
            "isError": true,
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_push_and_cap() {
        let mut b = SessionBuffer::default();
        b.push(b"hello");
        assert_eq!(b.read_from(0), (5, 0, b"hello".to_vec()));
        assert_eq!(b.dropped, 0);
        // push past cap: oldest bytes dropped, counter tracks it
        let big = vec![b'x'; SESSION_BUF_CAP + 100];
        b.push(&big);
        // window holds CAP bytes; the front (hello + first 100 x) was dropped
        assert_eq!(b.len(), SESSION_BUF_CAP);
        assert_eq!(b.dropped, 105);
        // absolute offsets survive the drop, but bytes 5..105 are gone:
        // reading from 5 gets the window plus a skipped count of 100
        let (end, skipped, data) = b.read_from(5);
        assert_eq!(end, b.total);
        assert_eq!(skipped, 100);
        assert_eq!(data.len(), SESSION_BUF_CAP);
        // reading from the true window start has no skip
        let (_e, skipped, _d) = b.read_from(105);
        assert_eq!(skipped, 0);
    }

    #[test]
    fn buffer_read_after_and_skip() {
        let mut b = SessionBuffer::default();
        b.push(b"abcdef");
        let (end, skipped, data) = b.read_from(2);
        assert_eq!((end, skipped), (6, 0));
        assert_eq!(data, b"cdef".to_vec());
        // reading at/past the end: empty, no skip
        assert_eq!(b.read_from(6), (6, 0, Vec::new()));
        assert_eq!(b.read_from(99), (6, 0, Vec::new()));
        // after before the window start reports the gap
        b.push(&vec![b'y'; SESSION_BUF_CAP]); // forces drops of abcdef
        let (_e, skipped, _d) = b.read_from(1);
        assert_eq!(skipped, 5); // bytes 1..5 dropped (byte 6 is the window start)
    }

    #[test]
    fn buffer_state_transitions() {
        let s = McpSession::new();
        assert_eq!(s.snapshot().state, "connecting");
        s.push_data(b"hi");
        s.set_state("closed", "by user");
        let snap = s.snapshot();
        assert_eq!(snap.state, "closed");
        assert_eq!(snap.close_reason, "by user");
        assert_eq!(snap.read_from(0).2, b"hi".to_vec());
    }

    #[test]
    fn wait_returns_immediately_when_data_present() {
        let s = McpSession::new();
        s.push_data(b"abc");
        let snap = wait_for_output(&s, 0, Duration::from_millis(50));
        assert_eq!(snap.read_from(0).2, b"abc".to_vec());
    }

    #[test]
    fn wait_returns_on_close_even_without_data() {
        let s = McpSession::new();
        let w = s.clone();
        let notify = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            w.set_state("closed", "eof");
        });
        let r = s.clone();
        let snap = std::thread::spawn(move || wait_for_output(&r, 0, Duration::from_secs(5)))
            .join()
            .unwrap();
        assert_eq!(snap.state, "closed");
        notify.join().unwrap();
    }

    #[test]
    fn wait_times_out_with_empty_buffer() {
        let s = McpSession::new();
        let r = s.clone();
        let snap = std::thread::spawn(move || wait_for_output(&r, 0, Duration::from_millis(60)))
            .join()
            .unwrap();
        assert_eq!(snap.len(), 0);
        assert_eq!(snap.state, "connecting");
    }

    #[test]
    fn version_negotiation() {
        assert_eq!(negotiate_version("2025-03-26"), "2025-03-26");
        assert_eq!(negotiate_version("2025-06-18"), "2025-06-18");
        assert_eq!(negotiate_version("1999-01-01"), "2025-03-26"); // fallback
        assert_eq!(negotiate_version(""), "2025-03-26");
    }

    /// Fake backend recording calls; answers are canned.
    struct FakeBackend {
        calls: std::sync::Mutex<Vec<String>>,
        fail: bool,
    }
    impl FakeBackend {
        fn new() -> Self {
            Self { calls: std::sync::Mutex::new(Vec::new()), fail: false }
        }
    }
    impl ToolBackend for FakeBackend {
        fn serial_list(&self) -> Result<String, String> {
            self.calls.lock().unwrap().push("serial_list".into());
            if self.fail { Err("no ports".into()) } else { Ok("COM4  usb  USB-SERIAL CH340".into()) }
        }
        fn serial_open(&self, args: &serde_json::Value) -> Result<String, String> {
            self.calls.lock().unwrap().push(format!("serial_open {}", args["port"]));
            Ok("session_id=7".into())
        }
        fn telnet_open(&self, _args: &serde_json::Value) -> Result<String, String> {
            unimplemented!()
        }
        fn session_list(&self) -> Result<String, String> {
            unimplemented!()
        }
        fn session_write(&self, _args: &serde_json::Value) -> Result<String, String> {
            unimplemented!()
        }
        fn session_read(&self, _args: &serde_json::Value) -> Result<String, String> {
            unimplemented!()
        }
        fn session_close(&self, _args: &serde_json::Value) -> Result<String, String> {
            unimplemented!()
        }
    }

    #[test]
    fn rpc_initialize_shape() {
        let b = FakeBackend::new();
        let v = handle_rpc(&b, "initialize", serde_json::json!({"protocolVersion": "2025-03-26"})).unwrap();
        assert_eq!(v["protocolVersion"], "2025-03-26");
        assert_eq!(v["serverInfo"]["name"], "devterm");
        assert!(v["capabilities"]["tools"].is_object());
    }

    #[test]
    fn rpc_unknown_method() {
        let b = FakeBackend::new();
        let e = handle_rpc(&b, "no/such", serde_json::json!({})).unwrap_err();
        assert_eq!(e["code"], -32601);
    }

    #[test]
    fn rpc_tools_list_has_seven() {
        let b = FakeBackend::new();
        let v = handle_rpc(&b, "tools/list", serde_json::json!({})).unwrap();
        let tools = v["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 7);
        for t in tools {
            assert!(t["inputSchema"].is_object(), "tool {} missing inputSchema", t["name"]);
        }
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        for want in ["serial_list", "serial_open", "telnet_open", "session_list", "session_write", "session_read", "session_close"] {
            assert!(names.contains(&want), "missing tool {want}");
        }
    }

    #[test]
    fn rpc_call_dispatch_and_content_wrap() {
        let b = FakeBackend::new();
        let v = handle_rpc(&b, "tools/call", serde_json::json!({"name": "serial_list"})).unwrap();
        // Success: plain text straight into content, isError omitted (protocol
        // default false) to save context tokens.
        assert!(v.get("isError").is_none(), "isError must be omitted on success");
        assert_eq!(v["content"][0]["type"], "text");
        let text = v["content"][0]["text"].as_str().unwrap();
        assert_eq!(text, "COM4  usb  USB-SERIAL CH340");
        assert!(b.calls.lock().unwrap().last().map(String::as_str) == Some("serial_list"));
    }

    #[test]
    fn rpc_call_tool_failure_is_error_content_not_protocol_error() {
        let b = FakeBackend { fail: true, ..FakeBackend::new() };
        let v = handle_rpc(&b, "tools/call", serde_json::json!({"name": "serial_list"})).unwrap();
        assert_eq!(v["isError"], true);
        assert_eq!(v["content"][0]["text"], "no ports");
    }

    #[test]
    fn rpc_call_unknown_and_missing_tool() {
        let b = FakeBackend::new();
        let e = handle_rpc(&b, "tools/call", serde_json::json!({"name": "bogus"})).unwrap_err();
        assert_eq!(e["code"], -32602);
        let e = handle_rpc(&b, "tools/call", serde_json::json!({})).unwrap_err();
        assert_eq!(e["code"], -32602);
    }

    #[test]
    fn arg_u64_tolerates_floats() {
        assert_eq!(arg_u64(&serde_json::json!({"id": 3}), "id"), Some(3));
        assert_eq!(arg_u64(&serde_json::json!({"id": 3.0}), "id"), Some(3));
        assert_eq!(arg_u64(&serde_json::json!({"id": "3"}), "id"), None);
        assert_eq!(arg_u64(&serde_json::json!({"id": -1}), "id"), None);
    }

    #[test]
    fn strip_ansi_csi_osc_and_two_byte() {
        // CSI color codes around text
        let colored = b"\x1b[1;34mbin\x1b[m      \x1b[1;36mvar\x1b[m";
        assert_eq!(strip_ansi(colored), b"bin      var".to_vec());
        // cursor-position + clear-screen sequences (busybox top)
        assert_eq!(strip_ansi(b"\x1b[H\x1b[JMem: 1K"), b"Mem: 1K".to_vec());
        // OSC with BEL terminator (window title)
        assert_eq!(strip_ansi(b"\x1b]0;title\x07prompt"), b"prompt".to_vec());
        // OSC with ST terminator (ESC \)
        assert_eq!(strip_ansi(b"\x1b]0;t\x1b\\ok"), b"ok".to_vec());
        // two-byte ESC sequence (ESC M reverse index)
        assert_eq!(strip_ansi(b"a\x1bMb"), b"ab".to_vec());
        // plain text untouched
        assert_eq!(strip_ansi(b"root@MeshLink:/# "), b"root@MeshLink:/# ".to_vec());
        // trailing lone ESC dropped
        assert_eq!(strip_ansi(b"ok\x1b"), b"ok".to_vec());
    }

    #[test]
    fn normalize_newlines_rules() {
        assert_eq!(normalize_newlines(b"a\r\nb\r\nc"), "a\nb\nc");
        assert_eq!(normalize_newlines(b"solo\rcr"), "solocr"); // lone CR dropped
        assert_eq!(normalize_newlines(b"plain"), "plain");
        assert_eq!(normalize_newlines(b""), "");
    }

    #[test]
    fn read_advance_cursor_semantics() {
        let s = McpSession::new();
        s.push_data(b"one ");
        // Omitted after: reads from cursor (0) and advances to total.
        let (snap, data) = read_advance(&s, None, Duration::from_millis(50));
        assert_eq!(data, b"one ".to_vec());
        assert_eq!(snap.cursor, 4);
        // Next omitted-after read: only NEW data.
        s.push_data(b"two");
        let (snap2, data2) = read_advance(&s, None, Duration::from_millis(50));
        assert_eq!(data2, b"two".to_vec());
        assert_eq!(snap2.cursor, 7);
        // Explicit after: replay, cursor untouched.
        let (snap3, data3) = read_advance(&s, Some(0), Duration::from_millis(50));
        assert_eq!(data3, b"one two".to_vec());
        assert_eq!(snap3.cursor, 7);
        // Explicit after past the end: empty, cursor still untouched.
        let (_snap4, data4) = read_advance(&s, Some(99), Duration::from_millis(20));
        assert_eq!(data4, Vec::<u8>::new());
        // Timed-out omitted-after read with nothing new: empty, cursor stays.
        let (_snap5, data5) = read_advance(&s, None, Duration::from_millis(30));
        assert_eq!(data5, Vec::<u8>::new());
        assert_eq!(_snap5.cursor, 7);
    }

    #[test]
    fn read_advance_wakes_on_close_without_data() {
        let s = McpSession::new();
        let w = s.clone();
        let notify = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            w.set_state("closed", "eof");
        });
        let r = s.clone();
        let (snap, _data) =
            std::thread::spawn(move || read_advance(&r, None, Duration::from_secs(5)))
                .join()
                .unwrap();
        assert_eq!(snap.state, "closed");
        notify.join().unwrap();
    }
}
