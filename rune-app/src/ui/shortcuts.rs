//! Window-wide keyboard shortcuts, as the original's `document.onkeydown` in `ui/storage.js`.
//!
//! [`on_key_capture`] is installed with `App::on_key_capture`. It runs the global shortcuts
//! first and then the open tab's own, one function per view. Keys that belong to a focused
//! control (the History chart's arrow keys, a section's move handle) are handled by that
//! control's `on_key` instead.

use crate::ui::state::{AppState, ViewTab};
use rune::{Key, KeyEvent, Tx};

/// The hook for `App::on_key_capture`; true when the key was used.
pub fn on_key_capture(s: &mut AppState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if matches!(ev.key, Key::BrowserBack | Key::BrowserForward) {
        return super::navigation::travel(s, ev.key == Key::BrowserBack, tx);
    }
    if super::explorer::media_url_dialog_open(s) {
        return super::explorer::media_window_key(s, ev, tx);
    }
    if s.explorer.media_showing()
        && !dialog_open(s)
        && s.storage_ui.confirm.is_none()
        && s.server.trust.is_none()
    {
        return super::explorer::media_window_key(s, ev, tx);
    }
    if s.active_tab == ViewTab::Explorer && !dialog_open(s) && s.storage_ui.confirm.is_none() && s.server.trust.is_none() && super::explorer::key(s, ev, tx) {
        return true;
    }
    handle_key(s, ev)
}

/// All shortcuts, without a [`Tx`] so tests can call it.
pub fn handle_key(s: &mut AppState, ev: &KeyEvent) -> bool {
    if global(s, ev) {
        return true;
    }
    match s.active_tab {
        ViewTab::Explorer => false,
        ViewTab::Storage => storage(s, ev),
        ViewTab::Activity => activity(s, ev),
        ViewTab::History => history(s, ev),
        ViewTab::Events => events(s, ev),
    }
}

/// Whether a dialog is open, which keeps the shortcuts for the views underneath quiet.
fn dialog_open(s: &AppState) -> bool {
    s.confirm.is_some()
        || s.act.confirm.is_some()
        || s.appearance_open
        || s.popup_request.is_some()
        || s.ports.open
        || super::explorer::dialog_open(s)
}

/// Ctrl+1 to Ctrl+5 switch tabs: Storage, Activity, History, Events, Explorer. Ctrl+comma opens
/// Settings and Ctrl+B shows or hides the connection panel (⌘ on macOS).
pub fn global(s: &mut AppState, ev: &KeyEvent) -> bool {
    if dialog_open(s) {
        return false;
    }
    super::commands::run_global(s, ev)
}

/// The Storage view's own keys (added by the Storage view's work).
pub fn storage(_s: &mut AppState, _ev: &KeyEvent) -> bool {
    false
}

/// Escape cancels a section being dragged or resized, or else leaves layout editing.
pub fn activity(s: &mut AppState, ev: &KeyEvent) -> bool {
    if dialog_open(s) || ev.key != Key::Escape {
        return false;
    }
    if s.act.drag.is_some() || s.act.resize.is_some() {
        crate::ui::activity::cancel_layout_gesture(s);
        return true;
    }
    if s.layout_editing {
        s.layout_editing = false;
        return true;
    }
    false
}

/// Escape leaves a zoomed range for the chosen live range.
pub fn history(s: &mut AppState, ev: &KeyEvent) -> bool {
    if dialog_open(s) || ev.key != Key::Escape {
        return false;
    }
    if s.workflow.visible {
        s.workflow.visible = false;
        return true;
    }
    if s.hist.drag.is_some() {
        s.hist.drag = None;
        return true;
    }
    if s.hist.pinned {
        s.unpin_history();
        return true;
    }
    false
}

pub fn events(_s: &mut AppState, _ev: &KeyEvent) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::Mods;

    fn cmd(c: char) -> KeyEvent {
        KeyEvent { key: Key::Command(c), mods: Mods { cmd: true, ctrl: !cfg!(target_os = "macos"), ..Default::default() } }
    }

    #[test]
    fn ctrl_digits_switch_tabs() {
        let mut s = AppState::default();
        for (c, tab) in [('1', ViewTab::Storage), ('3', ViewTab::History), ('4', ViewTab::Events), ('2', ViewTab::Activity)] {
            assert!(handle_key(&mut s, &cmd(c)));
            assert_eq!(s.active_tab, tab);
        }
        assert!(handle_key(&mut s, &cmd('5')));
        assert_eq!(s.active_tab, ViewTab::Explorer);
    }

    #[test]
    fn ctrl_comma_opens_appearance_and_ctrl_b_toggles_the_panel() {
        let mut s = AppState::default();
        // Tests never write the settings file (`settings::settings_isolated`).
        let open = s.settings.sidebar_open;
        assert!(handle_key(&mut s, &cmd(',')));
        assert!(s.appearance_open);
        assert!(!handle_key(&mut s, &cmd('b')), "quiet while a dialog is open");
        s.appearance_open = false;
        assert!(handle_key(&mut s, &cmd('b')));
        assert_eq!(s.settings.sidebar_open, !open);
    }

    #[test]
    fn escape_leaves_layout_editing_but_not_under_a_dialog() {
        let mut s = AppState::default();
        s.layout_editing = true;
        let esc = KeyEvent { key: Key::Escape, mods: Mods::default() };
        s.appearance_open = true;
        assert!(!handle_key(&mut s, &esc));
        s.appearance_open = false;
        assert!(handle_key(&mut s, &esc));
        assert!(!s.layout_editing);
        assert!(!handle_key(&mut s, &esc));
    }
}
