mod cmds;
mod discover;
mod mcp;
mod mcp_core;
mod rsh;
mod serial;
mod session;
mod settings;
mod telnet;
mod tftp;
mod webview_check;
mod winframe;

use std::sync::Arc;
use tauri::Manager;

#[tauri::command]
fn greet(name: &str) -> String {
    format!("hello, {}", name)
}

/// App version from tauri.conf.json (package_info), for the sidebar badge
/// and the window title. Cheap: reads the info baked in at compile time.
#[tauri::command]
fn app_version(handle: tauri::AppHandle) -> String {
    handle.package_info().version.to_string()
}

/// Version + build time for the settings page footer. The build time is the
/// unix epoch seconds DEVTERM_BUILD_UNIX baked in by build.rs at compile
/// time; the frontend formats it as local time.
#[tauri::command]
fn build_info(handle: tauri::AppHandle) -> (String, u64) {
    (
        handle.package_info().version.to_string(),
        option_env!("DEVTERM_BUILD_UNIX")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0),
    )
}

/// Toggle WebView2 devtools (F12). The `devtools` cargo feature only makes
/// the API available; devtools stay closed until this is called.
#[tauri::command]
fn devtools_toggle(window: tauri::WebviewWindow) -> Result<String, String> {
    if window.is_devtools_open() {
        window.close_devtools();
        Ok("closed".into())
    } else {
        window.open_devtools();
        Ok("open".into())
    }
}

/// Native webview zoom (settings panel's 缩放 slider). Deliberately NOT CSS
/// `zoom`: xterm.js measures glyphs with offsetWidth (unaffected by CSS zoom)
/// but converts mouse coords with getBoundingClientRect (affected), so text
/// selection highlights drift off the characters at zoom != 100%. The native
/// WebView2 zoom factor scales the whole render pipeline consistently.
#[tauri::command]
fn set_zoom(window: tauri::WebviewWindow, zoom: u32) -> Result<(), String> {
    let z = (zoom as f64 / 100.0).clamp(0.5, 2.0);
    window.set_zoom(z).map_err(|e| e.to_string())
}

/// Whether the MCP listener is currently bound (settings panel status line).
#[tauri::command]
fn mcp_status() -> (String, String) {
    mcp::mcp_status()
}

/// Session ids the MCP mirror can see - the frontend badges those tabs.
#[tauri::command]
fn mcp_session_ids(state: tauri::State<'_, Arc<mcp::McpState>>) -> Vec<u32> {
    let mut ids = state.session_ids();
    ids.sort();
    ids
}

/// Frontend claim: take all pending AI open requests (the frontend executes
/// them through its normal open path and reports back with mcp_open_done).
#[tauri::command]
fn mcp_pending_opens(state: tauri::State<'_, Arc<mcp::McpState>>) -> Vec<mcp::McpOpenReq> {
    state.take_pending()
}

/// Frontend reports the outcome of a claimed AI open request.
#[tauri::command]
fn mcp_open_done(
    state: tauri::State<'_, Arc<mcp::McpState>>,
    req_id: u64,
    sid: Option<u32>,
    error: Option<String>,
) {
    let result = match (sid, error) {
        (Some(sid), _) => Ok(sid),
        (None, Some(e)) => Err(e),
        (None, None) => Err("unknown error".into()),
    };
    state.finish_open(req_id, result);
}

#[cfg(mobile)]
tauri::mobile_entry_point!(easydevterm_app_run);

