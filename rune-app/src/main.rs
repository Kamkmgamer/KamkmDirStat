// Release builds on Windows run without a console window.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod backend;
mod format;
mod settings;
mod shell;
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

/// Include both a long executable path and a command with embedded line breaks.
fn demo_processes(s: &mut AppState) {
    demo_scene(s, ViewTab::Activity);
    s.act.dash.order.retain(|id| *id != "procs");
    s.act.dash.order.insert(0, "procs");
    let Some(sample) = s.local.monitor_sample.as_mut() else { return };
    for process in &mut std::sync::Arc::make_mut(sample).processes {
        match process.name.as_str() {
            "rustc.exe" => {
                process.cmd = r"C:\Users\Developer\.rustup\toolchains\stable-x86_64-pc-windows-msvc\bin\rustc.exe".into();
            }
            "chrome.exe" => {
                process.name = "python3".into();
                process.cmd = "python3 -c \"import os\nimport time\nprint(os.getcwd())\ntime.sleep(1)\"".into();
            }
            _ => {}
        }
    }
}

/// A full minute at 10 Hz, with a burst of load and noisy per-core readings.
fn demo_fast_activity(s: &mut AppState) {
    demo_scene(s, ViewTab::Activity);
    let Some(sample) = s.local.monitor_sample.as_mut() else { return };
    let sample = std::sync::Arc::make_mut(sample);
    let end = sample.timestamp_ms;
    s.local.monitor_ring = Default::default();
    for tick in 0..=600 {
        sample.timestamp_ms = end - (600 - tick) * 100;
        for (core, value) in sample.per_core.iter_mut().enumerate() {
            let phase = tick as f32 * 0.04 + core as f32 * 0.5;
            let load = if (240..310).contains(&tick) { 65.0 } else { 20.0 };
            let noise = ((tick * 71 + core as i64 * 17) % 97) as f32 - 48.0;
            *value = (load + 15.0 * phase.sin() + noise).clamp(0.0, 100.0);
        }
        sample.cpu_pct = sample.per_core.iter().sum::<f32>() / sample.per_core.len() as f32;
        ui::activity_state::push_ring(&mut s.local.monitor_ring, sample);
    }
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

/// A Storage scene over the demo scan. Its work runs in place rather than on worker
/// threads, so the scene's setup sees each step's result before the snapshot is taken.
fn storage_scene(s: &mut AppState) {
    s.handle = None;
    demo_scene(s, ViewTab::Storage);
}

/// A scene of the SSH server tab, from demo state (nothing is connected).
fn server_scene(s: &mut AppState, tab: ViewTab, f: fn(&mut AppState)) {
    snap_overrides(s);
    s.handle = None;
    s.machine_tab = ui::state::MachineTab::Remote;
    s.active_tab = tab;
    f(s);
}

/// The server's Activity tab with a Linux sample where sudo needs a password.
fn demo_server_activity(s: &mut AppState) {
    let dark = s.settings.mode != AppearanceMode::Light;
    s.load_demo_data(dark);
    ui::server_state::demo_connected(s);
    let Some(mut sample) = s.local.monitor_sample.as_deref().cloned() else { return };
    sample.host_name = "buildbox".into();
    sample.os_name = "Ubuntu 24.04.1 LTS".into();
    sample.cpu_brand = "AMD EPYC 7B13".into();
    sample.load_avg = vec![1.42, 1.18, 0.97];
    let names = [("python3", "kamal", true), ("postgres", "postgres", false), ("nginx", "www-data", false), ("sshd", "root", false), ("systemd", "root", false)];
    for (p, (name, user, own)) in sample.processes.iter_mut().zip(names) {
        p.name = name.into();
        p.user = user.into();
        p.own = own;
        p.cmd = format!("/usr/bin/{name}");
        p.kernel = false;
        p.protected = name == "systemd";
    }
    let hello = backend::monitor::MonitorHello {
        platform: "linux".into(),
        privilege: "sudo-password".into(),
        user: "kamal".into(),
        host: "buildbox".into(),
        system: "Ubuntu 24.04.1 LTS".into(),
        machine: "x86_64".into(),
        cpu_model: "AMD EPYC 7B13".into(),
    };
    s.remote.mon.machine = "kamal@buildbox:2222".into();
    s.remote.mon.sub = String::new();
    for i in 0..40 {
        let mut x = sample.clone();
        x.cpu_pct = 18.0 + ((i as f32) * 0.4).sin() * 9.0;
        x.timestamp_ms = chrono::Utc::now().timestamp_millis() - (40 - i) * 1000;
        s.show_demo_sample(ui::state::MachineTab::Remote, x, hello.clone(), "kamal@buildbox:2222");
    }
}

/// Asks for the sudo password to end another account's process on the server.
fn demo_server_sudo(s: &mut AppState) {
    demo_server_activity(s);
    let p = s.remote.monitor_sample.as_ref().and_then(|m| m.processes.iter().find(|p| p.name == "postgres").cloned());
    if let Some(p) = p {
        s.ask_end_process(&p, false);
    }
}

/// Every-drive search over demo drives in state `kind` (see `drives_state::demo_status`),
/// before any scan, with `text` typed.
fn drives_scene(s: &mut AppState, kind: &str, text: &str) {
    snap_overrides(s);
    s.handle = None;
    s.active_tab = ViewTab::Storage;
    ui::drives_state::use_demo(s, kind);
    s.search_edit = rune::TextEdit::new(text);
    ui::storage_state::enter_files(s);
    ui::storage_state::poll(s);
}

/// The app with its scenes and hooks; `main` runs it and the tests drive it headless.
fn build_app() -> App<AppState> {
    let spec = AppSpec::<AppState> {
        scenes: &[
            ("default", |s| snap_overrides(s)),
            ("settings", |s| {
                demo_scene(s, ViewTab::Activity);
                ui::preferences::open(s);
            }),
            ("workflow", |state| {
                demo_scene(state, ViewTab::History);
                ui::workflow::demo(state);
            }),
            ("explorer", |state| {
                demo_scene(state, ViewTab::Explorer);
                ui::explorer::demo(state);
            }),
            ("terminal", |state| {
                demo_scene(state, ViewTab::Explorer);
                ui::explorer::demo(state);
                ui::terminal::demo(state);
            }),
            ("activity", |s| demo_scene(s, ViewTab::Activity)),
            ("activity-fast", demo_fast_activity),
            #[cfg(feature = "profile-instance")]
            ("player", |s| {
                snap_overrides(s);
                ui::explorer::player_fixture(s);
            }),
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
                read_now(s, |s| { s.inspect_history_time(t); });
                s.hist.hover = Some(t);
                s.hist.hover_x = 560.0;
            }),
            ("events", |s| {
                snap_overrides(s);
                ui::history_state::demo_store_events(&s.history, "local", chrono::Utc::now().timestamp_millis());
                demo_scene(s, ViewTab::Events);
            }),
            ("activity-processes", demo_processes),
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
            ("storage-search", |s| {
                storage_scene(s);
                ui::storage_state::enter_files(s);
                s.search_edit = rune::TextEdit::new("bundle");
                ui::storage_state::poll(s);
                ui::storage_state::start_search(s);
            }),
            ("storage-files", |s| {
                storage_scene(s);
                ui::storage_state::enter_files(s);
                ui::storage_state::set_kind(s, "videos");
                ui::storage_state::sw_mut(s).ext_open = true;
            }),
            ("storage-cleanup", |s| {
                storage_scene(s);
                ui::storage_state::clean_enter(s);
                ui::storage_state::clean_recommended(s);
            }),
            ("storage-folder", |s| {
                storage_scene(s);
                let id = ui::storage_state::sw(s).view.as_ref().and_then(|v| v.entries.iter().find(|e| e.name == "Users")).map(|e| e.id);
                if let Some(id) = id {
                    ui::storage_state::go(s, id);
                }
                ui::storage_state::sw_mut(s).selected = Some("Projects".into());
            }),
            ("storage-confirm", |s| {
                storage_scene(s);
                let item = ui::storage_state::sw(s).view.as_ref().and_then(|v| v.entries.iter().find(|e| e.name == "hiberfil.sys").cloned());
                if let Some(e) = item {
                    let t = ui::storage_state::sw(s).entry_ref(&e);
                    ui::storage_state::ask_delete(s, &t, true);
                }
            }),
            ("storage-clean-confirm", |s| {
                storage_scene(s);
                ui::storage_state::clean_enter(s);
                ui::storage_state::clean_recommended(s);
                ui::storage_state::clean_ask_clear(s);
            }),
            ("storage-admin", |s| {
                storage_scene(s);
                ui::storage_state::ask_restart_admin(s);
            }),
            ("storage-toast", |s| {
                storage_scene(s);
                ui::storage_state::toast(s, "Moved bundle.js to the Recycle Bin.");
            }),
            ("storage-scanning", |s| {
                snap_overrides(s);
                s.active_tab = ViewTab::Storage;
                s.demo_scanning();
            }),
            ("storage-empty", |s| {
                snap_overrides(s);
                s.active_tab = ViewTab::Storage;
            }),
            ("server-connect", |s| server_scene(s, ViewTab::Storage, ui::server_state::demo_form)),
            ("server-connect-key", |s| {
                server_scene(s, ViewTab::Storage, ui::server_state::demo_form);
                ui::server_state::set_method(s, ui::server_state::AuthMethod::Key);
                s.server.key_file_edit = rune::TextEdit::new("~/.ssh/id_ed25519");
            }),
            ("server-host-key-new", |s| server_scene(s, ViewTab::Storage, |s| ui::server_state::demo_trust(s, false))),
            ("server-host-key-changed", |s| server_scene(s, ViewTab::Storage, |s| ui::server_state::demo_trust(s, true))),
            ("server-connecting", |s| server_scene(s, ViewTab::Storage, ui::server_state::demo_connecting)),
            ("server-prompt", |s| server_scene(s, ViewTab::Storage, ui::server_state::demo_connected)),
            ("server-scanning", |s| server_scene(s, ViewTab::Storage, ui::server_state::demo_scanning)),
            ("server-results", |s| server_scene(s, ViewTab::Storage, ui::server_state::demo_results)),
            ("server-download", |s| server_scene(s, ViewTab::Storage, ui::server_state::demo_download)),
            ("server-activity", |s| server_scene(s, ViewTab::Activity, demo_server_activity)),
            ("server-sudo", |s| server_scene(s, ViewTab::Activity, demo_server_sudo)),
            ("drives-search", |s| drives_scene(s, "indexing", "report")),
            ("drives-largest", |s| drives_scene(s, "live", "")),
            ("drives-service", |s| drives_scene(s, "service", "report")),
            ("drives-outdated", |s| drives_scene(s, "outdated", "report")),
            ("drives-setup", |s| drives_scene(s, "setup", "report")),
            ("drives-unreachable", |s| drives_scene(s, "unreachable", "report")),
            ("drives-looking", |s| drives_scene(s, "empty", "report")),
            ("drives-setup-confirm", |s| {
                drives_scene(s, "indexing", "report");
                ui::drives_state::ask_service(s);
            }),
            ("drives-remove-confirm", |s| {
                drives_scene(s, "service", "report");
                ui::drives_state::ask_remove(s);
            }),
            ("drives-scope", |s| {
                storage_scene(s);
                ui::drives_state::use_demo(s, "live");
                s.search_edit = rune::TextEdit::new("report");
                ui::storage_state::enter_files(s);
                ui::storage_state::poll(s);
                ui::drives_state::set_scope(s, ui::storage_state::FindScope::Drives);
            }),
        ],
        setup: Some(ui::explorer::setup),
        poll: Some(ui::poll),
        ..AppSpec::new("KamkmDirStat", (1320.0, 850.0), AppState::default, ui::view)
    };

    App::new(spec)
        // Rune chooses its renderer before the window and AppState are created.
        .cpu_first(settings::load_settings().renderer.startup())
        .color_scheme(ColorScheme::System)
        .titlebar(Titlebar::new(44.0))
        // Platforms without native pop-up menus (Linux) draw them in the window.
        .on_popup_menu(|s: &mut AppState, req, _| s.popup_request = Some(req))
        // Windows: closing the window hides it in the notification area; Exit there quits.
        .on_close_request(shell::on_close_request)
        .on_focus(|s, focused, _| ui::terminal::on_main_focus(s, focused))
        .on_quit(|s, _| shell::shutdown(s))
        .on_ime(ui::terminal::on_ime)
        .on_key_capture(|s, ev, tx| {
            if let Some(used) = ui::commands::capture(s, ev, tx) {
                return used;
            }
            ui::server_view::on_key_capture(s, ev, tx) || ui::shortcuts::on_key_capture(s, ev, tx) || ui::shortcuts_storage::on_key_capture(s, ev, tx)
        })
}

