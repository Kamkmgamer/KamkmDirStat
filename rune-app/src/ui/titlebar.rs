//! Top navigation bar with integrated window titlebar, brand mark, icon view switcher
//! (Activity, Storage, History, Events), appearance icon trigger, and sidebar toggle.

use crate::theme::Palette;
use crate::ui::icons;
use crate::ui::state::{AppState, ViewTab};
use crate::ui::{fs, fs_medium};
use rune::{ChromeInsets, Color, El, Key, KeyEvent, Tx, el, row, text};

/// The tabs in the order they are drawn, with their names.
const TABS: [(ViewTab, &str); 5] =
    [(ViewTab::Explorer, "Explorer"), (ViewTab::Activity, "Activity"), (ViewTab::Storage, "Storage"), (ViewTab::History, "History"), (ViewTab::Events, "Events")];

/// Left and Right move to the previous or next tab, Home and End to the first or last, as the
/// Go page's tab buttons do (`monitor.js`). Returns the tab to show.
pub fn tab_key(current: ViewTab, key: &Key) -> Option<ViewTab> {
    let i = TABS.iter().position(|(t, _)| *t == current)?;
    let n = TABS.len();
    let next = match key {
        Key::Home => 0,
        Key::End => n - 1,
        Key::Left => (i + n - 1) % n,
        Key::Right => (i + 1) % n,
        _ => return None,
    };
    Some(TABS[next].0)
}

/// A view tab, with its shortcut in its tooltip as the Go page's titles have it.
fn nav_tab(label: &str, tab: ViewTab, active: bool, shortcut: &str, icon: El, p: Palette, compact: bool) -> El {
    let key = format!("tab-{label}");
    let button = row()
        .key(key)
        .role("tab")
        .label(label)
        .help(shortcut.to_owned())
        .on_key(move |s: &mut AppState, ev: &KeyEvent, tx: &mut Tx| {
            if ev.mods.ctrl || ev.mods.alt || ev.mods.cmd || ev.mods.shift {
                return false;
            }
            let Some(next) = tab_key(tab, &ev.key) else { return false };
            s.set_tab(next);
            if let Some((_, name)) = TABS.iter().find(|(t, _)| *t == next) {
                tx.focus(format!("tab-{name}"), true);
            }
            true
        })
        .checked(active)
        .focusable(true)
        .h(30.0)
        .px(11.0)
        .gap(7.0)
        .center_y()
        .radius(6.0)
        .fill(if active { p.surface_raised } else { Color::TRANSPARENT })
        .border(1.0, if active { p.border } else { Color::TRANSPARENT })
        .hover(p.hover)
        .on_press(move |s: &mut AppState| s.set_tab(tab))
        .child(icon);
    if compact && !active {
        return button;
    }
    button.child(
            text(label)
                .font(if active { fs_medium(12.5) } else { fs(12.5) })
                .color(if active { p.text } else { p.text_muted }),
        )
}