/// Start/stop the MCP server so it matches the current settings. The watcher
/// thread owns the listener: every tick it re-checks settings and, when
/// (enabled, port, token) changed, drops the old socket and rebinds. While
/// enabled it does one nonblocking accept per tick - requests are rare, and
/// a tick of latency (<=0.1s) is fine for MCP.
fn spawn_mcp_thread(app: tauri::AppHandle) {
    // MUST run on its own thread: the loop below never returns, and setup()
    // calls this on the main thread - blocking there freezes the whole UI.
    std::thread::spawn(move || {
        // (enabled, port, token) currently served; None = no listener.
        let mut served: Option<(bool, u16, String)> = None;
        let mut listener: Option<std::net::TcpListener> = None;
        loop {
            let want = {
                let store = app.state::<settings::SettingsStore>();
                let s = store.0.lock().unwrap();
                (s.mcp_enabled, s.mcp_port, s.mcp_token.clone())
            };
            if served.as_ref() != Some(&want) {
                // Config changed (or first tick): tear down whatever is bound.
                listener = None; // dropping the socket unbinds the port
                mcp::MCP_LISTENING.store(false, std::sync::atomic::Ordering::Relaxed);
                mcp::MCP_DESIRED.store(want.0, std::sync::atomic::Ordering::Relaxed);
                *mcp::MCP_LAST_ERROR.lock().unwrap() = String::new();
                if want.0 {
                    match std::net::TcpListener::bind(("127.0.0.1", want.1)) {
                        Ok(l) => {
                            let _ = l.set_nonblocking(true);
                            listener = Some(l);
                            mcp::MCP_LISTENING.store(true, std::sync::atomic::Ordering::Relaxed);
                            log::info!("MCP: listening on 127.0.0.1:{}", want.1);
                        }
                        Err(e) => {
                            *mcp::MCP_LAST_ERROR.lock().unwrap() = e.to_string();
                            log::error!("MCP: 监听 127.0.0.1:{} 失败: {e}", want.1)
                        }
                    }
                }
                served = Some(want.clone());
            }
            if let (Some(l), true) = (&listener, want.0) {
                let state = app.state::<Arc<mcp::McpState>>().inner().clone();
                let tok = served.as_ref().map(|(_, _, t)| t.as_str()).unwrap_or("");
                mcp::poll_accept(l, state, tok);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    });
}

pub fn run() {
    env_logger::init();
    // Before anything builds a webview: a machine without WebView2 gets our
    // native dialog (download/quit) instead of Tauri's late English error.
    webview_check::ensure_or_exit();
    // Arc so the async telnet command can move it into spawn_blocking and
    // McpState can hold the same instance. McpState is managed as Arc too:
    // the MCP watcher thread needs an owned clone for its worker threads.
    let session_mgr = Arc::new(session::SessionManager::new());
    tauri::Builder::default()
        .manage(session_mgr.clone())
        .manage(Arc::new(mcp::McpState::new(session_mgr)))
        .manage(settings::SettingsStore::load())
        .manage(tftp::TftpServer::default())
        .manage(std::sync::Arc::new(rsh::RshManager::default()))
        .setup(|app| {
            let win = app.get_webview_window("main");
            spawn_mcp_thread(app.handle().clone());
            // Apply the persisted UI zoom natively (see set_zoom comment).
            if let Some(w) = win {
                let z = app.state::<settings::SettingsStore>().0.lock().unwrap().ui_zoom;
                let _ = w.set_zoom((z as f64 / 100.0).clamp(0.5, 2.0));
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            greet,
            app_version,
            build_info,
            devtools_toggle,
            set_zoom,
            mcp_status,
            mcp_session_ids,
            mcp_pending_opens,
            mcp_open_done,
            session::session_list,
            session::session_close,
            serial::serial_list,
            serial::serial_open,
            serial::serial_write,
            serial::serial_close,
            telnet::telnet_open,
            telnet::telnet_write,
            telnet::telnet_close,
            discover::scan_subnet,
            discover::scan_gateways,
            discover::list_local_ips,
            discover::local_ip_toward,
            discover::pick_files,
            discover::pick_save_path,
            discover::open_url_browser,
            settings::settings_get,
            settings::settings_set,
            settings::history_add,
            tftp::tftp_server_start,
            tftp::tftp_server_stop,
            tftp::tftp_server_status,
            tftp::tftp_in_flight,
            tftp::tftp_default_dir,
            tftp::tftp_get,
            tftp::tftp_put,
            tftp::tftp_list_dir,
            tftp::tftp_copy_in,
            tftp::tftp_export,
            tftp::read_file_base64,
            tftp::write_file_base64,
            rsh::rsh_exec,
            rsh::rsh_pwd,
            rsh::rsh_ls,
            cmds::cmds_list,
            cmds::cmds_save,
            cmds::cmds_path_str,
            winframe::win_drag,
            winframe::win_minimize,
            winframe::win_toggle_maximize,
            winframe::win_close,
            winframe::win_toggle_topmost,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
