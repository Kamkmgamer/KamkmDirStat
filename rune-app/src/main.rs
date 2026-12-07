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

fn demo_scene(s: &mut AppState, tab: ViewTab) {
    snap_overrides(s);
    let dark = s.settings.mode != AppearanceMode::Light;
    s.load_demo_data(dark);
    s.active_tab = tab;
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
            ("appearance", |s| {
                demo_scene(s, ViewTab::Storage);
                s.appearance_open = true;
            }),
        ],
        ..AppSpec::new("KamkmDirStat", (1320.0, 850.0), AppState::default, ui::view)
    };

    let app = App::new(spec)
        .color_scheme(ColorScheme::System)
        .titlebar(Titlebar::new(44.0));
    let handle = app.handle();
    let ready_handle = handle.clone();
    app.init(move || AppState::new(Some(handle)))
        .on_ready(move |_| {
            let h = ready_handle.clone();
            h.update(|s, _| s.start_local_monitor());
        })
        .run();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::state::{HistoryMetric, MachineTab};
    use rune::{Env, Runtime};

    fn tap(rt: &mut Runtime<AppState>, key: &str) {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("missing element key: {key}"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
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
}
