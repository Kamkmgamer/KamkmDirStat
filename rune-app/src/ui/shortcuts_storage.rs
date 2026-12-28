//! Keyboard shortcuts of the Storage view, as `document.onkeydown` and the row handlers in
//! the Go page:
//!
//! - Ctrl+F (⌘F): search the scan (switches to Storage and focuses the search box)
//! - Esc: clears the search text, then closes the Files view; closes Clean up
//! - Alt+Left / Alt+Right: back and forward through opened folders, also while typing
//! - Backspace or Alt+Up: up one folder (not while typing or in the Files view)
//! - Up / Down: move between rows of the folder list or the search results; Down in the
//!   search box moves to the first result
//! - Enter: open the selected row (a folder in the list, a file with its program); in the
//!   search box, open the first result
//! - Delete / Shift+Delete: move the selected item to the Recycle Bin (Trash) / delete it
//!   for good, after asking
//!
//! [`on_key_capture`] is installed with `App::on_key_capture`. It runs before focused
//! controls, so it checks [`rune::Tx::text_focused`] itself and leaves typing alone. When
//! another module also needs the capture hook, call both from one function:
//! `|s, ev, tx| shortcuts::on_key_capture(s, ev, tx) || shortcuts_storage::on_key_capture(s, ev, tx)`.

use crate::ui::state::{AppState, ViewTab};
use crate::ui::storage_state::{self as st, sw, sw_mut};
use rune::{Key, KeyEvent, Tx};

/// The key of the search box.
pub const SEARCH_KEY: &str = "input-search";

/// Whether a dialog or menu is open, which gets the keys instead.
fn overlay_open(s: &AppState) -> bool {
    s.confirm.is_some() || s.appearance_open || s.storage_ui.confirm.is_some() || s.popup_request.is_some()
}

/// Handles a Storage shortcut; true when the key was used.
pub fn on_key_capture(s: &mut AppState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if overlay_open(s) {
        return false;
    }
    if s.active_tab == ViewTab::Storage && s.tools.open && s.machine_tab == super::state::MachineTab::Local {
        if ev.key == rune::Key::Escape {
            super::storage::tools::close(s);
            tx.blur();
            return true;
        }
        return false;
    }
    let m = ev.mods;
    if ev.is_command('f') && !m.shift && !m.alt {
        if !st::find_available(s) {
            return false;
        }
        s.active_tab = ViewTab::Storage;
        st::enter_files(s);
        tx.focus(SEARCH_KEY, true);
        return true;
    }
    if s.active_tab != ViewTab::Storage {
        return false;
    }
    let typing = tx.text_focused();
    let in_search = tx.focused() == Some(SEARCH_KEY);
    let plain = !(m.alt || m.ctrl || m.cmd || m.logo);
    let files = sw(s).files_mode;
    match &ev.key {
        Key::Escape if plain => {
            if st::escape_search(s) {
                if !sw(s).files_mode {
                    tx.blur();
                }
                return true;
            }
            if sw(s).clean_on() {
                st::clean_exit(s);
                return true;
            }
            false
        }
        Key::Left | Key::Right if m.alt && !m.ctrl && !m.shift && !m.logo => {
            if matches!(ev.key, Key::Left) {
                st::go_back(s);
            } else {
                st::go_forward(s);
            }
            st::flush_scroll(s, tx);
            true
        }
        Key::Up if m.alt && !typing && !files => {
            st::go_up(s);
            true
        }
        Key::Backspace if plain && !m.shift && !typing && !files => {
            st::go_up(s);
            true
        }
        Key::Delete if !typing && !m.alt && !m.ctrl && !m.cmd => {
            // Drive search results are never deleted from the app.
            if files && crate::ui::drives_state::showing_drive_hits(s) {
                return false;
            }
            let target = if files { sw(s).selected_hit_ref() } else { sw(s).selected_ref() };
            match target {
                Some(t) if st::can_delete(s) => {
                    st::ask_delete(s, &t, m.shift);
                    true
                }
                _ => false,
            }
        }
        Key::Down if plain && in_search && files => {
            if let Some(key) = st::move_selection(s, 0) {
                tx.blur();
                tx.scroll_into_view(key);
            }
            true
        }
        Key::Up | Key::Down if plain && !typing => {
            let delta = if matches!(ev.key, Key::Up) { -1 } else { 1 };
            match st::move_selection(s, delta) {
                Some(key) => {
                    tx.scroll_into_view(key);
                    true
                }
                None => false,
            }
        }
        Key::Enter if plain && in_search && files => {
            if s.search_edit.text.trim().is_empty() {
                return false;
            }
            sw_mut(s).search_selected = Some(0);
            if let Some(t) = sw(s).selected_hit_ref() {
                st::open_hit(s, &t);
                st::flush_scroll(s, tx);
            }
            true
        }
        Key::Enter if plain && !typing => {
            let target = if files { sw(s).selected_hit_ref() } else { sw(s).selected_ref() };
            match target {
                Some(t) => {
                    if files {
                        st::open_hit(s, &t);
                    } else {
                        st::activate(s, &t);
                    }
                    st::flush_scroll(s, tx);
                    true
                }
                None => false,
            }
        }
        _ => false,
    }
}
