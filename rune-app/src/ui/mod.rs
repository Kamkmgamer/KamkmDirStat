pub mod activity;
pub mod activity_layout;
pub mod commands;
pub mod processes;
pub mod fps;
pub mod activity_state;
pub mod dialogs;
pub mod explorer;
pub mod drives_bar;
pub mod drives_state;
pub mod history_state;
pub mod history_view;
pub mod workflow;
pub mod icons;
pub mod menus;
mod navigation;
pub mod results;
pub mod reveal;
pub mod server_state;
pub mod server_view;
#[cfg(test)]
mod server_tests;
pub mod shortcuts_storage;
pub mod monitor_dialog;
pub mod ports;
pub mod preferences;
pub mod reload;
pub mod shortcuts;
pub mod sidebar;
pub mod state;
pub mod storage;
pub mod storage_dialogs;
pub mod storage_state;
pub mod terminal;
pub mod theme_edit;
pub mod titlebar;
pub mod treemap;

use crate::ui::state::{AppState, ViewTab};
use rune::{Color, Cx, El, TextStyle, col, el, row, text};

pub const fn fs(size: f32) -> TextStyle {
    TextStyle::new(size, 400.0)
}

pub const fn fs_medium(size: f32) -> TextStyle {
    TextStyle::new(size, 550.0)
}

pub const fn fs_bold(size: f32) -> TextStyle {
    TextStyle::new(size, 650.0)
}

pub fn tool(label: &'static str, icon: El, palette: crate::theme::Palette) -> El {
    row().role("button").label(label).help(label).focusable(true).size(30.0, 30.0)
        .center().radius(5.0).hover(palette.hover).child(icon)
}

pub fn h_div(c: Color) -> El {
    el().w_full().h(1.0).fill(c)
}

pub fn v_div(c: Color) -> El {
    el().w(1.0).h_full().fill(c)
}

/// The app's `AppSpec::poll` hook: starts a search when the search box's text changed, and
/// steps a look change's circle.
pub fn poll(s: &mut AppState, t: f64, tx: &mut rune::Tx) -> bool {
    fps::sample(s, t);
    let revealed = reveal::poll(s, t, tx);
    s.update_sample_intervals();
    preferences::poll_update(s, tx);
    let workspace_changed = storage_state::poll(s)
        | storage::tools::poll(s, tx)
        | explorer::poll(s)
        | explorer::poll_transfers(s, tx)
        | explorer::poll_media(s, tx)
        | s.poll_activity(tx)
        | s.poll_history(tx)
        | revealed;
    if workspace_changed {
        s.workspace_poll_rev = s.workspace_poll_rev.wrapping_add(1);
    }
    workspace_changed | terminal::poll(s, t, tx)
}

#[derive(Hash)]
struct WorkspaceLiveKey {
    workspace_poll_rev: u64,
    display_revision: u64,
    process_display_revision: u64,
    monitor_last_seq: u64,
    monitor_running: bool,
    paused_graph_revision: u64,
    scanning: bool,
    scan_files: usize,
    scan_dirs: usize,
    history_refreshed_ms: i64,
    history_loading: bool,
    drives_len: usize,
    has_notice: bool,
    has_mon_notice: bool,
    storage_view_id: usize,
    explorer_key: (u64, u64, u64, usize, bool, bool, bool),
}

fn workspace_live_key(s: &AppState) -> WorkspaceLiveKey {
    let ws = s.active_ws();
    let (scan_files, scan_dirs) = ws.scan_progress.as_ref().map_or((0, 0), |p| {
        (
            p.files.load(std::sync::atomic::Ordering::Relaxed),
            p.dirs.load(std::sync::atomic::Ordering::Relaxed),
        )
    });
    WorkspaceLiveKey {
        workspace_poll_rev: s.workspace_poll_rev,
        display_revision: ws.mon.display_revision,
        process_display_revision: ws.mon.process_display_revision,
        monitor_last_seq: ws.mon.last_seq,
        monitor_running: ws.monitor_running,
        paused_graph_revision: s.act.paused_graph_revision,
        scanning: ws.scanning,
        scan_files,
        scan_dirs,
        history_refreshed_ms: s.history_refreshed_ms,
        history_loading: s.hist.loading,
        drives_len: s.drives.len(),
        has_notice: s.notice.is_some(),
        has_mon_notice: ws.mon.notice.is_some(),
        storage_view_id: ws.storage.view_id,
        explorer_key: s.explorer.live_key(),
    }
}

