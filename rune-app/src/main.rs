// Release builds on Windows run without a console window.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod backend;
mod format;
mod settings;
mod theme;
mod ui;

use crate::theme::AppearanceMode;
use crate::ui::state::{AppState, ViewTab};
use rune::{App, AppSpec, ColorScheme, Titlebar};

/// Screenshot runs pick the theme and appearance with KAMKM_THEME (a theme id) and
/// KAMKM_MODE (light, dark or system), so every scene can be captured in every look.
fn snap_overrides(s: &mut AppState) {
    if let Ok(id) = std::env::var("KAMKM_THEME") {
        s.settings.theme = id;
    }
    match std::env::var("KAMKM_MODE").as_deref() {
        Ok("light") => s.settings.mode = AppearanceMode::Light,
        Ok("dark") => s.settings.mode = AppearanceMode::Dark,
        Ok("system") => s.settings.mode = AppearanceMode::System,
        _ => {}
    }
}

/// Adds and selects a custom theme, for the scenes that show custom-theme actions.
fn add_demo_custom_theme(s: &mut AppState) {
    let t = theme::parse_theme_file(
        r##"{"version":1,"name":"Nyx","appearance":"dark","colors":{"canvas":"#000000","accent":"#8a7fe8","surface":"#0d0c20"},"variants":{"light":{"canvas":"#f7f6ff","accent":"#5b4fd1"}}}"##,
    )
    .expect("demo theme");
    if let Ok(id) = s.save_custom_theme(t, None) {
        s.settings.theme = id;
    }
}

/// Runs reads that normally go to a background thread at once, so the snapshot shows them.
fn read_now(s: &mut AppState, f: impl FnOnce(&mut AppState)) {
    let handle = s.handle.take();
    f(s);
    s.handle = handle;
}

fn demo_scene(s: &mut AppState, tab: ViewTab) {
    snap_overrides(s);
    let dark = s.settings.mode != AppearanceMode::Light;
    s.load_demo_data(dark);
    s.active_tab = tab;
    read_now(s, |s| match tab {
        ViewTab::History => s.load_history(),
        ViewTab::Events => s.load_events(),
        _ => {}
    });
}

/// Shows a section being resized, with its size badge.
fn demo_resize(s: &mut AppState) {
    use ui::activity_layout as dl;
    let ids = s.act.dash.visible(false);
    let base = s.act.dash.sizes_of(&ids, false);
    let home = dl::layout(&ids, &base).pos["cpu"];
    s.act.resize = Some(ui::activity::CardResize {
        id: "cpu",
        edge: "se",
        ids,
        base,
        home,
        order: s.act.dash.order.clone(),
        key: String::new(),
        pointer: [0.0, 0.0],
        free: false,
    });
}

/// Asks to force-end another account's process on a Linux server where sudo needs a password.
fn demo_confirm(s: &mut AppState) {
    if let Some(h) = s.local.mon.hello.as_mut() {
        h.platform = "linux".into();
        h.privilege = "sudo-password".into();
        h.user = "kamal".into();
    }
    let p = s.local.monitor_sample.as_ref().and_then(|m| m.processes.iter().find(|p| p.name == "svchost.exe").cloned());
    if let Some(p) = p {
        s.ask_end_process(&p, true);
    }
}

