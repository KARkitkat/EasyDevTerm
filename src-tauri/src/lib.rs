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

#[cfg(mobile)]
tauri::mobile_entry_point!(easydevterm_app_run);

/// Start/stop the MCP server thread so it matches the current settings.
/// The thread re-checks settings every second; when enabled+port+token differ
/// from what it last served, it rebinds. Cheap and handles every change path
/// (settings_set is the only writer).
fn spawn_mcp_thread(app: tauri::AppHandle) {
    let mut served: Option<(bool, u16, String)> = None;
    std::thread::spawn(move || loop {
        let want = {
            let store = app.state::<settings::SettingsStore>();
            let s = store.0.lock().unwrap();
            (s.mcp_enabled, s.mcp_port, s.mcp_token.clone())
        };
        if served != Some(want.clone()) {
            if let Some(old) = served {
                if old.0 {
                    log::info!("MCP: stopping (config changed)");
                }
            }
            if want.0 {
                log::info!("MCP: starting on 127.0.0.1:{}", want.1);
                let state = app.state::<Arc<mcp::McpState>>().inner().clone();
                let tok = Arc::new(want.2.clone());
                std::thread::spawn(move || {
                    mcp::serve_blocking(state, want.1, tok);
                });
            }
            served = Some(want.clone());
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    });
}

pub fn run() {
    env_logger::init();
    // Before anything builds a webview: a machine without WebView2 gets our
    // native dialog (download/quit) instead of Tauri's late English error.
    webview_check::ensure_or_exit();
    // Arc so the async telnet command can move it into spawn_blocking and
    // McpState can hold the same instance.
    let session_mgr = Arc::new(session::SessionManager::new());
    tauri::Builder::default()
        .manage(session_mgr.clone())
        .manage(mcp::McpState::new(session_mgr))
        .manage(settings::SettingsStore::load())
        .manage(tftp::TftpServer::default())
        .manage(std::sync::Arc::new(rsh::RshManager::default()))
        .setup(|app| {
            let _ = app.get_webview_window("main");
            spawn_mcp_thread(app.handle().clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            greet,
            app_version,
            devtools_toggle,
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
            settings::settings_get,
            settings::settings_set,
            settings::history_add,
            tftp::tftp_server_start,
            tftp::tftp_server_stop,
            tftp::tftp_server_status,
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
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