pub fn view(s: &AppState, cx: &mut Cx<AppState>) -> El {
    navigation::observe(s);
    s.last_system_dark.set(cx.system_dark());
    reveal::observe(s, cx);
    let p = s.palette(cx.system_dark());
    // The minimize, maximize and close buttons Rune draws over the titlebar take the app theme's
    // ink: left to Rune they follow Windows' own light or dark setting, which a light theme on a
    // dark Windows (or the reverse) turns into pale symbols on a pale bar.
    cx.caption_color(p.text);
    let insets = cx.chrome_insets();
    let window = cx.window_size();
    let width = window.0;
    // While settings occupy the window, avoid building charts, thumbnails and file rows underneath.
    // While the terminal is maximized over the workspace, freeze the hidden workspace via `memo`.
    // While actively dragging a docked terminal resize handle, cache `workspace` keyed by its live
    // revision counters so pointer drag frames hit the cache at 0ms while live Activity charts,
    // scans, History, and Explorer updates STILL refresh smoothly in real time behind the terminal!
    let layout = if s.appearance_open {
        preferences::view(s, p, width, insets.leading)
    } else if s.terminal.covers_workspace() {
        rune::memo(
            "workspace-term-max-freeze",
            (
                s.active_tab as u8,
                s.machine_tab as u8,
                s.terminal.open,
                s.settings.sidebar_open,
                s.workflow.running,
                p.cache_key(),
                width.to_bits(),
                window.1.to_bits(),
            ),
            || workspace(s, p, insets, width),
        )
    } else if s.terminal.open && !s.terminal.is_popped_out() && s.terminal.is_dragging() {
        rune::memo(
            "workspace-term-drag-cache",
            (
                s.terminal.drag_seq(),
                s.active_tab as u8,
                s.machine_tab as u8,
                s.terminal.open,
                s.settings.sidebar_open,
                s.workflow.running,
                p.cache_key(),
                width.to_bits(),
                window.1.to_bits(),
                workspace_live_key(s),
            ),
            || workspace(s, p, insets, width),
        )
    } else {
        workspace(s, p, insets, width)
    };
    overlays(s, p, cx, el().w_full().h_full().fill(p.canvas).child(layout), window)
        .on_button(navigation::button)
        .on_paste_content(explorer::handle_global_paste)
        .on_drop_text(explorer::handle_global_drop_text)
        .accepts_drag(explorer::accepts_global_drop_files)
        .on_drop_files(explorer::handle_global_drop_files)
        .on_drop_hover(|s: &mut AppState, over, tx| {
            explorer::set_global_drop_hover(s, over, tx.drag_paths());
        })
}

