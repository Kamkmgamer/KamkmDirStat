//! Searchable app commands and user-defined keyboard bindings.
use super::{
    fs, fs_medium, h_div, icons,
    preferences::{self, Page},
    state::{AppState, ViewTab},
};
use crate::{settings::PerformanceProfile, theme::Palette};
use rune::{El, Key, KeyEvent, ScrollSpec, TextEdit, Tx, col, row, text, text_input};

#[derive(Default)]
pub struct Commands {
    pub open: bool,
    query: TextEdit,
    cursor: usize,
    pub(super) recording: Option<&'static str>,
    message: String,
}

type Action = (&'static str, &'static str, &'static str);
const ACTIONS: &[Action] = &[
    ("palette", "Find a command", "Ctrl+K"),
    ("terminal", "Toggle terminal", "Ctrl+J"),
    ("media-url", "Play media URL (Open network stream)", "Ctrl+N"),
    ("explorer", "Open Explorer", "Ctrl+5"),
    ("activity", "Open Activity", "Ctrl+2"),
    ("storage", "Open Storage", "Ctrl+1"),
    ("history", "Open History", "Ctrl+3"),
    ("events", "Open Events", "Ctrl+4"),
    ("sidebar", "Toggle connection panel", "Ctrl+B"),
    ("settings", "Open Settings", "Ctrl+,"),
    ("appearance", "Themes and appearance", ""),
    ("keys", "Customize shortcuts", ""),
    ("updates", "Manage updates", ""),
    ("drives", "Refresh drives", ""),
    ("ports", "Inspect open ports and connections", ""),
    ("compare", "Compare folders in split pane", ""),
    ("compress", "Compress selected Explorer items…", ""),
    ("storage-tools", "Storage tools, advanced search, reports, schedules and alerts", ""),
    ("insights", "Open Storage Insights (timeline & duplicates)", ""),
    ("sessions", "Explorer tab sessions", ""),
    ("shelf", "Toggle Explorer Shelf", ""),
    ("balanced", "Use Balanced profile", ""),
    ("performance", "Use Performance profile", ""),
    ("saver", "Use Power saver profile", ""),
];

fn binding<'a>(s: &'a AppState, action: &Action) -> &'a str {
    s.settings
        .keybindings
        .get(action.0)
        .map_or(action.2, String::as_str)
}
fn display(combo: &str) -> String {
    if cfg!(target_os = "macos") {
        if let Some(rest) = combo.strip_prefix("Ctrl+Shift+") {
            format!("⇧⌘{rest}")
        } else {
            combo.replace("Ctrl+", "⌘")
        }
    } else {
        combo.into()
    }
}
pub fn hint(s: &AppState, id: &str) -> String {
    let a = ACTIONS.iter().find(|a| a.0 == id).unwrap();
    let bound = binding(s, a);
    if bound.is_empty() {
        a.1.into()
    } else {
        format!("{} ({})", a.1, display(bound))
    }
}

pub fn open(s: &mut AppState, tx: &mut Tx) {
    s.commands = Commands {
        open: true,
        ..Default::default()
    };
    tx.focus_when_shown("commands-search", true);
    tx.instant();
}
fn close(s: &mut AppState, tx: &mut Tx) {
    s.commands.open = false;
    tx.blur();
    tx.instant();
}
fn run_action(s: &mut AppState, id: &str) -> bool {
    match id {
        "explorer" => s.set_tab(ViewTab::Explorer),
        "activity" => s.set_tab(ViewTab::Activity),
        "storage" => s.set_tab(ViewTab::Storage),
        "history" => s.set_tab(ViewTab::History),
        "events" => s.set_tab(ViewTab::Events),
        "drives" => s.refresh_drives(),
        "terminal" => {
            s.terminal.open = !s.terminal.open;
            s.terminal.focused = s.terminal.open;
        }
        "media-url" => super::explorer::open_media_url_dialog_state(s),
        "ports" => super::ports::open(s),
        "compare" => super::explorer::run_folder_compare(s),
        "compress" => super::explorer::compress_selected(s),
        "storage-tools" => super::storage::tools::open(s),
        "insights" => {
            s.tools.open = false;
            s.machine_tab = crate::ui::state::MachineTab::Local;
            s.set_tab(ViewTab::Storage);
            if super::storage::insights::available(s) {
                super::storage::insights::toggle(s);
            } else {
                super::storage_state::toast(s, "Scan a drive or folder first to open Storage Insights.");
            }
        }
        "sessions" => super::explorer::open_sessions_dialog(s),
        "shelf" => {
            s.machine_tab = crate::ui::state::MachineTab::Local;
            s.set_tab(ViewTab::Explorer);
            super::explorer::toggle_shelf(s);
        }
        "sidebar" => {
            s.settings.sidebar_open = !s.settings.sidebar_open;
            s.save_prefs();
        }
        "settings" | "appearance" | "keys" | "updates" => {
            preferences::open(s);
            s.preferences.page = match id {
                "appearance" => Page::Appearance,
                "keys" => Page::Shortcuts,
                "updates" => Page::Updates,
                _ => Page::General,
            };
        }
        "balanced" | "performance" | "saver" => {
            let profile = match id {
                "performance" => PerformanceProfile::Performance,
                "saver" => PerformanceProfile::PowerSaver,
                _ => PerformanceProfile::Balanced,
            };
            s.settings.set_performance_profile(Some(profile));
            s.save_prefs();
            s.update_sample_intervals();
            super::storage_state::toast(s, "Performance profile applied.");
        }
        _ => return false,
    }
    true
}

