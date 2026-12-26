//! The app's place in the desktop shell, ported from the Go app's `background_windows.go`
//! and `main_windows.go`:
//!
//! - **One copy at a time** ([`claim_single_instance`]). On Windows the app holds the named
//!   mutex [`APP_MUTEX`] for its whole life; the installer's `AppMutex` uses that name to
//!   refuse to install or uninstall while the app runs. A second launch finds the mutex
//!   taken, asks the running copy to show its window (the registered window message
//!   [`SHOW_WINDOW_MESSAGE`], broadcast as Go does, so a Go and a Rust copy understand each
//!   other) and exits. A copy started by Restart as administrator
//!   ([`crate::backend::drives::RESTARTED_ARG`]) waits for the old copy to exit instead.
//! - **Background mode** ([`on_close_request`]). On Windows, closing the window hides it in
//!   the notification area, where an icon reopens it or exits the app; monitoring and history
//!   recording carry on meanwhile, as they belong to the process. The first time, a notice
//!   says so. Without the icon (Explorer not running), closing the window exits as before.
//! - **Exit** ([`shutdown`]): the drive indexes are saved, monitors stop, history files close
//!   and the icon goes.
//!
//! On Linux and macOS the Go app has neither: closing the window quits and copies do not
//! coordinate, so these functions do nothing there.
// The names, wording and tray handlers are used by the Windows code only.
#![cfg_attr(not(windows), allow(dead_code))]

#[cfg(windows)]
mod instance_windows;
#[cfg(windows)]
mod tray_windows;
pub mod updates;

use crate::ui::state::{AppState, MachineTab};

/// The mutex the app holds while it runs (Go: `appMutexName`). The installer refers to it.
pub const APP_MUTEX: &str = r"Local\KamkmDirStat.App";
/// The registered window message a second launch broadcasts to bring the running copy's
/// window back (Go: `showWindowName`).
pub const SHOW_WINDOW_MESSAGE: &str = "KamkmDirStat.ShowWindow";
/// The names of the mutex and the show-window message this process uses. Debug builds append
/// `KAMKM_INSTANCE_SUFFIX` to both, so a test copy can run beside the installed app (Go or
/// Rust) without touching it; normal release builds named `KamkmDirStat` use the fixed names
/// the installer knows, while a differently named copy (e.g. `KamkmDirStat-Terminal.exe`)
/// automatically gets its own instance scope so both can run side-by-side.
pub fn instance_names() -> (String, String) {
    let mut suffix = if cfg!(any(debug_assertions, feature = "profile-instance")) {
        std::env::var("KAMKM_INSTANCE_SUFFIX").unwrap_or_default()
    } else {
        String::new()
    };
    if suffix.is_empty()
        && let Ok(exe) = std::env::current_exe()
        && let Some(stem) = exe.file_stem().and_then(|s| s.to_str())
        && !stem.eq_ignore_ascii_case("kamkmdirstat")
    {
        suffix = format!(".{stem}");
    }
    (format!("{APP_MUTEX}{suffix}"), format!("{SHOW_WINDOW_MESSAGE}{suffix}"))
}

/// The tray icon's tooltip (Go: `trayTooltip`).
pub const TRAY_TOOLTIP: &str = "KamkmDirStat: monitoring and history";
/// The notice shown the first time the window is hidden (Go: `trayNoticeTitle`/`Message`).
pub const TRAY_NOTICE_TITLE: &str = "KamkmDirStat is still running";
pub const TRAY_NOTICE_MESSAGE: &str = "Monitoring and history continue in the background. Use this icon to reopen the window or exit.";
/// The tray menu's entries (Go: `showMenu`).
pub const TRAY_OPEN_LABEL: &str = "Open KamkmDirStat";
pub const TRAY_EXIT_LABEL: &str = "Exit";

/// What closing the window does, worked out by [`close_action`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseAction {
    /// Hide the window in the notification area; `notice` shows the one-time notice.
    Hide { notice: bool },
    /// Close the window, which exits the app.
    Exit,
}

/// The background-mode state of the window (Go: `backgroundWindow`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ShellState {
    /// The window is hidden in the notification area.
    pub hidden: bool,
    /// The notice has been shown once.
    pub notified: bool,
    /// Exit was chosen, so the next close really closes.
    pub exiting: bool,
}

/// The close-button state machine (Go: `handleMessage` for `WM_CLOSE` and `hide`): with the
/// tray icon in place a close hides the window, showing the notice only the first time;
/// without it, or once Exit was chosen, the window closes.
pub fn close_action(st: &mut ShellState, tray_icon: bool) -> CloseAction {
    if st.exiting || !tray_icon {
        return CloseAction::Exit;
    }
    st.hidden = true;
    let notice = !st.notified;
    st.notified = true;
    CloseAction::Hide { notice }
}

/// The window came back (tray icon, its Open entry, or a second launch).
pub fn shown(st: &mut ShellState) {
    st.hidden = false;
}