fn workspace(s: &AppState, p: crate::theme::Palette, insets: rune::ChromeInsets, width: f32) -> El {
    if explorer::player_fullscreen(s) {
        let player_el = explorer::external_media_view(s, p, width)
            .unwrap_or_else(|| explorer::view(s, p, width));
        return col().w_full().h_full().child(player_el);
    }
    let mut main_row = row().w_full().grow(1.0).min_h(0.0);
    let compact_panel = s.settings.sidebar_open && s.machine_tab == state::MachineTab::Local
        && !matches!(s.active_tab, ViewTab::Storage | ViewTab::Explorer);
    let sidebar = s.settings.sidebar_open && !compact_panel && !explorer::player_active(s);
    let panel_width = if width < 1000.0 { 244.0 } else { 296.0 };
    let content_width = if sidebar { width - panel_width - 1.0 } else { width };
    if sidebar {
        main_row = main_row.child(sidebar::view(s, p).w(panel_width)).child(v_div(p.border));
    }

    let content = if let Some(media_el) = explorer::external_media_view(s, p, content_width) {
        media_el
    } else {
        match s.active_tab {
            ViewTab::Explorer => explorer::view(s, p, content_width).key("view-explorer"),
            ViewTab::Activity => activity::view(s, p, content_width).key("view-activity"),
            ViewTab::Storage => storage::view(s, p, content_width).key("view-storage"),
            ViewTab::History => history_view::view_history(s, p, content_width).key("view-history"),
            ViewTab::Events => history_view::view_events(s, p).key("view-events"),
        }
    };
    main_row = main_row.child(content);

    let mut layout = col()
            .w_full()
            .h_full()
            .child(titlebar::view(s, p, insets, width, compact_panel))
            .child(h_div(p.border))
            .child(main_row);
    if matches!(s.active_tab, ViewTab::Explorer | ViewTab::Storage) && !explorer::player_active(s) {
        let browsing = s.active_tab == ViewTab::Explorer;
        let mut bar = row().key("statusbar").w_full().h(if browsing { 32.0 } else { 26.0 })
            .px(12.0).gap(8.0).center_y().fill(p.chrome)
            .child(text(if browsing { explorer::footer(s) } else { s.footer_line() })
                .grow(1.0).min_w(0.0).font(fs(11.5)).color(p.text_muted).truncate());
        if browsing {
            bar = bar.child(explorer::view_controls(s, p));
        }
        layout = layout.child(h_div(p.border)).child(bar);
    }
    layout
}

fn overlays(s: &AppState, p: crate::theme::Palette, cx: &Cx<AppState>, mut root: El, window: (f32, f32)) -> El {
    if let Some(overlay) = fps::overlay(s, p) {
        root = root.child(overlay);
    }
    if let Some(term) = terminal::overlay(s, p, cx, window) {
        root = root.child(term);
    }
    if s.commands.open {
        root = root.child(commands::view(s, p, window));
    }
    if let Some(url_dialog) = explorer::media_url_dialog_view(s, p, window) {
        root = root.child(url_dialog);
    }
    // The Storage toast (deletes, Clean up, opening files, drive search) shows on every tab, as
    // the Go page's one toast does; the Storage view draws it itself.
    if s.active_tab != ViewTab::Storage {
        if let Some(t) = storage::toast_view(s, p) {
            root = root.child(t.key("storage-toast-global"));
        }
    }
    if let Some(toast) = monitor_dialog::toast(s, p) {
        root = root.child(toast);
    }
    if let Some(overlay) = dialogs::view_overlays(s, p) {
        root = root.child(overlay);
    }
    if let Some(c) = &s.act.confirm {
        root = root.child(monitor_dialog::view(s, c, p, window));
    }
    if let Some(d) = server_view::trust_dialog(s, p) {
        root = root.child(d);
    }
    for layer in popup_fallback(s, p) {
        root = root.child(layer);
    }
    if let Some(drop_banner) = explorer::media_drop_overlay_view(s, p) {
        root = root.child(drop_banner);
    }
    // Over everything: the old look while the new one opens as a circle.
    if let Some(reveal) = reveal::overlay(s) {
        root = root.child(reveal);
    }

    root
}

/// Draws a pop-up menu in the window where the platform has no native menus (Linux): Rune
/// hands the request to `App::on_popup_menu`, which keeps it in `popup_request`.
fn popup_fallback(s: &AppState, p: crate::theme::Palette) -> Vec<El> {
    let mut layer = Vec::new();
    let Some(req) = &s.popup_request else { return layer };
    let kit = rune_kit::Kit::from_palette(rune_kit::PaletteSeed { bg: p.surface_overlay, fg: p.text, accent: p.accent });
    rune_kit::Menu::from_popup_menu("popup-fallback", req, |s: &mut AppState, picked, tx: &mut rune::Tx| {
        s.popup_request = None;
        tx.resolve_popup_menu(picked);
    })
    .build_overlay(&kit, &mut layer);
    layer
}