fn run(s: &mut AppState, id: &str, tx: &mut Tx) {
    if s.commands.open {
        close(s, tx);
    }
    if id == "palette" {
        open(s, tx);
    } else if id == "terminal" {
        super::terminal::toggle(s, tx);
    } else if id == "media-url" {
        super::explorer::open_media_url_dialog(s, tx);
    } else {
        run_action(s, id);
    }
}

pub fn run_global(s: &mut AppState, e: &KeyEvent) -> bool {
    if s.explorer.media_showing() {
        return false;
    }
    let Some(combo) = chord(e) else { return false };
    let Some(a) = ACTIONS
        .iter()
        .find(|a| a.0 != "palette" && binding(s, a) == combo)
    else {
        return false;
    };
    run_action(s, a.0)
}

fn matching(s: &AppState) -> Vec<&'static Action> {
    let q = s.commands.query.text.trim().to_lowercase();
    ACTIONS
        .iter()
        .skip(1)
        .filter(|a| {
            let label = a.1.to_lowercase();
            q.split_whitespace()
                .all(|word| label.contains(word) || a.0.contains(word))
        })
        .collect()
}

fn chord(e: &KeyEvent) -> Option<String> {
    if e.mods.alt || !e.mods.cmd {
        return None;
    }
    #[cfg(target_os = "macos")]
    if e.mods.ctrl {
        return None;
    }
    #[cfg(not(target_os = "macos"))]
    if e.mods.logo {
        return None;
    }
    let Key::Command(c) = e.key else { return None };
    if !c.is_ascii_alphanumeric() && c != ',' {
        return None;
    }
    Some(format!(
        "Ctrl+{}{}",
        if e.mods.shift { "Shift+" } else { "" },
        c.to_ascii_uppercase()
    ))
}

fn record(s: &mut AppState, id: &str, e: &KeyEvent) {
    if e.key == Key::Escape {
        s.commands.recording = None;
        s.commands.message.clear();
        return;
    }
    let Some(key) = chord(e) else {
        s.commands.message = if cfg!(target_os = "macos") {
            "Use ⌘ with a letter or number. Shift is optional.".into()
        } else {
            "Use Ctrl with a letter or number. Shift is optional.".into()
        };
        return;
    };
    let reserved = [
        "Ctrl+A",
        "Ctrl+C",
        "Ctrl+V",
        "Ctrl+X",
        "Ctrl+Z",
        "Ctrl+Y",
        "Ctrl+L",
        "Ctrl+W",
        "Ctrl+T",
        "Ctrl+R",
        "Ctrl+F",
        "Ctrl+Shift+N",
        "Ctrl+Shift+C",
        "Ctrl+Shift+S",
        "Ctrl+Shift+T",
        "Ctrl+Shift+1",
        "Ctrl+Shift+2",
        "Ctrl+Shift+Z",
        "Ctrl+0",
    ];
    let macos_reserved = cfg!(target_os = "macos")
        && matches!(key.as_str(), "Ctrl+Q" | "Ctrl+H" | "Ctrl+M");
    if reserved.contains(&key.as_str())
        || macos_reserved
        || ACTIONS.iter().any(|a| a.0 != id && binding(s, a) == key)
    {
        s.commands.message = format!(
            "{} is already assigned. Try a different shortcut.",
            display(&key)
        );
        return;
    }
    s.settings.keybindings.insert(id.into(), key);
    s.commands.recording = None;
    s.commands.message.clear();
    s.save_prefs();
}