/// Makes this process the app's only running copy. Returns false when another copy runs: it
/// was asked to show its window, and this one should exit without opening one. `restarted`
/// (the copy was started by Restart as administrator) waits up to 15 seconds for the old copy
/// to exit. The mutex stays held until the process ends. Elsewhere than Windows: always true.
pub fn claim_single_instance(restarted: bool) -> bool {
    #[cfg(windows)]
    {
        instance_windows::claim_app(restarted)
    }
    #[cfg(not(windows))]
    {
        let _ = restarted;
        true
    }
}

/// Starts the notification-area icon and the hidden window that receives the second launch's
/// request, both on a thread of their own (Windows). Tray events reach the app through
/// `handle`. Does nothing elsewhere.
pub fn start(handle: rune::AppHandle<AppState>) {
    #[cfg(windows)]
    tray_windows::start(handle);
    #[cfg(not(windows))]
    let _ = handle;
}

#[cfg(test)]
thread_local! {
    /// Tests stand in a tray icon with this, on their own thread.
    pub static TEST_TRAY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the tray icon is in place, so closing the window can hide it.
pub fn tray_icon_shown() -> bool {
    #[cfg(test)]
    if TEST_TRAY.with(|t| t.get()) {
        return true;
    }
    #[cfg(windows)]
    {
        tray_windows::icon_shown()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// The `App::on_close_request` hook: hides the window in the notification area when the tray
/// icon is there (with the notice the first time), and lets the close go ahead otherwise.
pub fn on_close_request(s: &mut AppState, _tx: &mut rune::Tx) -> rune::CloseResponse {
    match close_action(&mut s.shell, s.settings.close_to_tray && tray_icon_shown()) {
        CloseAction::Hide { notice } => {
            // A hidden window can stop receiving frames before the next poll.
            s.explorer.close_media();
            s.update_sample_intervals();
            if let Some(h) = &s.handle {
                h.hide();
            }
            if notice {
                #[cfg(windows)]
                tray_windows::show_notice();
            }
            rune::CloseResponse::Defer
        }
        CloseAction::Exit => rune::CloseResponse::Close,
    }
}

/// Brings the window back and to the front (tray icon, Open, a second launch).
pub fn show_window(s: &mut AppState) {
    shown(&mut s.shell);
    s.update_sample_intervals();
    if let Some(h) = &s.handle {
        h.show();
        h.focus();
    }
}

/// The tray menu's Exit: closes the window for real, which runs [`shutdown`].
pub fn exit(s: &mut AppState, tx: &mut rune::Tx) {
    s.shell.exiting = true;
    tx.quit();
}

/// Stops everything before the app ends (the `App::on_quit` hook, and before Restart as
/// administrator hands over): saves this window's drive indexes, stops both monitors, closes
/// the history files and removes the tray icon.
pub fn shutdown(s: &mut AppState) {
    s.shell.exiting = true;
    crate::ui::reload::save_on_exit(s);
    s.terminal.shutdown();
    s.explorer.shutdown();
    s.drive_watch = None;
    #[cfg(windows)]
    tray_windows::remove_icon();
    for which in [MachineTab::Local, MachineTab::Remote] {
        let ws = match which {
            MachineTab::Local => &mut s.local,
            MachineTab::Remote => &mut s.remote,
        };
        ws.mon.generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(session) = ws.mon.session.take() {
            session.stop();
        }
        ws.monitor_running = false;
    }
    crate::ui::server_state::shutdown(s);
    crate::ui::drives_state::shutdown(s);
    s.history.close();
    crate::settings::flush_settings();
    if let Some(pending) = s.preferences.handoff.take() {
        pending.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_hides_with_the_notice_only_the_first_time() {
        let mut st = ShellState::default();
        assert_eq!(close_action(&mut st, true), CloseAction::Hide { notice: true });
        assert!(st.hidden && st.notified);
        shown(&mut st);
        assert!(!st.hidden);
        assert_eq!(close_action(&mut st, true), CloseAction::Hide { notice: false });
        assert!(st.hidden);
    }

    #[test]
    fn closing_exits_without_the_icon_or_after_exit() {
        let mut st = ShellState::default();
        assert_eq!(close_action(&mut st, false), CloseAction::Exit);
        assert!(!st.hidden && !st.notified, "no notice is used up when the window really closes");
        st.exiting = true;
        assert_eq!(close_action(&mut st, true), CloseAction::Exit);
    }

    #[test]
    fn the_wording_matches_the_go_app() {
        assert_eq!(APP_MUTEX, r"Local\KamkmDirStat.App");
        assert_eq!(SHOW_WINDOW_MESSAGE, "KamkmDirStat.ShowWindow");
        assert_eq!(TRAY_TOOLTIP, "KamkmDirStat: monitoring and history");
        assert_eq!(TRAY_NOTICE_TITLE, "KamkmDirStat is still running");
        assert!(TRAY_NOTICE_MESSAGE.starts_with("Monitoring and history continue in the background."));
    }
}
