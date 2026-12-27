//! Dock/Finder click on an already-running Hub (macOS `RunEvent::Reopen`).

use tauri::{AppHandle, Manager};

/// Whether a click on the app icon has to bring the dashboard back.
///
/// Decided from the dashboard's own state, never from the event's
/// `has_visible_windows`: a desktop pet or a detail window counts as visible
/// there, so a closed dashboard would stay hidden and the click would look
/// dead. An already-shown dashboard is left alone so the click does not pull
/// focus from a detail window; macOS activates the app by itself.
fn needs_reveal(visible: bool, minimized: bool) -> bool {
    !visible || minimized
}

pub fn on_reopen(app: &AppHandle) {
    let Some(win) = app.get_webview_window("dashboard") else {
        return;
    };
    // An unreadable state reveals: a redundant show is harmless, a dead click is not.
    let visible = win.is_visible().unwrap_or(false);
    let minimized = win.is_minimized().unwrap_or(false);
    if needs_reveal(visible, minimized) {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
    }
}

#[cfg(test)]
mod tests {
    use super::needs_reveal;

    #[test]
    fn hidden_or_minimized_dashboard_is_revealed() {
        assert!(needs_reveal(false, false));
        assert!(needs_reveal(false, true));
        assert!(needs_reveal(true, true));
    }

    #[test]
    fn dashboard_already_on_screen_keeps_focus_where_it_is() {
        assert!(!needs_reveal(true, false));
    }
}