/// Returns true when `e` matches the user's bound terminal toggle shortcut (default `Ctrl+J` / `⌘J`).
pub fn is_terminal_toggle(s: &AppState, e: &KeyEvent) -> bool {
    let Some(combo) = chord(e) else { return false };
    ACTIONS
        .iter()
        .find(|a| a.0 == "terminal")
        .is_some_and(|a| binding(s, a) == combo)
}

/// Some(false) leaves typing to the palette field without triggering shortcuts behind it.
pub fn capture(s: &mut AppState, e: &KeyEvent, tx: &mut Tx) -> Option<bool> {
    if s.server.trust.is_some()
        || s.confirm.is_some()
        || s.storage_ui.confirm.is_some()
        || s.act.confirm.is_some()
        || s.popup_request.is_some()
        || s.ports.open
        || super::explorer::dialog_open(s)
        || s.explorer.media_showing()
    {
        return None;
    }
    if s.appearance_open {
        if s.preferences.page == Page::Shortcuts
            && let Some(id) = s.commands.recording
        {
            record(s, id, e);
            return Some(true);
        }
        return None;
    }
    if s.commands.open {
        let actions = matching(s);
        let n = actions.len().max(1);
        let i = s.commands.cursor.min(n - 1);
        match e.key {
            Key::Escape => close(s, tx),
            Key::Enter => {
                if let Some(a) = actions.get(i) {
                    run(s, a.0, tx);
                }
            }
            Key::Down | Key::Up | Key::Tab => {
                let back = e.key == Key::Up || e.key == Key::Tab && e.mods.shift;
                let next = (i + if back { n - 1 } else { 1 }) % n;
                s.commands.cursor = next;
                if let Some(a) = actions.get(next) {
                    tx.scroll_into_view(format!("cmd-{}", a.0));
                }
            }
            _ => return Some(false),
        }
        return Some(true);
    }
    // The terminal toggle shortcut (Ctrl+J / ⌘J) always opens or hides the terminal,
    // even while the terminal itself holds keyboard focus.
    if is_terminal_toggle(s, e) {
        super::terminal::toggle(s, tx);
        return Some(true);
    }
    // While the terminal is open and focused inside the main window, route all other keys to it
    // so shell chords (Ctrl+C, Ctrl+K, Ctrl+L, Ctrl+W, Ctrl+R, etc.) never fire app shortcuts.
    if !s.terminal.is_popped_out()
        && let Some(used) = super::terminal::capture_key(s, e, tx)
    {
        return Some(used);
    }
    let combo = chord(e)?;
    if let Some(a) = ACTIONS.iter().find(|a| binding(s, a) == combo) {
        run(s, a.0, tx);
        return Some(true);
    }
    None
}

pub fn view(s: &AppState, p: Palette, (w, h): (f32, f32)) -> El {
    let matches = matching(s);
    let mut results = col()
        .w_full()
        .padding(6.0)
        .max_h((h - 145.0).clamp(40.0, 368.0))
        .scroll(ScrollSpec::default());
    if matches.is_empty() {
        results = results.child(
            text("No matching commands")
                .font(fs(13.0))
                .color(p.text_muted)
                .padding(15.0),
        );
    }
    for (i, a) in matches.iter().enumerate() {
        let id = a.0;
        results = results.child(
            row()
                .key(format!("cmd-{id}"))
                .role("button")
                .label(a.1)
                .w_full()
                .h(38.0)
                .px(12.0)
                .gap(10.0)
                .center_y()
                .radius(6.0)
                .fill(if s.commands.cursor.min(matches.len() - 1) == i {
                    p.accent_surface
                } else {
                    p.surface_overlay
                })
                .hover(p.hover)
                .on_press_tx(move |s: &mut AppState, tx| run(s, id, tx))
                .child(
                    text(a.1)
                        .font(fs_medium(13.0))
                        .color(p.text)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                )
                .child(
                    text(display(binding(s, a)))
                        .font(fs(12.0))
                        .color(p.text_muted),
                ),
        );
    }
    let mut dim = rune::Color::BLACK;
    dim.a = 0.35;
    col()
        .key("commands-backdrop")
        .w_full()
        .h_full()
        .absolute(0.0, 0.0)
        .items_center()
        .pt((h * 0.14).min(90.0))
        .fill(dim)
        .on_press_tx(close)
        .child(
            col()
                .key("commands-panel")
                .role("dialog")
                .label("Commands")
                .w((w - 32.0).clamp(1.0, 520.0))
                .fill(p.surface_overlay)
                .radius(12.0)
                .border(1.0, p.border_strong)
                .clip_rounded(12.0)
                .on_press(|_: &mut AppState| {})
                .child(
                    row()
                        .h(50.0)
                        .w_full()
                        .center_y()
                        .gap(10.0)
                        .px(16.0)
                        .child(icons::search(17.0, p.accent_text))
                        .child(
                            text_input(&s.commands.query, fs(14.0))
                                .key("commands-search")
                                .label("Find a command")
                                .single_line()
                                .grow(1.0)
                                .min_w(0.0)
                                .placeholder("Find a command…", p.text_muted)
                                .color(p.text)
                                .on_edit(|s: &mut AppState| {
                                    s.commands.cursor = 0;
                                    &mut s.commands.query
                                }),
                        )
                        .child(
                            super::tool("Close", icons::x(14.0, p.text_muted), p)
                                .on_press_tx(close),
                        ),
                )
                .child(h_div(p.border))
                .child(results),
        )
}