fn main() {
    if backend::driveindex::handle_service_command(&std::env::args().skip(1).collect::<Vec<_>>()) {
        return;
    }
    // A window run (not a --snap or other headless run) is the app's only copy: a second
    // launch shows the first copy's window and ends here.
    let windowed = !rune::is_headless();
    let resume = if windowed { ui::reload::receive() } else { None };
    if windowed && !shell::claim_single_instance(resume.is_some() || backend::drives::was_restarted()) {
        return;
    }
    let app = build_app().on_frame_presented(|frame| ui::fps::record_presented(frame.presented_at()));
    // Opt-in timings for profiling a real desktop window. Presentation callbacks
    // are available only when the compositor can report actual scanout times.
    #[cfg(feature = "profile-instance")]
    let app = if windowed && std::env::var_os("KAMKM_FRAME_TIMINGS").is_some() {
        let mut previous = None;
        // Avoid blocking the render thread on a slow console or redirected pipe.
        let (frames, log) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            for line in log { eprintln!("{line}"); }
        });
        let encoded = frames.clone();
        app.on_frame_encoded(move |f| {
            if let (Some(update), Some(encode)) = (f.update_ms(), f.encode_ms()) {
                let present = f
                    .present_returned()
                    .map(|p| p.saturating_duration_since(f.at()).as_secs_f64() * 1000.0)
                    .unwrap_or(0.0);
                let cache = f.cache_counts().unwrap_or_default();
                let _ = encoded.send(format!(
                    "frame {} cpu_ms {:.3} update_ms {:.3} encode_ms {:.3} present_ms {:.3} memo {}/{} paint {}/{} refresh_hz {:?}",
                    f.seq(), update + encode, update, encode, present, cache.memo_hits,
                    cache.memo_misses, cache.paint_hits, cache.paint_misses, f.refresh_hz()
                ));
            }
        }).on_frame_presented(move |p| {
            ui::fps::record_presented(p.presented_at());
            if let Some(at) = p.presented_at() {
                if let Some(last) = previous.replace(at) {
                    let _ = frames.send(format!("frame {} present_gap_ms {:.3}", p.seq(), at.saturating_duration_since(last).as_secs_f64() * 1000.0));
                }
            } else {
                let _ = frames.send(format!("frame {} dropped", p.seq()));
            }
        })
    } else { app };
    let handle = app.handle();
    if windowed {
        shell::start(handle.clone());
        // Folders moved aside to be deleted before the app last closed.
        backend::detach::resume();
    }
    let ready_handle = handle.clone();
    app.init(move || {
        let mut s = AppState::new(Some(handle));
        s.preferences.running_renderer = s.settings.renderer;
        if windowed && s.machine_tab == ui::state::MachineTab::Local {
            s.active_tab = ViewTab::Explorer;
        }
        if let Some(session) = resume {
            session.restore(&mut s);
        } else if windowed && s.settings.restore_session && s.machine_tab == ui::state::MachineTab::Local {
            ui::reload::restore_on_start(&mut s);
        }
        // A look change opens as a circle where the window can picture its old look; headless
        // runs keep changes instant unless KAMKM_REVEAL=1 asks for it.
        s.reveal.enabled = windowed || std::env::var("KAMKM_REVEAL").is_ok_and(|v| v == "1");
        s
    })
        .on_ready(move |_| {
            let h = ready_handle.clone();
            h.update(move |s, _| {
                s.start_local_monitor();
                s.start_history_updates();
                ui::explorer::poll(s);
                if windowed {
                    s.start_drive_watch();
                    ui::preferences::start_updates(s);
                }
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
    fn performance_profiles_switch_live_and_restore_custom_rates() {
        use settings::PerformanceProfile::*;
        let mut rt = storage_runtime();
        tap(&mut rt, "btn-appearance");
        assert_eq!(rt.state.settings.performance_profile(), Some(Balanced));
        assert!(rt.find("profile-Custom").is_none());
        tap(&mut rt, "profile-Performance");
        assert_eq!(rt.state.settings.performance_profile(), Some(Performance));
        tap(&mut rt, "history-2 s");
        assert_eq!(rt.state.settings.performance_profile(), None);
        tap(&mut rt, "profile-Power saver");
        assert_eq!(rt.state.settings.performance_profile(), Some(PowerSaver));
        tap(&mut rt, "profile-Balanced");
        assert_eq!(rt.state.settings.performance_profile(), Some(Balanced));
        tap(&mut rt, "profile-Custom");
        let s = &rt.state.settings;
        assert_eq!((s.activity_refresh_ms, s.history_refresh_ms), (100, 2000));
        assert_eq!(s.renderer, settings::Renderer::Auto);
        assert!(rt.find("restart-now").is_none());
    }

    #[test]
    fn settings_controls_change_preferences_and_switch_pages() {
        let mut rt = storage_runtime();
        tap(&mut rt, "btn-appearance");
        tap(&mut rt, "settings-startup");
        assert_eq!(rt.state.preferences.login, Some(rune::LoginItemStatus::Enabled));
        tap(&mut rt, "settings-startup");
        assert_eq!(rt.state.preferences.login, Some(rune::LoginItemStatus::Disabled));
        tap(&mut rt, "renderer-GPU");
        assert_eq!(rt.state.settings.renderer.startup(), rune::CpuFirst::Off);
        tap(&mut rt, "renderer-CPU");
        assert_eq!(rt.state.settings.renderer.startup(), rune::CpuFirst::Only);
        tap(&mut rt, "activity-0.1 s");
        tap(&mut rt, "history-0.1 s");
        assert_eq!((rt.state.settings.activity_refresh_ms, rt.state.settings.history_refresh_ms), (100,100));
        tap(&mut rt, "activity-5 s");
        tap(&mut rt, "history-10 s");
        assert_eq!((rt.state.settings.activity_refresh_ms, rt.state.settings.history_refresh_ms), (5000, 10000));
        tap(&mut rt, "settings-Explorer");
        assert!(rt.find("view-Tiles").is_none());
        tap(&mut rt, "settings-thumbnails");
        tap(&mut rt, "settings-Updates");
        tap(&mut rt, "updates-Off");
        let bytes = serde_json::to_vec(&rt.state.settings).unwrap();
        let saved = settings::parse_settings(&bytes).unwrap();
        assert_eq!(saved.explorer_view, settings::ExplorerView::default());
        assert!(!saved.thumbnails);
        assert_eq!(saved.updates, settings::UpdatePolicy::Off);
        assert_eq!(saved.activity_refresh_ms, 5000);
        assert_eq!(saved.history_refresh_ms, 10000);
        assert_eq!(saved.renderer, settings::Renderer::Cpu);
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

        tap(&mut rt, "settings-Appearance");
        tap(&mut rt, "theme-ocean");
        assert_eq!(rt.state.settings.theme, "ocean");
        tap(&mut rt, "mode-Light");
        assert_eq!(rt.state.settings.mode, AppearanceMode::Light);
    }

    /// A runtime with the app's real hooks (key capture, poll) over the demo scan.
    fn storage_runtime() -> Runtime<AppState> {
        let mut rt = build_app()
            .init(|| {
                let mut s = AppState::default();
                s.load_demo_data(true);
                s
            })
            .headless_runtime((1320.0, 850.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt
    }

    fn key(rt: &mut Runtime<AppState>, key: rune::Key, mods: rune::Mods) {
        rt.key(rune::KeyEvent { key, mods });
        rt.frame(1.0 / 60.0);
    }

    fn alt() -> rune::Mods {
        rune::Mods { alt: true, ..Default::default() }
    }

    fn entry_id(rt: &Runtime<AppState>, name: &str) -> usize {
        let v = rt.state.local.storage.view.as_ref().expect("a folder is shown");
        v.entries.iter().find(|e| e.name == name).unwrap_or_else(|| panic!("no entry {name}")).id
    }

    #[test]
    fn storage_tools_can_be_opened_and_closed_in_the_native_view() {
        let mut rt = storage_runtime();
        tap(&mut rt, "tab-Storage");
        tap(&mut rt, "storage-tools");
        assert!(rt.state.tools.open);
        for page in ["tools-Search", "tools-Analyze", "tools-Hardware", "tools-Automation"] {
            tap(&mut rt, page);
            let scroll = page.replace("tools-", "tools-scroll-");
            assert!(rt.find(&scroll).is_some(), "could not switch to {page}");
        }
        tap(&mut rt, "tools-close");
        assert!(!rt.state.tools.open);
    }

    #[test]
    fn storage_navigation_search_and_cleanup_work() {
        use crate::ui::storage_state::{self as st, SortKey};
        let mut rt = storage_runtime();
        tap(&mut rt, "tab-Storage");
        assert_eq!(rt.state.local.storage.view_id, 0);
        assert!(rt.find("treemap-canvas").is_some());

        // Open a folder from the list, then back, forward and up with the map's buttons.
        let users = entry_id(&rt, "Users");
        tap_settled(&mut rt, "row:Users");
        assert_eq!(rt.state.local.storage.view_id, users);
        tap(&mut rt, "map-back");
        assert_eq!(rt.state.local.storage.view_id, 0);
        tap(&mut rt, "map-fwd");
        assert_eq!(rt.state.local.storage.view_id, users);
        tap(&mut rt, "btn-up");
        assert_eq!(rt.state.local.storage.view_id, 0);

        // The same with the keys. Up is a navigation of its own, so Forward is empty now and
        // Back returns to Users.
        key(&mut rt, rune::Key::Right, alt());
        assert_eq!(rt.state.local.storage.view_id, 0);
        key(&mut rt, rune::Key::Left, alt());
        assert_eq!(rt.state.local.storage.view_id, users);
        key(&mut rt, rune::Key::Backspace, Default::default());
        assert_eq!(rt.state.local.storage.view_id, 0);
        key(&mut rt, rune::Key::Left, alt());
        assert_eq!(rt.state.local.storage.view_id, users);
        key(&mut rt, rune::Key::Up, alt());
        assert_eq!(rt.state.local.storage.view_id, 0);

        // Arrow keys select rows and Enter opens the selected folder.
        key(&mut rt, rune::Key::Down, Default::default());
        let first = rt.state.local.storage.sorted_entries()[0].clone();
        assert_eq!(rt.state.local.storage.selected.as_deref(), Some(first.name.as_str()));
        key(&mut rt, rune::Key::Enter, Default::default());
        assert_eq!(rt.state.local.storage.view_id, first.id, "Enter opens the largest folder");
        key(&mut rt, rune::Key::Backspace, Default::default());

        // Column headers sort the list; Name sorts A to Z, Size again largest first.
        tap_settled(&mut rt, "th-name");
        assert_eq!(rt.state.local.storage.sort_key, SortKey::Name);
        let names: Vec<String> = rt.state.local.storage.sorted_entries().iter().map(|e| e.name.clone()).collect();
        let mut sorted = names.clone();
        sorted.sort_by(|a, b| st::natural_cmp(a, b));
        assert_eq!(names, sorted);
        tap(&mut rt, "th-size");
        assert_eq!(rt.state.local.storage.sort_key, SortKey::Size);
        assert!(rt.state.local.storage.sort_desc);

        // Ctrl+F opens the Files view; a kind chip and typed text search the scan.
        rt.key(rune::KeyEvent { key: rune::Key::Command('f'), mods: rune::Mods { cmd: true, ctrl: !cfg!(target_os = "macos"), ..Default::default() } });
        rt.frame(1.0 / 60.0);
        assert!(rt.state.local.storage.files_mode);
        tap_settled(&mut rt, "kind-Videos");
        let hits = &rt.state.local.storage.search.as_ref().expect("searched").result.hits;
        assert_eq!(hits.len(), 2);
        tap_settled(&mut rt, "kind-All");
        rt.state.search_edit = rune::TextEdit::new("bndl");
        settle(&mut rt);
        let shown = rt.state.local.storage.search.as_ref().expect("searched");
        assert_eq!(shown.result.hits.first().map(|h| h.name.as_str()), Some("bundle.js"));
        assert!(!shown.result.hits[0].matched.is_empty(), "matched characters are marked");
        assert!(rt.find("hit:0").is_some());

        // Show in its folder opens node_modules and selects the file there.
        tap_settled(&mut rt, "hit-show-0");
        assert!(!rt.state.local.storage.files_mode);
        let v = rt.state.local.storage.view.as_ref().unwrap();
        assert_eq!(v.trail.last().map(|c| c.name.as_str()), Some("node_modules"));
        assert_eq!(rt.state.local.storage.selected.as_deref(), Some("bundle.js"));
        key(&mut rt, rune::Key::Left, alt());
        assert_eq!(rt.state.local.storage.view_id, 0);

        // Esc clears the text first, then closes the Files view.
        st::enter_files(&mut rt.state);
        rt.state.search_edit = rune::TextEdit::new("mp4");
        settle(&mut rt);
        key(&mut rt, rune::Key::Escape, Default::default());
        assert!(rt.state.search_edit.text.is_empty());
        assert!(rt.state.local.storage.files_mode);
        key(&mut rt, rune::Key::Escape, Default::default());
        assert!(!rt.state.local.storage.files_mode);

        // Clean up finds the node_modules and Cargo target folders on every platform.
        tap_settled(&mut rt, "btn-cleanup");
        let clean = rt.state.local.storage.clean.as_ref().expect("Clean up is open");
        assert!(!clean.finding);
        let items = &clean.report.as_ref().expect("a report").items;
        assert!(items.len() >= 2, "found {:?}", items.iter().map(|i| &i.title).collect::<Vec<_>>());
        // One path of an item can be chosen on its own; the item's box then shows it is partly
        // chosen, and the dialog names how many of its paths go.
        // The demo scan has one folder per item, so give the first item a second one.
        let multi = items[0].id.clone();
        {
            let r = rt.state.local.storage.clean.as_mut().unwrap().report.as_mut().unwrap();
            let i = &mut r.items[0];
            let mut t = i.targets[0].clone();
            t.path.push_str("-copy");
            t.size /= 2;
            i.targets.push(t);
            i.finish();
        }
        let item = |rt: &Runtime<AppState>| {
            rt.state.local.storage.clean.as_ref().unwrap().report.as_ref().unwrap().items.iter().find(|i| i.id == multi).unwrap().clone()
        };
        tap_settled(&mut rt, &format!("clean-more-{multi}"));
        tap_settled(&mut rt, &format!("clean-path-{multi}-0"));
        let it = item(&rt);
        assert!(it.selected && it.partly_chosen(), "ticking a path chooses it alone");
        assert_eq!(it.chosen().0, 1);
        tap_settled(&mut rt, "btn-clean-go");
        let confirm = rt.state.storage_ui.confirm.as_ref().expect("Clear asks first");
        assert!(confirm.detail.contains(&format!("(1 of {})", it.count)), "{}", confirm.detail);
        assert_eq!(confirm.title, format!("Clear {}?", crate::format::format_bytes(it.chosen().1)));
        tap_settled(&mut rt, "storage-confirm-cancel");
        tap_settled(&mut rt, &format!("clean-item-{multi}"));
        let it = item(&rt);
        assert!(it.selected && !it.partly_chosen(), "the item's box chooses every path");
        tap_settled(&mut rt, "clean-all");
        tap_settled(&mut rt, "btn-clean-go");
        let confirm = rt.state.storage_ui.confirm.as_ref().expect("Clear asks first");
        assert!(confirm.ok.starts_with("Clear"));
        // Demo data is never cleared on disk, even when confirmed.
        tap_settled(&mut rt, "storage-confirm-ok");
        assert!(rt.state.storage_ui.confirm.is_none());
        assert!(rt.state.storage_ui.toast.as_ref().is_some_and(|t| t.text.contains("demo data")));
        key(&mut rt, rune::Key::Escape, Default::default());
        assert!(rt.state.local.storage.clean.is_none());
    }

    #[test]
    fn storage_delete_asks_and_demo_data_is_never_deleted() {
        use crate::ui::storage_state as st;
        let mut rt = storage_runtime();
        tap(&mut rt, "tab-Storage");
        let entries = rt.state.local.storage.sorted_entries();
        let row = entries.iter().position(|e| e.name == "pagefile.sys").expect("pagefile.sys is listed");
        // Select the row with the keys, then Shift+Delete asks to delete it for good.
        for _ in 0..=row {
            key(&mut rt, rune::Key::Down, Default::default());
        }
        assert_eq!(rt.state.local.storage.selected.as_deref(), Some("pagefile.sys"));
        key(&mut rt, rune::Key::Delete, rune::Mods { shift: true, ..Default::default() });
        let c = rt.state.storage_ui.confirm.as_ref().expect("Delete asks first");
        assert_eq!(c.title, "Delete pagefile.sys for good?");
        assert!(rt.find("storage-confirm").is_some());
        tap_settled(&mut rt, "storage-confirm-cancel");
        assert!(rt.state.storage_ui.confirm.is_none());

        // Delete (to the bin) asks too; confirming on demo data changes nothing.
        key(&mut rt, rune::Key::Delete, Default::default());
        assert!(rt.state.storage_ui.confirm.as_ref().is_some_and(|c| c.title.starts_with("Move pagefile.sys")));
        tap_settled(&mut rt, "storage-confirm-ok");
        assert!(rt.state.storage_ui.toast.as_ref().is_some_and(|t| t.text.contains("demo data")));
        assert!(rt.state.local.storage.sorted_entries().iter().any(|e| e.name == "pagefile.sys"));

        // The menu offers Go's entries for a file.
        let t = rt.state.local.storage.selected_ref().unwrap();
        let ids: Vec<&str> = ui::menus::item_entries(&rt.state, &t).iter().map(|(id, _)| *id).collect();
        assert!(ids.contains(&"open") && ids.contains(&"reveal") && ids.contains(&"copy-path"));
        assert!(ids.contains(&"trash") && ids.contains(&"delete"));
        assert!(!ids.contains(&"show-folder"), "already in its folder");

        // Clear results closes the scan.
        tap_settled(&mut rt, "btn-clear-scan");
        assert!(rt.state.local.storage.results.is_none());
        assert!(rt.state.local.storage.view.is_none());
        // Without a scan the search box stays only where every drive can be searched.
        assert_eq!(st::find_available(&rt.state), st::drives_search_available());
    }

    #[test]
    fn storage_treemap_hover_shows_a_tooltip_and_click_opens_folders() {
        let mut rt = storage_runtime();
        tap(&mut rt, "tab-Storage");
        settle(&mut rt);
        let tm = rt.state.local.storage.treemap.as_ref().expect("the map is drawn");
        // The largest folder's first block, in window coordinates.
        let (cx, cy) = rt.find("treemap-canvas").unwrap();
        let (w, h) = (tm.width as f32, tm.height as f32);
        let (x0, y0) = (cx - w / 2.0, cy - h / 2.0);
        let (i, leaf) = tm.leaves.iter().enumerate().find(|(_, l)| l.parent != 0 || l.kind == ui::treemap::LeafKind::Dir).expect("a block in a folder");
        let (lx, ly) = ((leaf.x0 + leaf.x1) / 2.0, (leaf.y0 + leaf.y1) / 2.0);
        let dir = leaf.dir_id;
        rt.pointer_move(x0 + lx, y0 + ly);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.local.storage.map_hover, Some(i));
        assert!(rt.find("map-tip").is_some(), "hovering a block shows its tooltip");
        rt.pointer_down(x0 + lx, y0 + ly);
        rt.pointer_up(x0 + lx, y0 + ly);
        settle(&mut rt);
        assert_eq!(rt.state.local.storage.view_id, dir, "a click opens the block's folder");
        // The mouse's back button goes back.
        rt.button_down(x0 + 4.0, y0 + 4.0, rune::PointerButton::Back);
        rt.button_up(x0 + 4.0, y0 + 4.0, rune::PointerButton::Back);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.local.storage.view_id, 0);
    }

    #[test]
    fn palette_follows_the_light_theme_after_a_scan() {
        let mut state = AppState::default();
        state.settings.mode = AppearanceMode::Light;
        state.load_demo_data(false);
        // The system is dark, but the app is set to Light.
        let mut rt = Runtime::new(state, ui::view, (1320.0, 850.0), Env::new(true, 1.0));
        rt.frame(0.0);
        tap(&mut rt, "tab-Storage");
        settle(&mut rt);
        let tm = rt.state.local.storage.treemap.as_ref().expect("the map is drawn");
        assert!(!tm.dark, "the map follows the Light setting");
        // A scan started from the sidebar no longer forces the dark palette.
        rt.state.settings.mode = AppearanceMode::Dark;
        rt.frame(1.0 / 60.0);
        rt.state.rerender_treemaps(true);
        assert!(rt.state.local.storage.treemap.as_ref().unwrap().dark);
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
        assert!(rt.state.local.storage.results.is_some());
        assert!(rt.state.local.monitor_running);
        tap(&mut rt, &format!("machine-{}", backend::scanner::local_root_name()));
        assert_eq!(rt.state.machine_tab, MachineTab::Local);
    }

    /// A runtime with the app's real hooks before any scan.
    fn bare_runtime() -> Runtime<AppState> {
        let mut rt = build_app().init(AppState::default).headless_runtime((1320.0, 850.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt
    }

    #[test]
    fn closing_hides_to_the_tray_and_exit_stops_everything() {
        use rune::{CloseResponse, QuitReason};
        // Without a tray icon (Linux, macOS, Explorer not running) closing quits, as in Go.
        let mut rt = bare_runtime();
        assert_eq!(rt.request_close(), CloseResponse::Close);

        shell::TEST_TRAY.with(|t| t.set(true));
        let mut rt = bare_runtime();
        assert_eq!(rt.request_close(), CloseResponse::Defer, "the window hides instead");
        assert!(rt.state.shell.hidden && rt.state.shell.notified, "the notice is shown the first time");
        assert!(!rt.window_closed());
        shell::show_window(&mut rt.state);
        assert!(!rt.state.shell.hidden);
        assert_eq!(rt.request_close(), CloseResponse::Defer);

        // The tray's Exit quits, which stops the monitors and drive search.
        rt.update(|s, _| s.start_local_monitor());
        rt.request_quit(QuitReason::User);
        assert!(rt.quitted());
        assert!(rt.state.shell.exiting);
        assert!(!rt.state.local.monitor_running && rt.state.local.mon.session.is_none());
        shell::TEST_TRAY.with(|t| t.set(false));
    }

    #[cfg(windows)]
    #[test]
    fn every_drive_search_lists_drives_and_runs_the_indexer_buttons() {
        use crate::ui::drives_state as ds;
        use crate::ui::storage_state::{self as st, FindScope, PendingAction};
        let mut rt = bare_runtime();
        ds::use_demo(&mut rt.state, "indexing");
        tap(&mut rt, "tab-Storage");
        assert!(st::find_available(&rt.state), "every drive can be searched before a scan");

        // Ctrl+F searches every drive, since there is no scan.
        rt.key(rune::KeyEvent { key: rune::Key::Command('f'), mods: rune::Mods { cmd: true, ctrl: true, ..Default::default() } });
        rt.frame(1.0 / 60.0);
        assert!(rt.state.local.storage.files_mode);
        assert_eq!(rt.state.local.storage.scope, FindScope::Drives);
        assert!(rt.find("drive-bar").is_some());
        assert!(rt.find("drive:C:").is_some() && rt.find("drive:F:").is_some());
        assert!(rt.state.drives_ui.busy, "C: and D: are still being read");

        // With nothing typed, the largest files of every drive; then typed text matches names.
        let shown = rt.state.local.storage.search.as_ref().expect("searched");
        assert_eq!(shown.scope, FindScope::Drives);
        assert_eq!(shown.result.hits[0].name, "holiday.mp4");
        rt.state.search_edit = rune::TextEdit::new("report");
        settle(&mut rt);
        let shown = rt.state.local.storage.search.as_ref().unwrap();
        assert_eq!(shown.result.total, 5);
        assert!(rt.find("hit:0").is_some());

        // Delete never deletes a drive result; opening demo results changes nothing.
        tap_settled(&mut rt, "hit:0");
        key(&mut rt, rune::Key::Delete, Default::default());
        assert!(rt.state.storage_ui.confirm.is_none());
        key(&mut rt, rune::Key::Enter, Default::default());
        assert!(rt.state.storage_ui.toast.as_ref().is_some_and(|t| t.text.contains("demo data")));

        // Refresh reads the snapshot drives again; a ready snapshot drive refreshes alone.
        tap_settled(&mut rt, "drive-refresh");
        tap_settled(&mut rt, "drive:E:");
        assert_eq!(rt.state.drives_ui.demo.as_ref().unwrap().calls, vec!["refresh ".to_string(), "refresh E:\\".to_string()]);

        // Set up asks first, with Go's wording, then the bar shows the setup.
        tap_settled(&mut rt, "drive-service");
        let c = rt.state.storage_ui.confirm.as_ref().expect("Set up asks first");
        assert_eq!(c.title, "Set up the background indexer?");
        assert!(matches!(c.action, PendingAction::SetupIndexer { install: true }));
        tap_settled(&mut rt, "storage-confirm-ok");
        assert_eq!(rt.state.drives_ui.demo.as_ref().unwrap().calls.last().map(String::as_str), Some("install"));
        let status = rt.state.drives_ui.status.as_ref().unwrap();
        assert_eq!(ds::hint(status), "Setting up the background indexer. Approve the Windows prompt to continue.");
        assert!(rt.find("drive-service").is_none(), "no second setup while one runs");

        // Restart as administrator from the bar asks with the drive wording.
        rt.update(|s, _| {
            ds::use_demo(s, "indexing");
            s.drives_ui.status = Some(ds::demo_status("indexing"));
        });
        rt.frame(1.0 / 60.0);
        tap_settled(&mut rt, "drive-admin");
        let c = rt.state.storage_ui.confirm.as_ref().expect("asks first");
        assert!(c.text.contains("change journal"));
        tap_settled(&mut rt, "storage-confirm-cancel");

        // Esc closes the Files view.
        rt.state.search_edit = rune::TextEdit::default();
        settle(&mut rt);
        key(&mut rt, rune::Key::Escape, Default::default());
        assert!(!rt.state.local.storage.files_mode);
    }

    #[cfg(windows)]
    #[test]
    fn a_scan_offers_this_scan_and_all_drives() {
        use crate::ui::drives_state as ds;
        use crate::ui::storage_state::{self as st, FindScope};
        let mut rt = storage_runtime();
        ds::use_demo(&mut rt.state, "service");
        tap(&mut rt, "tab-Storage");
        st::enter_files(&mut rt.state);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.local.storage.scope, FindScope::Scan);
        assert!(rt.find("drive-bar").is_none());
        tap_settled(&mut rt, "scope-drives");
        assert_eq!(rt.state.local.storage.scope, FindScope::Drives);
        assert!(rt.find("drive-bar").is_some());
        assert!(rt.find("drive-remove").is_some() && rt.find("drive-service").is_none());
        tap_settled(&mut rt, "drive-remove");
        assert_eq!(rt.state.storage_ui.confirm.as_ref().unwrap().title, "Remove the background indexer?");
        tap_settled(&mut rt, "storage-confirm-cancel");
        tap_settled(&mut rt, "scope-scan");
        assert_eq!(rt.state.local.storage.search.as_ref().unwrap().scope, FindScope::Scan);
        assert!(rt.find("drive-bar").is_none());
    }

    #[test]
    #[ignore]
    fn bench_compare() {
        use crate::backend::scanner;
        use crate::backend::search;
        use crate::ui::treemap::render_treemap;
        use std::path::PathBuf;
        use std::time::Instant;

        let target = PathBuf::from(
            std::env::var("BENCH_DIR").unwrap_or_else(|_| "/usr/share".to_string()),
        );
        // Warmup
        let _ = scanner::scan_local(&[target.clone()], &scanner::ScanProgress::default()).unwrap();

        // 1. Local parallel scan (5 runs)
        let scan_runs = 5usize;
        let mut scan_total = std::time::Duration::ZERO;
        let mut last_tree = None;
        for _ in 0..scan_runs {
            let t0 = Instant::now();
            let tr = scanner::scan_local(&[target.clone()], &scanner::ScanProgress::default()).unwrap().tree;
            scan_total += t0.elapsed();
            last_tree = Some(tr);
        }
        let tree = last_tree.unwrap();

        // 2. Folder view + map build from the store (20 runs)
        let store = crate::ui::results::ScanResults::store(&tree).unwrap();
        let view_runs = 20usize;
        let t0 = Instant::now();
        let mut last_view = None;
        for _ in 0..view_runs {
            last_view = Some(store.view(0).unwrap());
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
                let query = search::Query { text: q.into(), limit: 250, ..Default::default() };
                let res = store.search(&query, None).unwrap();
                total_hits += res.total;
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
        let (files, nodes, bytes) = (tree.files(tree.root), tree.len(), tree.size(tree.root));
        ui::storage_state::set_tree(&mut state, MachineTab::Local, tree, None);
        state.active_tab = ViewTab::Storage;
        let mut rt = Runtime::new(state, ui::view, (1320.0, 850.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let frame_runs = 20usize;
        let t0 = Instant::now();
        for _ in 0..frame_runs {
            rt.frame(1.0 / 60.0);
        }
        let frame_avg = t0.elapsed() / frame_runs as u32;

        println!(
            "RUST_BENCH files={} nodes={} bytes={} scan_avg_ms={:.2} view_avg_ms={:.3} search_avg_ms={:.3} treemap_avg_ms={:.3} ui_frame_ms={:.3} hits={}",
            files,
            nodes,
            bytes,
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

        tap(&mut rt, "btn-appearance");
        tap(&mut rt, "settings-Appearance");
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
    fn compact_views_keep_navigation_and_contextual_controls() {
        let mut state = AppState::default();
        state.load_demo_data(true);
        state.settings.sidebar_open = true;
        state.active_tab = ViewTab::Explorer;
        ui::explorer::demo(&mut state);
        ui::workflow::demo(&mut state);
        let mut runtime = Runtime::new(state, ui::view, (800.0, 580.0), Env::new(true, 1.0));
        runtime.frame(0.0);
        assert!(runtime.find("browse-item-0").is_some());
        assert!(runtime.find("statusbar").is_some());
        assert!(runtime.find("drives-all").is_none());
        tap(&mut runtime, "tab-History");
        assert!(runtime.find("statusbar").is_none());
        assert!(runtime.find("machine-SSH server").is_some());
        tap(&mut runtime, "hour-2026-12-13 12:00 +02:00");
        assert!(runtime.find("workflow-list-2026-12-13 12:00 +02:00").is_some());
        tap(&mut runtime, "workflow-Follow latest");
        assert!(runtime.find("workflow-list-2026-12-13 16:00 +02:00").is_some());
        tap(&mut runtime, "workflow-Back to history");
        assert!(runtime.find("history-metrics").is_some());
    }

    #[test]
    fn workflow_is_opt_in_and_can_pause_from_any_tab() {
        let mut state = AppState::default();
        state.load_demo_data(true);
        let mut rt = Runtime::new(state, ui::view, (1320.0, 850.0), Env::new(true, 1.0));
        rt.frame(0.0);
        tap(&mut rt, "tab-History");
        tap(&mut rt, "workflow-Workflow");
        assert!(rt.state.workflow.visible && !rt.state.workflow.running);
        rt.update(|state, _| state.workflow.running = true);
        rt.frame(1.0 / 60.0);
        tap(&mut rt, "tab-Activity");
        tap(&mut rt, "workflow-pause");
        assert!(!rt.state.workflow.running);
        tap(&mut rt, "tab-History");
        tap(&mut rt, "workflow-Back to history");
        assert!(!rt.state.workflow.visible);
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

    #[test]
    fn process_previews_stay_in_their_rows_and_preserve_the_original_command() {
        let mut state = AppState::default();
        demo_processes(&mut state);
        state.machine_tab = MachineTab::Local;
        let mut rt = Runtime::new(state, ui::view, (1320.0, 850.0), Env::new(false, 1.0));
        rt.frame(0.0);
        rt.frame(0.016);
        let [x, y, w, h] = rt.presented("proc-8824").unwrap().0;
        let elements = rt.elements();
        let cmd = elements.iter().find(|e| e.text.as_deref().is_some_and(|s| s.starts_with("python3 -c"))).unwrap();
        assert!(!cmd.text.as_ref().unwrap().contains(['\r', '\n']));
        let [left, top, width, height] = cmd.rect;
        assert!(left >= x && left + width <= x + w && top >= y && top + height <= y + h);
        tap(&mut rt, "kill-8824");
        let detail = rt.state.act.confirm.as_ref().unwrap().detail.as_deref().unwrap();
        assert!(detail.contains("import os\nimport time"));
        tap(&mut rt, "monitor-confirm-cancel");
        assert!(rt.state.act.confirm.is_none());
    }

    #[test]
    fn monitor_dialog_wraps_paths_and_scrolls_long_scripts_above_its_buttons() {
        for (size, long) in [((628.0, 336.0), false), ((390.0, 320.0), true)] {
            let mut state = AppState::default();
            demo_processes(&mut state);
            state.machine_tab = MachineTab::Local;
            let mut process = state.local.monitor_sample.as_ref().unwrap().processes[0].clone();
            if long {
                process.cmd = "python3 -c \"\nimport time\n".to_owned() + &"time.sleep(1)\n".repeat(80) + "\"";
            }
            state.ask_end_process(&process, true);
            let mut rt = Runtime::new(state, ui::view, size, Env::new(false, 1.0));
            rt.frame(0.0);
            rt.frame(0.016);
            let rect = |key| rt.presented(key).unwrap().0;
            let [x, y, w, h] = rect("monitor-confirm");
            assert!(x >= 0.0 && y >= 0.0 && x + w <= size.0 && y + h <= size.1);
            let [left, top, width, height] = rect("monitor-detail-scroll");
            let [tx, ty, tw, th] = rect("monitor-detail-text");
            assert!(tx >= left && tx + tw <= left + width + 1.0);
            assert!(th >= 40.0, "the long path wraps below the PID line");
            for button in ["monitor-confirm-cancel", "monitor-confirm-ok"] {
                let [bx, by, bw, bh] = rect(button);
                assert!(bx >= x && bx + bw <= x + w && by + bh <= y + h);
            }
            if long {
                assert!(th > height);
                rt.wheel(left + 8.0, top + 10.0, -120.0);
                for _ in 0..10 { rt.frame(0.016); }
                assert!(rt.presented("monitor-detail-text").unwrap().0[1] < ty);
            } else {
                assert!(th <= height + 1.0);
            }
        }
    }

    /// A new sort shows the top of its order (the busiest processes), not the middle of the
    /// list where the last order was scrolled to.
    #[test]
    fn sorting_processes_starts_at_the_top() {
        let mut state = AppState::default();
        state.load_demo_data(true);
        state.active_tab = ViewTab::Activity;
        // 80 processes: CPU falls and memory rises with the PID, so CPU puts PID 1 first and
        // memory PID 80.
        let mut sample = (**state.local.monitor_sample.as_ref().unwrap()).clone();
        sample.processes = (1..=80u32)
            .map(|pid| backend::monitor::ProcessSample {
                pid,
                name: format!("app{pid:02}.exe"),
                user: "you".into(),
                cpu_pct: (81 - pid) as f32 * 0.5,
                mem_bytes: pid as u64 * 10_000_000,
                start_time: 100,
                own: true,
                ..Default::default()
            })
            .collect();
        state.local.monitor_sample = Some(std::sync::Arc::new(sample));
        let mut rt = Runtime::new(state, ui::view, (1320.0, 2400.0), Env::new(true, 1.0));
        rt.frame(0.0);
        settle(&mut rt);

        let (_, top) = rt.find("proc-1").expect("the busiest process is shown");
        let (x, y) = rt.find("proc-scroll").expect("the process list");
        for _ in 0..20 {
            rt.wheel(x, y, -400.0); // down
            rt.frame(1.0 / 60.0);
        }
        settle(&mut rt);
        assert!(rt.find("proc-1").is_none_or(|(_, y)| y < top - 1.0), "the list scrolled down");

        let at_top = |rt: &Runtime<AppState>, key: &str| rt.find(key).is_some_and(|(_, y)| (y - top).abs() < 1.0);
        tap_settled(&mut rt, "sort-Memory");
        settle(&mut rt);
        assert!(at_top(&rt, "proc-80"), "sorting by memory shows the largest process first: {:?}", rt.find("proc-80"));
        tap_settled(&mut rt, "sort-CPU");
        settle(&mut rt);
        assert!(at_top(&rt, "proc-1"), "sorting by CPU shows the busiest process first: {:?}", rt.find("proc-1"));
    }

    /// Even when Activity refreshes at 0.1 s, the Processes section stays steady between its
    /// slower updates so rows do not jump while reading or clicking.
    #[test]
    fn processes_section_stays_steady_during_fast_activity_updates() {
        use backend::monitor::{MonitorSample, MonitorStatus, ProcessSample};

        let mut state = AppState::default();
        state.active_tab = ViewTab::Activity;
        state.machine_tab = MachineTab::Local;
        state.settings.activity_refresh_ms = 100;
        state.local.monitor_running = true;

        let make = |t: i64, cpu: f32, p1: f32, p2: f32| std::sync::Arc::new(MonitorSample {
            timestamp_ms: t,
            cpu_pct: cpu,
            per_core: vec![cpu; 4],
            mem_total: 16 << 30,
            mem_used: 8 << 30,
            processes_complete: true,
            total_process_count: 2,
            processes: vec![
                ProcessSample { pid: 1, name: "alpha.exe".into(), user: "you".into(), cpu_pct: p1, mem_bytes: 100, start_time: 10, own: true, ..Default::default() },
                ProcessSample { pid: 2, name: "beta.exe".into(), user: "you".into(), cpu_pct: p2, mem_bytes: 100, start_time: 10, own: true, ..Default::default() },
            ],
            ..Default::default()
        });

        state.apply_monitor_status(MachineTab::Local, MonitorStatus {
            running: true, seq: 1, sample: Some(make(1_000, 20.0, 80.0, 10.0)), ..Default::default()
        });
        let mut rt = Runtime::new(state, ui::view, (1320.0, 2400.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);

        let (_, y1_before) = rt.find("proc-1").expect("alpha is rendered");
        let (_, y2_before) = rt.find("proc-2").expect("beta is rendered");
        assert!(y1_before < y2_before, "alpha starts above beta");

        // A fast 0.1 s sample swaps CPU leaders: live monitor_sample updates immediately,
        // while the rendered Processes list keeps its order until the slower cadence elapses.
        rt.update(|state, _| {
            // Anchor the timer right before the 0.1 s tick so slow debug builds never expire 2 s mid-test.
            state.local.mon.reset_process_timer_for_test(std::time::Duration::from_millis(100));
            state.apply_monitor_status(MachineTab::Local, MonitorStatus {
                running: true, seq: 2, sample: Some(make(1_100, 90.0, 5.0, 95.0)), ..Default::default()
            });
        });
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        assert_eq!(rt.state.local.monitor_sample.as_ref().unwrap().cpu_pct, 90.0);
        let (_, y1_mid) = rt.find("proc-1").expect("alpha stays rendered");
        let (_, y2_mid) = rt.find("proc-2").expect("beta stays rendered");
        assert!(y1_mid < y2_mid, "rows must not jump during fast 0.1 s ticks: y1={y1_mid}, y2={y2_mid}");

        // Once 2 seconds elapse, Processes refreshes and beta moves above alpha.
        rt.update(|state, _| {
            state.local.mon.reset_process_timer_for_test(std::time::Duration::from_secs(2));
            state.apply_monitor_status(MachineTab::Local, MonitorStatus {
                running: true, seq: 3, sample: Some(make(1_200, 90.0, 5.0, 95.0)), ..Default::default()
            });
        });
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        let (_, y1_after) = rt.find("proc-1").expect("alpha after refresh");
        let (_, y2_after) = rt.find("proc-2").expect("beta after refresh");
        assert!(y2_after < y1_after, "beta should move above alpha once Processes refreshes: y1={y1_after}, y2={y2_after}");
    }
}