fn main() {
    let spec = AppSpec::<AppState> {
        scenes: &[
            ("default", |s| snap_overrides(s)),
            ("activity", |s| demo_scene(s, ViewTab::Activity)),
            ("activity-mono", |s| {
                s.settings.theme = "mono".into();
                s.settings.mode = AppearanceMode::Dark;
                demo_scene(s, ViewTab::Activity)
            }),
            ("storage", |s| demo_scene(s, ViewTab::Storage)),
            ("storage-light", |s| {
                s.settings.mode = AppearanceMode::Light;
                demo_scene(s, ViewTab::Storage)
            }),
            ("history", |s| demo_scene(s, ViewTab::History)),
            ("history-inspect", |s| {
                demo_scene(s, ViewTab::History);
                // A time 60% of the way across the recorded samples.
                let Some(d) = s.hist.data.as_ref() else { return };
                let t = d.from_ms + (d.to_ms - d.from_ms) * 3 / 5;
                read_now(s, |s| s.inspect_history_time(t));
                s.hist.hover = Some(t);
                s.hist.hover_x = 560.0;
            }),
            ("events", |s| {
                snap_overrides(s);
                ui::history_state::demo_store_events(&s.history, "local", chrono::Utc::now().timestamp_millis());
                demo_scene(s, ViewTab::Events);
            }),
            ("activity-processes", |s| {
                demo_scene(s, ViewTab::Activity);
                s.act.dash.order.retain(|id| *id != "procs");
                s.act.dash.order.insert(0, "procs");
            }),
            ("activity-layout", |s| {
                demo_scene(s, ViewTab::Activity);
                s.layout_editing = true;
                s.act.dash.hidden.insert("tile-gpu");
                s.act.dash.hidden.insert("gpu");
            }),
            ("activity-resize", |s| {
                demo_scene(s, ViewTab::Activity);
                s.layout_editing = true;
                demo_resize(s);
            }),
            ("monitor-confirm", |s| {
                demo_scene(s, ViewTab::Activity);
                demo_confirm(s);
            }),
            ("toast", |s| {
                demo_scene(s, ViewTab::History);
                s.show_toast("Monitoring history of this computer cleared.".into(), String::new(), false);
            }),
            ("appearance", |s| {
                demo_scene(s, ViewTab::Storage);
                s.appearance_open = true;
            }),
            ("theme-editor", |s| {
                demo_scene(s, ViewTab::Storage);
                s.appearance_open = true;
                s.open_theme_editor(false);
                s.theme_draft.name = rune::TextEdit::new("Sunset");
                s.set_draft_color(ui::theme_edit::ColorField::Accent, "#e8590c".into());
            }),
            ("theme-picker", |s| {
                demo_scene(s, ViewTab::Storage);
                s.appearance_open = true;
                s.open_theme_editor(false);
                s.theme_draft.picker = Some(ui::theme_edit::ColorField::Accent);
            }),
            ("theme-import", |s| {
                demo_scene(s, ViewTab::Storage);
                s.appearance_open = true;
                s.open_theme_file_pane(false);
            }),
            ("theme-export", |s| {
                demo_scene(s, ViewTab::Storage);
                add_demo_custom_theme(s);
                s.appearance_open = true;
                s.open_theme_file_pane(true);
            }),
            ("theme-delete", |s| {
                demo_scene(s, ViewTab::Storage);
                add_demo_custom_theme(s);
                s.appearance_open = true;
                s.ask_delete_theme();
            }),
        ],
        ..AppSpec::new("KamkmDirStat", (1320.0, 850.0), AppState::default, ui::view)
    };

    let app = App::new(spec)
        .color_scheme(ColorScheme::System)
        .titlebar(Titlebar::new(44.0))
        // Platforms without native pop-up menus (Linux) draw them in the window.
        .on_popup_menu(|s: &mut AppState, req, _| s.popup_request = Some(req))
        .on_key_capture(ui::shortcuts::on_key_capture);
    let handle = app.handle();
    let ready_handle = handle.clone();
    app.init(move || AppState::new(Some(handle)))
        .on_ready(move |_| {
            let h = ready_handle.clone();
            h.update(|s, _| {
                s.start_local_monitor();
                s.start_history_updates();
            });
        })
        .run();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::state::{HistoryMetric, MachineTab};
    use rune::{Env, Runtime};

    /// Lets scroll reveals and other animations finish.
    fn settle(rt: &mut Runtime<AppState>) {
        for _ in 0..90 {
            rt.frame(1.0 / 60.0);
        }
    }

    /// Taps once scroll reveals have finished, as a person would.
    fn tap_settled(rt: &mut Runtime<AppState>, key: &str) {
        settle(rt);
        tap(rt, key);
    }

    fn tap(rt: &mut Runtime<AppState>, key: &str) {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("missing element key: {key}"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
    }

    #[test]
    fn creates_exports_imports_and_deletes_custom_themes() {
        let mut state = AppState::default();
        state.load_demo_data(true);
        state.appearance_open = true;
        let mut rt = Runtime::new(state, ui::view, (1320.0, 850.0), Env::new(true, 1.0));
        rt.frame(0.0);

        // New theme: the editor starts from the current theme and previews the draft.
        tap_settled(&mut rt, "theme-new");
        assert!(rt.find("theme-editor").is_some());
        rt.state.theme_draft.name = rune::TextEdit::new("Sunset");
        rt.state.set_draft_color(ui::theme_edit::ColorField::Accent, "#e8590c".into());
        rt.frame(1.0 / 60.0);
        let shown = rt.state.palette(true);
        assert!(shown.accent.r > shown.accent.b, "the window previews the draft accent");

        // A bad colour is refused with a message.
        rt.state.theme_draft.dark = rune::TextEdit::new("not a colour");
        rt.frame(1.0 / 60.0);
        settle(&mut rt);
        tap_settled(&mut rt, "theme-save");
        assert!(rt.state.theme_draft.msg.is_some());
        rt.state.set_draft_color(ui::theme_edit::ColorField::Dark, "#16110f".into());
        rt.frame(1.0 / 60.0);
        tap_settled(&mut rt, "theme-save");
        assert_eq!(rt.state.settings.theme, "sunset");
        assert!(rt.state.is_custom_theme("sunset"));
        assert!(rt.find("theme-sunset").is_some());

        // Pressing blank space inside the dialog keeps it open.
        settle(&mut rt);
        tap_settled(&mut rt, "appearance-theme-label");
        assert!(rt.state.appearance_open, "a press inside the dialog must not close it");

        // Export shows the file; importing it again makes a second copy with its own id.
        tap_settled(&mut rt, "theme-export");
        let file = rt.state.theme_file_edit.text.clone();
        assert!(file.contains("\"name\": \"Sunset\""));
        tap_settled(&mut rt, "theme-file-close");
        tap_settled(&mut rt, "theme-import");
        rt.state.theme_file_edit = rune::TextEdit::new(file);
        rt.frame(1.0 / 60.0);
        tap_settled(&mut rt, "theme-import-go");
        assert_eq!(rt.state.settings.theme, "sunset-2");

        // Importing junk reports why.
        tap_settled(&mut rt, "theme-import");
        rt.state.theme_file_edit = rune::TextEdit::new("{ nope");
        rt.frame(1.0 / 60.0);
        tap_settled(&mut rt, "theme-import-go");
        assert!(rt.state.theme_file_msg.as_ref().is_some_and(|m| m.error));
        tap_settled(&mut rt, "theme-file-close");

        // Delete asks first, then falls back to Graphite.
        tap_settled(&mut rt, "theme-delete");
        assert!(rt.find("confirm-dialog").is_some());
        tap_settled(&mut rt, "confirm-ok");
        assert!(!rt.state.is_custom_theme("sunset-2"));
        assert_eq!(rt.state.settings.theme, "graphite");
        assert!(rt.state.is_custom_theme("sunset"));
    }

    #[test]
    fn switches_tabs_and_opens_appearance_dialog() {
        let mut state = AppState::default();
        state.load_demo_data(true);
        let mut rt = Runtime::new(state, ui::view, (1320.0, 850.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert_eq!(rt.state.active_tab, ViewTab::Activity);

        tap(&mut rt, "tab-Storage");
        assert_eq!(rt.state.active_tab, ViewTab::Storage);
        assert!(rt.find("treemap-canvas").is_some());

        tap(&mut rt, "btn-appearance");
        assert!(rt.state.appearance_open);
        assert!(rt.find("appearance-dialog").is_some());

        tap(&mut rt, "theme-ocean");
        assert_eq!(rt.state.settings.theme, "ocean");
        tap(&mut rt, "mode-Light");
        assert_eq!(rt.state.settings.mode, AppearanceMode::Light);
    }

    #[test]
    fn storage_navigation_search_and_cleanup_work() {
        let mut state = AppState::default();
        state.load_demo_data(true);
        let mut rt = Runtime::new(state, ui::view, (1320.0, 850.0), Env::new(true, 1.0));
        rt.frame(0.0);

        tap(&mut rt, "tab-Storage");
        // Navigate into largest directory ("Games", id=8 or whichever is first entry)
        let first_dir_id = rt.state.local.current_view.as_ref().unwrap().entries[0].id;
        tap(&mut rt, &format!("entry-{first_dir_id}"));
        assert_eq!(rt.state.local.current_dir, first_dir_id);

        // Go Back and Forward
        tap(&mut rt, "map-back");
        assert_eq!(rt.state.local.current_dir, 0);
        tap(&mut rt, "map-fwd");
        assert_eq!(rt.state.local.current_dir, first_dir_id);
        tap(&mut rt, "btn-up");
        assert_eq!(rt.state.local.current_dir, 0);

        // Search and filter by Videos
        tap(&mut rt, "btn-search-toggle");
        assert!(rt.state.local.search_open);
        tap(&mut rt, "kind-Videos");
        let hits = &rt.state.local.search_result.as_ref().unwrap().hits;
        assert_eq!(hits.len(), 2);

        // Open Clean up and find node_modules + target in demo tree
        tap(&mut rt, "btn-cleanup");
        assert!(rt.state.local.cleanup_open);
        assert!(rt.state.local.cleanup_items.len() >= 2);
    }

    #[test]
    fn history_and_machine_tabs_stay_independent() {
        let mut state = AppState::default();
        state.load_demo_data(true);
        let mut rt = Runtime::new(state, ui::view, (1320.0, 850.0), Env::new(true, 1.0));
        rt.frame(0.0);

        tap(&mut rt, "tab-History");
        assert_eq!(rt.state.active_tab, ViewTab::History);
        tap(&mut rt, "hm-Memory");
        assert_eq!(rt.state.history_metric, HistoryMetric::Memory);
        tap(&mut rt, "hr-24h");
        assert_eq!(rt.state.history_range_secs, 86400);

        // Switch to SSH server tab and back: local scan & monitor stay intact
        tap(&mut rt, "machine-SSH server");
        assert_eq!(rt.state.machine_tab, MachineTab::Remote);
        assert!(rt.state.local.tree.is_some());
        assert!(rt.state.local.monitor_running);
        tap(&mut rt, "machine-This PC");
        assert_eq!(rt.state.machine_tab, MachineTab::Local);
    }

    #[test]
    #[ignore]
    fn bench_compare() {
        use crate::backend::scanner;
        use crate::backend::search::{self, SearchKind, SearchSort};
        use crate::ui::treemap::render_treemap;
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::time::Instant;

        let target = PathBuf::from(
            std::env::var("BENCH_DIR").unwrap_or_else(|_| "/usr/share".to_string()),
        );
        // Warmup
        let _ = scanner::scan_local_paths(
            &[target.clone()],
            Arc::new(scanner::ScanProgress::default()),
        )
        .unwrap();

        // 1. Local parallel scan (5 runs)
        let scan_runs = 5usize;
        let mut scan_total = std::time::Duration::ZERO;
        let mut last_tree = None;
        for _ in 0..scan_runs {
            let t0 = Instant::now();
            let tr = scanner::scan_local_paths(
                &[target.clone()],
                Arc::new(scanner::ScanProgress::default()),
            )
            .unwrap();
            scan_total += t0.elapsed();
            last_tree = Some(tr);
        }
        let tree = last_tree.unwrap();

        // 2. DirView + MapNode build (20 runs)
        let view_runs = 20usize;
        let t0 = Instant::now();
        let mut last_view = None;
        for _ in 0..view_runs {
            last_view = Some(tree.build_view(0));
        }
        let view_avg = t0.elapsed() / view_runs as u32;
        let view = last_view.unwrap();

        // 3. Fuzzy search (20 runs x 4 queries)
        let queries = ["locale", "doc", "conf", ""];
        let search_runs = 20usize;
        let t0 = Instant::now();
        let mut total_hits = 0usize;
        for _ in 0..search_runs {
            for q in queries {
                let res =
                    search::search_tree(&tree, q, SearchKind::All, "", SearchSort::BestMatch, 250);
                total_hits += res.total_matched;
            }
        }
        let search_avg = t0.elapsed() / (search_runs * queries.len()) as u32;

        // 4. Cushion treemap render (20 runs, 900x340 with labels)
        let pal = crate::theme::resolve_palette(&crate::theme::built_in_themes()[0], true);
        let tm_runs = 20usize;
        let t0 = Instant::now();
        for _ in 0..tm_runs {
            let _ = render_treemap(&view, 900, 340, pal, true, '/');
        }
        let tm_avg = t0.elapsed() / tm_runs as u32;

        // 5. Full Rune UI frame layout on Storage view (20 runs)
        let mut state = AppState::default();
        state.local.set_tree(tree.clone(), pal, true);
        state.active_tab = ViewTab::Storage;
        let mut rt = Runtime::new(state, ui::view, (1320.0, 850.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let frame_runs = 20usize;
        let t0 = Instant::now();
        for _ in 0..frame_runs {
            rt.frame(1.0 / 60.0);
        }
        let frame_avg = t0.elapsed() / frame_runs as u32;

        let root = &tree.nodes[tree.root];
        println!(
            "RUST_BENCH files={} nodes={} bytes={} scan_avg_ms={:.2} view_avg_ms={:.3} search_avg_ms={:.3} treemap_avg_ms={:.3} ui_frame_ms={:.3} hits={}",
            root.files,
            tree.nodes.len(),
            root.size,
            scan_total.as_secs_f64() * 1000.0 / scan_runs as f64,
            view_avg.as_secs_f64() * 1000.0,
            search_avg.as_secs_f64() * 1000.0,
            tm_avg.as_secs_f64() * 1000.0,
            frame_avg.as_secs_f64() * 1000.0,
            total_hits / (search_runs * queries.len()),
        );
    }

    #[test]
    fn activity_layout_hides_moves_and_restores_sections() {
        use crate::ui::activity::visible_cards;
        let card_order = |s: &AppState| s.act.dash.order.clone();
        let mut state = AppState::default();
        state.settings.activity_layout = Default::default();
        state.load_demo_data(true);
        let mut rt = Runtime::new(state, ui::view, (1320.0, 850.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("card-tools-cpu").is_none() && rt.find("layout-bar").is_none());

        tap(&mut rt, "btn-layout");
        assert!(rt.state.layout_editing);
        assert!(rt.find("layout-bar").is_some());

        tap(&mut rt, "card-hide-tile-cpu");
        assert!(!visible_cards(&rt.state).contains(&"tile-cpu"));
        assert!(rt.find("card-tile-cpu").is_none());
        settle(&mut rt);
        tap(&mut rt, "reveal-tile-cpu");
        assert!(visible_cards(&rt.state).contains(&"tile-cpu"));

        // Dragging the CPU tile past the memory tile swaps them.
        settle(&mut rt);
        let (x0, y0) = rt.find("card-move-tile-cpu").unwrap();
        let (x1, y1) = rt.find("card-move-tile-mem").unwrap();
        rt.pointer_down(x0, y0);
        for i in 1..=12 {
            let f = i as f32 / 12.0;
            rt.pointer_move(x0 + (x1 + 60.0 - x0) * f, y0 + (y1 - y0) * f);
            rt.frame(1.0 / 60.0);
        }
        rt.pointer_up(x1 + 60.0, y1);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.act.drag.is_none());
        assert_eq!(&visible_cards(&rt.state)[..2], &["tile-mem", "tile-cpu"]);
        assert_eq!(rt.state.settings.activity_layout.order[..2], ["tile-mem".to_string(), "tile-cpu".to_string()]);

        // The move handle's arrow keys move it back.
        ui::activity::move_card(&mut rt.state, "tile-cpu", -1);
        assert_eq!(card_order(&rt.state)[0], "tile-cpu");
        ui::activity::move_card(&mut rt.state, "tile-cpu", 1);
        tap(&mut rt, "layout-reset");
        assert_eq!(card_order(&rt.state)[0], "tile-cpu");

        tap(&mut rt, "layout-done");
        assert!(!rt.state.layout_editing);
        assert!(rt.find("layout-bar").is_none());
    }

    #[test]
    fn history_clear_asks_first_and_picker_switches_machine() {
        use crate::ui::state::ConfirmAction;
        let mut state = AppState::default();
        state.load_demo_data(true);
        state.history.open_machine("root@buildbox").unwrap();
        let mut rt = Runtime::new(state, ui::view, (1320.0, 850.0), Env::new(true, 1.0));
        rt.frame(0.0);
        tap(&mut rt, "tab-History");
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.history.points_for("local", 3600).is_empty());
        assert!(rt.state.hist.data.as_ref().is_some_and(|d| !d.points.is_empty()), "opening the tab loads the chart");

        rt.state.history_refreshed_ms = 0;
        tap(&mut rt, "hist-refresh");
        assert!(rt.state.history_refreshed_ms > 0, "refresh reloads the history");

        tap(&mut rt, "hist-clear");
        assert!(matches!(&rt.state.confirm, Some(ConfirmAction::ClearHistory { machine, .. }) if machine == "local"));
        assert!(!rt.state.history.points_for("local", 3600).is_empty(), "nothing is cleared before confirming");
        tap(&mut rt, "confirm-ok");
        assert!(rt.state.confirm.is_none());
        assert!(rt.state.history.points_for("local", 3600).is_empty());
        assert!(rt.state.hist.toast.as_ref().is_some_and(|t| t.title == "Monitoring history of this computer cleared."));

        rt.state.load_machine_list();
        assert_eq!(rt.state.picker_machines(), vec!["local".to_string(), "root@buildbox".to_string()]);
        tap(&mut rt, "hist-machine");
        if rune::popup_menu_supported() {
            assert!(rt.popup_menu().is_some());
            rt.resolve_popup(Some("root@buildbox")).unwrap();
            rt.frame(1.0 / 60.0);
            assert_eq!(rt.state.history_machine.as_deref(), Some("root@buildbox"));
        }
    }
}
