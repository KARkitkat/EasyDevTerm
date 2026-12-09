//! Window chrome commands for the custom titlebar (decorations: false):
//! drag, minimize, maximize-toggle, close, always-on-top toggle. The
//! `plugin:window|*` commands would need ACL capabilities (none configured in
//! this project), so these are plain #[tauri::command]s like set_zoom.
//!
//! Double-click maximize is done here instead of the frontend's
//! internal_toggle_maximize for the same ACL reason; the drag region
//! (mousedown on #titlebar) and double-click are detected in panels.js.

use tauri::Manager;

/// Drag handler: mousedown on the titlebar (mousemove follows the capture).
#[tauri::command]
pub fn win_drag(window: tauri::WebviewWindow) {
    let _ = window.start_dragging();
}

#[tauri::command]
pub fn win_minimize(window: tauri::WebviewWindow) {
    let _ = window.minimize();
}

/// Double-click on the titlebar toggles maximize.
#[tauri::command]
pub fn win_toggle_maximize(window: tauri::WebviewWindow) {
    match window.is_maximized() {
        Ok(true) => {
            let _ = window.unmaximize();
        }
        Ok(false) => {
            let _ = window.maximize();
        }
        Err(_) => {}
    }
}

#[tauri::command]
pub fn win_close(window: tauri::WebviewWindow) {
    let _ = window.close();
}

/// Toggle always-on-top; returns the new state for the button's class.
#[tauri::command]
pub fn win_toggle_topmost(window: tauri::WebviewWindow) -> Result<bool, String> {
    let on = window.is_always_on_top().map_err(|e| e.to_string())?;
    window
        .set_always_on_top(!on)
        .map_err(|e| e.to_string())?;
    Ok(!on)
}
