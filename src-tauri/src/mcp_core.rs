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

/// Buffered output of one live session, plus its state as seen by MCP.
/// Readers wait on the condvar; the channel pump pushes and notifies.
///
/// Offsets are ABSOLUTE: `total` counts every byte ever pushed, drops from
/// the front don't shift it. A reader passes `after` = last seen absolute
/// end; if that data was already dropped it gets what remains plus `skipped`.
#[derive(Clone)]
pub struct SessionBuffer {
    bytes: VecDeque<u8>,
    /// Bytes dropped from the front because of the cap.
    pub dropped: u64,
    /// Total bytes ever pushed (absolute end offset).
    pub total: u64,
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

    fn snapshot(&self) -> SessionBuffer {
        self.inner.0.lock().unwrap().clone()
    }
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

/// What the JSON-RPC layer can call, implemented for real in mcp.rs and by a
/// fake in hosttest. Args/results are raw JSON so this file stays schema-free.
pub trait ToolBackend {
    fn serial_list(&self) -> Result<serde_json::Value, String>;
    fn serial_open(&self, args: &serde_json::Value) -> Result<serde_json::Value, String>;
    fn telnet_open(&self, args: &serde_json::Value) -> Result<serde_json::Value, String>;
    fn session_list(&self) -> Result<serde_json::Value, String>;
    fn session_write(&self, args: &serde_json::Value) -> Result<serde_json::Value, String>;
    fn session_read(&self, args: &serde_json::Value) -> Result<serde_json::Value, String>;
    fn session_close(&self, args: &serde_json::Value) -> Result<serde_json::Value, String>;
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
            "打开串口会话,返回 session_id",
            serde_json::json!({
                "port": { "type": "string", "description": "串口名,如 COM4 或 /dev/ttyUSB0" },
                "baud_rate": { "type": "integer", "description": "波特率,默认 115200" },
                "data_bits": { "type": "integer", "description": "数据位 7/8,默认 8" },
                "stop_bits": { "type": "integer", "description": "停止位 1/2,默认 1" },
                "parity": { "type": "string", "description": "校验 none/even/odd,默认 none" },
                "label": { "type": "string", "description": "会话标签" },
            }),
            &["port"],
        ),
        schema(
            "telnet_open",
            "打开 telnet 会话,返回 session_id",
            serde_json::json!({
                "host": { "type": "string", "description": "主机名或 IP" },
                "port": { "type": "integer", "description": "端口,默认 23" },
                "label": { "type": "string", "description": "会话标签" },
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
            "向会话写数据。给 data_text 发文本(append_newline=false 不追加换行),或 data_base64 发原始字节",
            serde_json::json!({
                "id": { "type": "integer", "description": "会话 id" },
                "data_text": { "type": "string", "description": "要发送的文本" },
                "append_newline": { "type": "boolean", "description": "data_text 末尾追加 \\r\\n,默认 true" },
                "data_base64": { "type": "string", "description": "base64 编码的原始字节(与 data_text 二选一)" },
            }),
            &["id"],
        ),
        schema(
            "session_read",
            "读取会话输出(阻塞等待新数据直到 timeout_ms)。返回 bytes_b64/text/offset/skipped,offset 传给下次调用的 after。发送命令后调用它拿设备回显",
            serde_json::json!({
                "id": { "type": "integer", "description": "会话 id" },
                "timeout_ms": { "type": "integer", "description": "最长等待毫秒数,默认 1000,上限 10000" },
                "after": { "type": "integer", "description": "上次返回的 offset,只取其后的新数据" },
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
        Ok(v) => Ok(serde_json::json!({
            "content": [{ "type": "text", "text": v.to_string() }],
            "isError": false,
        })),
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
        fn serial_list(&self) -> Result<serde_json::Value, String> {
            self.calls.lock().unwrap().push("serial_list".into());
            if self.fail { Err("no ports".into()) } else { Ok(serde_json::json!([{ "name": "COM4" }])) }
        }
        fn serial_open(&self, args: &serde_json::Value) -> Result<serde_json::Value, String> {
            self.calls.lock().unwrap().push(format!("serial_open {}", args["port"]));
            Ok(serde_json::json!({ "session_id": 7 }))
        }
        fn telnet_open(&self, _args: &serde_json::Value) -> Result<serde_json::Value, String> {
            unimplemented!()
        }
        fn session_list(&self) -> Result<serde_json::Value, String> {
            unimplemented!()
        }
        fn session_write(&self, _args: &serde_json::Value) -> Result<serde_json::Value, String> {
            unimplemented!()
        }
        fn session_read(&self, _args: &serde_json::Value) -> Result<serde_json::Value, String> {
            unimplemented!()
        }
        fn session_close(&self, _args: &serde_json::Value) -> Result<serde_json::Value, String> {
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
        assert_eq!(v["isError"], false);
        let text = v["content"][0]["text"].as_str().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed[0]["name"], "COM4");
        assert_eq!(b.calls.lock().unwrap().last().map(String::as_str), Some("serial_list"));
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
}