pub fn view(s: &AppState, p: Palette, insets: ChromeInsets, width: f32, compact_panel: bool) -> El {
    let available = width - insets.leading - insets.trailing - if compact_panel { 258.0 } else { 0.0 };
    let compact = available < if s.workflow.running { 794.0 } else { 754.0 };
    let mut tabs = row().gap(2.0).center_y();
    for (tab, label) in TABS {
        let active = s.active_tab == tab;
        let ink = if active { p.accent_text } else { p.text_muted };
        let icon = match tab {
            ViewTab::Explorer => icons::folder(15.0, ink),
            ViewTab::Activity => icons::pulse(15.0, ink),
            ViewTab::Storage => icons::drive(15.0, ink),
            ViewTab::History => icons::history(15.0, ink),
            ViewTab::Events => icons::alert(15.0, ink),
        };
        let hint = super::commands::hint(s, &label.to_ascii_lowercase());
        tabs = tabs.child(nav_tab(label, tab, active, &hint, icon, p, compact));
    }

    let theme_btn = row()
        .key("btn-appearance")
        .role("button")
        .label("Settings")
        .help(if cfg!(target_os = "macos") { "Settings (⌘,)" } else { "Settings (Ctrl+,)" })
        .focusable(true)
        .size(30.0, 30.0)
        .center()
        .radius(6.0)
        .fill(if s.appearance_open { p.hover } else { Color::TRANSPARENT })
        .hover(p.hover)
        .on_press_tx(|s: &mut AppState, tx| {
            super::preferences::open(s);
            tx.instant();
        })
        .child(icons::settings(16.0, p.text_muted));

    let side_btn = row()
        .key("btn-sidebar")
        .role("button")
        .label("Connection panel")
        .help(if cfg!(target_os = "macos") {
            "Show or hide the connection panel (⌘B)"
        } else {
            "Show or hide the connection panel (Ctrl+B)"
        })
        .focusable(true)
        .size(30.0, 30.0)
        .center()
        .radius(6.0)
        .fill(Color::TRANSPARENT)
        .hover(p.hover)
        .on_press(|s: &mut AppState| {
            s.settings.sidebar_open = !s.settings.sidebar_open;
            s.save_prefs();
        })
        .child(icons::panel(15.0, p.text_muted));

    let mut bar = row()
        .w_full()
        .h(44.0)
        .gap(6.0)
        .center_y()
        .fill(p.chrome)
        .window_drag();

    if insets.leading > 0.0 {
        bar = bar.child(el().w(insets.leading));
    }

    bar = bar
        .child(
            row()
                .pl(14.0)
                .pr(10.0)
                .center_y()
                .label("KamkmDirStat")
                .child(icons::logo_mark()),
        )
        .child(tabs);
    if s.workflow.running {
        bar = bar.child(
            row().key("workflow-pause").role("button").label("Pause workflow tracking").focusable(true)
                .h(28.0).px(6.0).center_y().hover(p.hover).radius(5.0)
                .help("Pause workflow tracking")
                .child(icons::pause(16.0, p.accent_text))
                .on_press(|s: &mut AppState| s.workflow.pause()),
        );
    }
    bar = bar.child(el().grow(1.0).h_full().window_drag());
    if compact_panel {
        bar = bar.child(row().w(248.0).child(super::sidebar::machine_segment(s, p)));
    }
    bar = bar
        .child(
            row()
                .gap(2.0)
                .pr(if insets.trailing > 0.0 { 6.0 } else { 10.0 })
                .center_y()
                .child(super::tool("Find a command", icons::search(16.0, p.text_muted), p)
                    .key("commands-open").help(super::commands::hint(s, "palette"))
                    .on_press_tx(super::commands::open))
                .child(super::tool(
                    "Toggle terminal",
                    icons::terminal(15.5, if s.terminal.open { p.accent_text } else { p.text_muted }),
                    p,
                )
                    .key("btn-terminal")
                    .fill(if s.terminal.open { p.accent_surface } else { Color::TRANSPARENT })
                    .help(super::commands::hint(s, "terminal"))
                    .on_press_tx(super::terminal::toggle))
                .child(theme_btn)
                .child(side_btn),
        );

    if insets.trailing > 0.0 {
        bar = bar.child(el().w(insets.trailing));
    }

    bar
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrow_keys_home_and_end_move_between_tabs() {
        assert_eq!(tab_key(ViewTab::Activity, &Key::Right), Some(ViewTab::Storage));
        assert_eq!(tab_key(ViewTab::Activity, &Key::Left), Some(ViewTab::Explorer));
        assert_eq!(tab_key(ViewTab::Events, &Key::Right), Some(ViewTab::Explorer));
        assert_eq!(tab_key(ViewTab::History, &Key::Home), Some(ViewTab::Explorer));
        assert_eq!(tab_key(ViewTab::Storage, &Key::End), Some(ViewTab::Events));
        assert_eq!(tab_key(ViewTab::Storage, &Key::Enter), None);
    }
}