pub fn bindings(s: &AppState, p: Palette, mut body: El) -> El {
    body = body.child(
        row()
            .w_full()
            .center_y()
            .child(
                text("App commands")
                    .font(fs_medium(15.0))
                    .color(p.text)
                    .grow(1.0),
            )
            .child(
                row()
                    .key("keys-reset")
                    .role("button")
                    .label("Reset shortcuts")
                    .focusable(true)
                    .hover(p.hover)
                    .padding(6.0)
                    .child(text("Reset all").color(p.accent_text).font(fs_medium(12.5)))
                    .on_press(|s: &mut AppState| {
                        s.commands = Default::default();
                        s.settings.keybindings.clear();
                        s.save_prefs();
                    }),
            ),
    );
    for a in ACTIONS {
        let id = a.0;
        let active = s.commands.recording == Some(id);
        let label = if active {
            "Press keys…".into()
        } else if binding(s, a).is_empty() {
            "Assign".into()
        } else {
            display(binding(s, a))
        };
        body = body.child(h_div(p.border)).child(
            row()
                .w_full()
                .gap(10.0)
                .center_y()
                .child(
                    text(a.1)
                        .font(fs(13.0))
                        .color(p.text)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                )
                .child(
                    row()
                        .key(format!("bind-{id}"))
                        .focusable(true)
                        .role("button")
                        .label(a.1)
                        .radius(6.0)
                        .border(1.0, if active { p.accent } else { p.border })
                        .px(12.0)
                        .h(29.0)
                        .center()
                        .hover(p.hover)
                        .child(text(label).font(fs_medium(12.0)).color(p.text))
                        .on_press(move |s: &mut AppState| {
                            s.commands.recording = (!active).then_some(id);
                            s.commands.message.clear();
                        }),
                ),
        );
        if active && !s.commands.message.is_empty() {
            body = body.child(
                text(s.commands.message.clone())
                    .font(fs(12.0))
                    .color(p.error_fg)
                    .w_full()
                    .wrap(),
            );
        }
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(c: char) -> KeyEvent {
        KeyEvent {
            key: Key::Command(c),
            mods: rune::Mods {
                ctrl: !cfg!(target_os = "macos"),
                cmd: true,
                ..Default::default()
            },
        }
    }

    #[test]
    fn rebinding_cannot_steal_clipboard_or_other_app_keys() {
        let mut s = AppState::default();
        for key in ['c', '2', 'z', 'j'] {
            record(&mut s, "palette", &command(key));
            assert!(!s.commands.message.is_empty());
            assert!(s.settings.keybindings.is_empty());
        }
        record(&mut s, "palette", &command('g'));
        assert_eq!(s.settings.keybindings["palette"], "Ctrl+G");
        record(&mut s, "history", &command('g'));
        assert!(!s.settings.keybindings.contains_key("history"));
    }

    #[test]
    fn palette_filters_and_opens_the_selected_view() {
        let mut rt = crate::build_app()
            .init(AppState::default)
            .headless_runtime((1000.0, 680.0), rune::Env::new(true, 1.0));
        rt.frame(0.0);
        rt.key(command('k'));
        rt.frame(0.016);
        assert!(rt.find("commands-search").is_some());
        assert!(crate::ui::reload::blocked(&rt.state).is_some());
        rt.key(KeyEvent {
            key: Key::Text("open hist".into()),
            mods: Default::default(),
        });
        rt.frame(0.016);
        assert_eq!(matching(&rt.state).len(), 1);
        rt.key(KeyEvent {
            key: Key::Enter,
            mods: Default::default(),
        });
        rt.frame(0.016);
        assert_eq!(rt.state.active_tab, ViewTab::History);
        assert!(!rt.state.commands.open);
    }
}
