//! The settings pages share the existing theme editor and modal keyboard handling.
use super::{
    explorer, fs, fs_medium, h_div, icons,
    server_state::{profiles, transfers},
    state::{AppState, ViewTab},
    storage_state,
};
use crate::{
    settings::{ChartSmoothing, PerformanceProfile, Renderer},
    theme::Palette,
};
use rune::{El, LoginItemStatus, col, el, row, text};

#[derive(Debug, Default, Copy, Clone, PartialEq)]
pub enum Page {
    General,
    #[default]
    Appearance,
    Explorer,
    Ssh,
}

#[derive(Default)]
pub struct Preferences {
    pub page: Page,
    pub(crate) login: Option<LoginItemStatus>,
    pub(super) login_busy: bool,
    error: Option<String>,
    pub running_renderer: Renderer,
}

pub fn open(s: &mut AppState) {
    s.preferences.page = Page::General;
    s.appearance_open = true;
    s.preferences.error = None;
    login(s, None);
}

pub(super) fn open_ssh(s: &mut AppState) {
    s.preferences.page = Page::Ssh;
    s.appearance_open = true;
    profiles::cancel(s);
}

fn login(s: &mut AppState, change: Option<bool>) {
    if s.preferences.login_busy {
        return;
    }
    if cfg!(test) {
        s.preferences.login = Some(if change.unwrap_or(false) {
            LoginItemStatus::Enabled
        } else {
            LoginItemStatus::Disabled
        });
        return;
    }
    s.preferences.login_busy = true;
    storage_state::bg(
        s,
        "login-item",
        move || {
            let options = rune::LoginItemOptions::new().app_id("KamkmDirStat");
            match change {
                None => Ok(rune::login_item::status_with(&options)),
                Some(enabled) => rune::login_item::set_enabled_with(enabled, &options),
            }
        },
        |s, result| {
            s.preferences.login_busy = false;
            s.preferences.error = None;
            match result {
                Ok(status) => s.preferences.login = Some(status),
                Err(e) => s.preferences.error = Some(e.to_string()),
            }
        },
    );
}

fn control(key: &str, label: &str, active: bool, p: Palette) -> El {
    row()
        .key(key.to_owned())
        .role("button")
        .label(label.to_owned())
        .checked(active)
        .focusable(true)
        .h(31.0)
        .px(11.0)
        .center()
        .radius(6.0)
        .fill(if active { p.accent_surface } else { p.surface_raised })
        .border(1.0, if active { p.accent_text } else { p.border_strong })
        .hover(p.hover)
        .child(
            text(label.to_owned())
                .font(fs_medium(12.5))
                .color(if active { p.accent_text } else { p.text }),
        )
}

fn toggle(key: &'static str, name: &'static str, on: bool, p: Palette) -> El {
    row()
        .key(key)
        .role("switch")
        .label(name)
        .checked(on)
        .focusable(true)
        .size(40.0, 23.0)
        .radius(12.0)
        .fill(if on { p.accent } else { p.border_strong })
        .child(
            el().size(17.0, 17.0)
                .radius(9.0)
                .fill(if on { p.accent_fg } else { p.text })
                .absolute(if on { 20.0 } else { 3.0 }, 3.0),
        )
}

fn navigation(s: &AppState, p: Palette, wide: bool) -> El {
    let mut list = if wide {
        col().w(210.0).h_full().padding(14.0).pt(24.0).gap(5.0).fill(p.chrome)
    } else {
        row().w_full().px(14.0).py(8.0).gap(4.0).fill(p.chrome).scroll_x()
    };
    for (page, icon) in [
        (Page::General, icons::settings as fn(f32, rune::Color) -> El),
        (Page::Appearance, icons::sun),
        (Page::Explorer, icons::folder),
        (Page::Ssh, icons::server),
    ] {
        let active = page == s.preferences.page;
        let ink = if active { p.accent_text } else { p.text };
        let name = if page == Page::Ssh { "SSH".to_owned() } else { format!("{page:?}") };
        let mut item = row()
            .key(format!("settings-{name}"))
            .role("button")
            .label(name.clone())
            .checked(active)
            .h(if wide { 40.0 } else { 34.0 })
            .px(12.0)
            .gap(10.0)
            .center_y()
            .radius(7.0)
            .focusable(true)
            .hover(p.hover)
            .fill(if active { p.accent_surface } else { p.chrome })
            .on_press_tx(move |s: &mut AppState, tx| {
                if s.preferences.page != page {
                    let draft = s.theme_pane != super::theme_edit::ThemePane::None;
                    s.close_theme_panes();
                    if draft {
                        s.after_theme_change();
                    }
                    s.preferences.page = page;
                    tx.instant();
                }
            })
            .child(icon(17.0, if active { ink } else { p.text_muted }))
            .child(text(name).font(fs_medium(13.5)).color(ink));
        if wide {
            item = item.w_full();
        }
        list = list.child(item);
    }
    list
}

pub(super) fn view(s: &AppState, p: Palette, width: f32, left: f32) -> El {
    let wide = width >= 900.0;
    let available = (width - if wide { 211.0 } else { 0.0 } - 48.0).clamp(420.0, 760.0);
    let (title, subtitle) = match s.preferences.page {
        Page::General => ("General", "Choose how the app starts, renders and refreshes live data."),
        Page::Appearance => ("Appearance", "Choose a theme and arrange your Activity dashboard."),
        Page::Explorer => ("Explorer", "Manage thumbnails, saved folders and keyboard shortcuts."),
        Page::Ssh => ("SSH", "Manage saved connections and enable SFTP file transfers."),
    };
    let head = row()
        .w_full()
        .h(44.0)
        .pl(left + 12.0)
        .center_y()
        .gap(10.0)
        .fill(p.chrome)
        .window_drag()
        .child(
            super::tool("Back to app (Esc)", icons::back(18.0, p.text), p)
                .key("appearance-close")
                .on_press_tx(|s: &mut AppState, tx| {
                    profiles::cancel(s);
                    s.close_appearance();
                    tx.instant();
                }),
        )
        .child(text("Settings").font(fs_medium(15.0)).color(p.text));
    let page = col()
        .w(available)
        .gap(16.0)
        .pt(26.0)
        .pb(32.0)
        .child(
            col()
                .gap(5.0)
                .child(text(title).font(super::fs_bold(24.0)).color(p.text))
                .child(text(subtitle).font(fs(13.5)).color(p.text_muted).wrap()),
        )
        .child(page(s, p, available));
    let scroll = col()
        .key(format!("settings-body-{:?}", s.preferences.page))
        .scroll(rune::ScrollSpec::default())
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .items_center()
        .child(page);
    let content = if wide {
        row()
            .grow(1.0)
            .min_h(0.0)
            .w_full()
            .child(navigation(s, p, true))
            .child(super::v_div(p.border))
            .child(scroll.h_full())
    } else {
        col()
            .grow(1.0)
            .min_h(0.0)
            .w_full()
            .child(navigation(s, p, false))
            .child(h_div(p.border))
            .child(scroll.w_full())
    };
    col()
        .key("appearance-dialog")
        .role("dialog")
        .label("Settings")
        .w_full()
        .h_full()
        .fill(p.canvas)
        .child(head)
        .child(h_div(p.border))
        .child(content)
        .on_escape(|s: &mut AppState, tx| {
            if s.theme_draft.picker.is_some() {
                s.theme_draft.picker = None;
            } else if s.theme_pane != super::theme_edit::ThemePane::None {
                s.close_theme_panes();
                s.after_theme_change();
            } else {
                profiles::cancel(s);
                s.close_appearance();
            }
            tx.instant();
        })
}

fn card(p: Palette) -> El {
    col()
        .w_full()
        .gap(15.0)
        .padding(18.0)
        .fill(p.surface)
        .border(1.0, p.border)
        .radius(10.0)
}

fn section(name: &'static str, p: Palette) -> El {
    text(name).font(super::fs_bold(15.0)).color(p.text)
}

fn setting(title: &str, hint: &str, controls: El, p: Palette) -> El {
    let mut label = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(4.0)
        .child(text(title.to_owned()).font(fs_medium(14.0)).color(p.text));
    if !hint.is_empty() {
        label = label.child(text(hint.to_owned()).wrap().w_full().font(fs(12.5)).color(p.text_muted));
    }
    row().w_full().center_y().gap(16.0).child(label).child(controls)
}

fn choices<T: Copy + PartialEq + 'static>(
    key: &'static str,
    selected: T,
    options: &[(&str, T)],
    p: Palette,
    set: fn(&mut AppState, T),
) -> El {
    let mut line = row().padding(3.0).gap(2.0).radius(8.0).fill(p.canvas).border(1.0, p.border);
    for &(name, value) in options {
        let active = selected == value;
        line = line.child(
            row()
                .key(format!("{key}-{name}"))
                .role("button")
                .label(name.to_owned())
                .checked(active)
                .focusable(true)
                .h(29.0)
                .px(11.0)
                .center()
                .radius(5.0)
                .hover(p.hover)
                .fill(if active { p.accent_surface } else { p.canvas })
                .child(
                    text(name.to_owned())
                        .font(fs_medium(12.5))
                        .color(if active { p.accent_text } else { p.text_muted }),
                )
                .on_press(move |s: &mut AppState| {
                    if !active {
                        set(s, value);
                        s.save_prefs();
                    }
                }),
        );
    }
    line
}

fn open_login_settings(s: &mut AppState) {
    if s.preferences.login_busy {
        return;
    }
    s.preferences.login_busy = true;
    storage_state::bg(
        s,
        "login-settings",
        rune::login_item::open_settings,
        |s, result| {
            s.preferences.login_busy = false;
            if let Err(e) = result {
                s.preferences.error = Some(e.to_string());
            }
        },
    );
}

fn rate(key: &'static str, label: &'static str, ms: u64, p: Palette, set: fn(&mut AppState, u64)) -> El {
    let value = |n: u64| {
        if n % 1000 == 0 {
            format!("{} s", n / 1000)
        } else {
            format!("{:.1} s", n as f64 / 1000.0)
        }
    };
    let mut presets = row().gap(4.0);
    for n in [100, 500, 1000, 2000, 5000, 10000] {
        let name = value(n);
        presets = presets.child(
            control(&format!("{key}-{name}"), &name, ms == n, p).on_press(move |s: &mut AppState| {
                set(s, n);
                s.save_prefs();
            }),
        );
    }
    let pos = (ms as f32 - 100.0) / 9900.0;
    let slider = row()
        .key(format!("{key}-slider"))
        .role("slider")
        .label(label)
        .focusable(true)
        .range_value(ms as f64 / 1000.0, 0.1, 10.0)
        .w_full()
        .h(26.0)
        .center_y()
        .on_set_value(move |s: &mut AppState, v, _| {
            set(s, crate::settings::refresh_ms((v * 1000.0).round() as u64));
            s.save_prefs();
        })
        .on_key(move |s: &mut AppState, ev, tx| {
            let next = match ev.key {
                rune::Key::Left | rune::Key::Down => ms.saturating_sub(100),
                rune::Key::Right | rune::Key::Up => ms + 100,
                rune::Key::Home => 100,
                rune::Key::End => 10000,
                _ => return false,
            };
            set(s, crate::settings::refresh_ms(next));
            s.save_prefs();
            tx.instant();
            true
        })
        .on_drag(move |s: &mut AppState, d: &mut rune::Drag, tx| {
            if d.phase == rune::Phase::Down {
                d.data = ms as f32;
            }
            let fraction = ((d.x - 8.0) / (d.w - 16.0).max(1.0)).clamp(0.0, 1.0);
            let selected = if d.cancelled() {
                d.data as u64
            } else {
                100 + (fraction * 99.0).round() as u64 * 100
            };
            set(s, selected);
            if d.phase == rune::Phase::Up {
                s.save_prefs();
            }
            tx.instant();
        })
        .child(el().grow(pos).h(4.0).fill(p.accent).radius(2.0))
        .child(el().size(16.0, 16.0).fill(p.accent).border(3.0, p.accent_fg).radius(8.0))
        .child(el().grow(1.0 - pos).h(4.0).fill(p.border_strong).radius(2.0));
    col()
        .w_full()
        .gap(6.0)
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .child(text(label).font(fs_medium(14.0)).color(p.text))
                .child(text(value(ms)).font(super::fs_bold(15.0)).color(p.accent_text)),
        )
        .child(slider)
        .child(presets)
}

fn performance_profile(s: &AppState, p: Palette, width: f32) -> El {
    use PerformanceProfile::*;
    let selected = s.settings.performance_profile();
    let mut options = vec![
        ("Power saver", Some(PowerSaver)),
        ("Balanced", Some(Balanced)),
        ("Performance", Some(Performance)),
    ];
    if s.settings.has_custom_refresh() {
        options.push(("Custom", None));
    }
    let selector = choices("profile", selected, &options, p, |s, profile| {
        s.settings.set_performance_profile(profile);
    });
    let hint = match selected {
        Some(PowerSaver) => "Redraw charts less often to save power.",
        Some(Balanced) => "Default refresh rates for everyday use.",
        Some(Performance) => "Show live changes as quickly as possible. Uses more CPU.",
        None => "Your own refresh rates. Switch back to Custom to restore them.",
    };
    let title = section("Performance profile", p);
    let line = if width >= 610.0 {
        row().w_full().center_y().justify_between()
    } else {
        col().w_full().gap(8.0)
    };
    col().w_full().gap(6.0)
        .child(line.child(title).child(selector))
        .child(text(hint).font(fs(12.5)).color(p.text_muted).w_full().wrap())
}

fn general(s: &AppState, p: Palette, body: El, width: f32) -> El {
    let enabled = s.preferences.login == Some(LoginItemStatus::Enabled);
    let requires_approval = s.preferences.login == Some(LoginItemStatus::RequiresApproval);
    let hint = match s.preferences.login {
        Some(LoginItemStatus::RequiresApproval) => "Allow KamkmDirStat in your system’s startup settings.",
        Some(LoginItemStatus::NotFound | LoginItemStatus::Unsupported) => "Unavailable for this installation.",
        _ => "Open KamkmDirStat when you sign in.",
    };
    let button = toggle("settings-startup", "Start at login", enabled, p);
    let button = if s.preferences.login_busy
        || matches!(
            s.preferences.login,
            None | Some(
                LoginItemStatus::RequiresApproval
                    | LoginItemStatus::NotFound
                    | LoginItemStatus::Unsupported
            )
        ) {
        button.disabled(true).focusable(false)
    } else {
        button.on_press(move |s: &mut AppState| login(s, Some(!enabled)))
    };
    let mut app = card(p).child(setting("Start at login", hint, button, p));
    if requires_approval {
        let mut actions = row().gap(8.0).center_y();
        if cfg!(target_os = "macos") {
            let open_btn = control("settings-startup-open", "Open Login Items", false, p);
            actions = actions.child(if s.preferences.login_busy {
                open_btn.disabled(true).focusable(false)
            } else {
                open_btn.on_press(open_login_settings)
            });
        }
        let refresh_btn = control("settings-startup-refresh", "Refresh", false, p);
        let disable_btn = control("settings-startup-disable", "Remove entry", false, p);
        actions = actions
            .child(if s.preferences.login_busy {
                refresh_btn.disabled(true).focusable(false)
            } else {
                refresh_btn.on_press(|s: &mut AppState| login(s, None))
            })
            .child(if s.preferences.login_busy {
                disable_btn.disabled(true).focusable(false)
            } else {
                disable_btn.on_press(|s: &mut AppState| login(s, Some(false)))
            });
        app = app.child(actions);
    }
    if let Some(e) = &s.preferences.error {
        app = app.child(text(e.clone()).font(fs(12.0)).color(p.error_fg).wrap());
    }
    app = app.child(h_div(p.border)).child(setting(
        "Renderer",
        "Takes effect when the app restarts.",
        choices(
            "renderer",
            s.settings.renderer,
            &[("Auto", Renderer::Auto), ("CPU", Renderer::Cpu), ("GPU", Renderer::Gpu)],
            p,
            |s, v| s.settings.renderer = v,
        ),
        p,
    ));
    app = app.child(h_div(p.border)).child(setting(
        "Frame rate", "Show the frame rate while the window is updating.",
        toggle("show-fps", "Frame rate", s.settings.show_fps, p)
            .on_press(|s: &mut AppState| {
                s.settings.show_fps = !s.settings.show_fps;
                s.save_prefs();
            }), p));
    let mut behavior = card(p).child(setting(
        "Keep scan history after quitting",
        "Save paths and sizes for the last eight scans per folder set. Turning this off keeps new scans temporary.",
        toggle("keep-scan-history", "Keep scan history after quitting", s.settings.keep_scan_history, p)
            .on_press(|s: &mut AppState| {
                s.settings.keep_scan_history = !s.settings.keep_scan_history;
                s.save_prefs();
            }), p));
    if cfg!(windows) {
        behavior = behavior.child(h_div(p.border)).child(setting(
            "Close to system tray", "Keep monitoring when the window closes. Turn off to quit instead.",
            toggle("close-to-tray", "Close to system tray", s.settings.close_to_tray, p)
                .on_press(|s: &mut AppState| {
                    s.settings.close_to_tray = !s.settings.close_to_tray;
                    s.save_prefs();
                }), p));
    }
    body.child(app)
        .child(card(p)
            .child(performance_profile(s, p, width))
            .child(h_div(p.border))
            .child(rate("activity", "Activity", s.settings.activity_refresh_ms, p, |s, v| s.settings.activity_refresh_ms = v))
            .child(h_div(p.border))
            .child(rate("history", "Live history", s.settings.history_refresh_ms, p, |s, v| s.settings.history_refresh_ms = v))
            .child(h_div(p.border))
            .child(setting(
                "Chart smoothing",
                "Smooth short spikes in new Activity readings. The numbers stay live.",
                choices("chart-smoothing", s.settings.chart_smoothing, &[
                    ("Raw", ChartSmoothing::Raw),
                    ("Balanced", ChartSmoothing::Balanced),
                    ("Smooth", ChartSmoothing::Smooth),
                ], p, |s, mode| s.settings.chart_smoothing = mode),
                p,
            )))
        .child(text("Drag a slider or use the arrow keys to adjust by 0.1 seconds. Activity always shows the last minute.")
            .font(fs(12.5)).color(p.text_muted).w_full().wrap())
        .child(behavior)
}

pub fn customize(s: &AppState, p: Palette) -> El {
    let enabled = s.active_ws().monitor_sample.is_some();
    let mut button = control("btn-layout", "Customize layout", false, p)
        .gap(6.0)
        .child(icons::layout(15.0, p.text_muted));
    if enabled {
        button = button.on_press(|s: &mut AppState| {
            s.close_appearance();
            s.set_tab(ViewTab::Activity);
            s.layout_editing = true;
        });
    } else {
        button = button.disabled(true).focusable(false);
    }
    setting(
        "Activity dashboard",
        if enabled {
            "Move, resize or hide sections."
        } else {
            "Start monitoring to arrange sections."
        },
        button,
        p,
    )
}

fn keycap(keys: &str, p: Palette) -> El {
    row()
        .h(25.0)
        .px(8.0)
        .center()
        .radius(5.0)
        .border(1.0, p.border_strong)
        .fill(p.canvas)
        .child(text(keys.to_owned()).font(fs_medium(12.0)).color(p.text))
}

fn explorer_page(s: &AppState, p: Palette, body: El, width: f32) -> El {
    let thumbs = s.settings.thumbnails;
    let mut body = body.child(card(p).child(setting(
        "Media thumbnails",
        "Preview local photos and video frames.",
        toggle("settings-thumbnails", "Media thumbnails", thumbs, p).on_press(move |s: &mut AppState| {
            explorer::set_thumbnails(s, !thumbs);
            s.save_prefs();
        }),
        p,
    )));
    let ctrl = if cfg!(target_os = "macos") { "⌘" } else { "Ctrl" };
    body = body.child(card(p).child(setting(
        "Remember folder views",
        "Save the layout and zoom for each local folder. Turning this off clears the saved paths.",
        toggle("folder-views", "Remember folder views", s.settings.remember_folder_views, p)
            .on_press(|s: &mut AppState| {
                s.settings.remember_folder_views = !s.settings.remember_folder_views;
                if !s.settings.remember_folder_views { s.settings.folder_views.clear(); }
                s.save_prefs();
            }), p)));
    let can_save = explorer::can_save_macro(s);
    let saved_count = s.settings.explorer_macros.len();
    let caption = row()
        .w_full()
        .center_y()
        .justify_between()
        .child(section("Explorer macros", p))
        .child(text(format!("{saved_count} of 4 saved")).font(fs(12.5)).color(p.text_muted));
    body = body.child(caption);
    let mut saves = card(p).gap(10.0);
    if saved_count == 0 && !can_save {
        saves = saves.child(row().center_y().gap(14.0)
            .child(el().size(42.0,42.0).center().radius(10.0).fill(p.accent_surface).child(icons::folder(21.0,p.accent_text)))
            .child(col().grow(1.0).min_w(0.0).gap(5.0)
                .child(text("Save a folder and its view").font(fs_medium(14.0)).color(p.text))
                .child(text(format!("In a local folder, press {ctrl}+Shift+F1 to save the path, filter, sorting and view. Press {ctrl}+F1 to return."))
                    .font(fs(13.0)).color(p.text_muted).w_full().wrap()))
            .child(control("open-explorer","Open Explorer",true,p).on_press(|s: &mut AppState| {
                s.close_appearance();
                s.machine_tab = super::state::MachineTab::Local;
                s.set_tab(ViewTab::Explorer);
            })));
    } else {
        saves = saves.child(
            text(format!(
                "Save with {ctrl}+Shift+F1–F4. Use {ctrl}+F1–F4 to reopen a saved view."
            ))
            .font(fs(13.0))
            .color(p.text_muted)
            .wrap()
            .w_full(),
        );
        for slot in 1..=4 {
            let saved = s.settings.explorer_macros.get(&slot);
            if saved.is_none() && !can_save {
                continue;
            }
            let path = saved.map_or("Available", |m| m.path.as_str());
            let mut line = row()
                .w_full()
                .key(format!("macro-{slot}"))
                .center_y()
                .gap(10.0)
                .child(keycap(&format!("{ctrl}+F{slot}"), p))
                .child(
                    text(path.to_owned())
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate()
                        .help(path.to_owned())
                        .font(fs(13.0))
                        .color(if saved.is_some() { p.text } else { p.text_muted }),
                );
            if can_save {
                line = line.child(
                    control(
                        &format!("save-{slot}"),
                        if saved.is_some() { "Replace" } else { "Save" },
                        false,
                        p,
                    )
                    .on_press(move |s: &mut AppState| explorer::save_macro(s, slot)),
                );
            }
            if saved.is_some() {
                line = line
                    .child(
                        control(&format!("run-{slot}"), "Run", true, p).on_press(move |s: &mut AppState| {
                            s.close_appearance();
                            explorer::run_macro(s, slot);
                        }),
                    )
                    .child(
                        super::tool("Clear macro", icons::trash_can(16.0, p.text_muted), p)
                            .key(format!("clear-{slot}"))
                            .on_press(move |s: &mut AppState| {
                                s.settings.explorer_macros.remove(&slot);
                                s.save_prefs();
                            }),
                    );
            }
            saves = saves.child(h_div(p.border)).child(line);
        }
    }
    let shortcut = move |(name, keys): (&'static str, &'static str)| {
        row()
            .grow(1.0)
            .min_w(0.0)
            .center_y()
            .gap(8.0)
            .child(text(name).font(fs(13.0)).color(p.text).grow(1.0))
            .child(keycap(&keys.replace("Ctrl", ctrl), p))
    };
    const SHORTCUTS: [((&str, &str), (&str, &str)); 9] = [
        (("Zoom in / out", "Ctrl++ / Ctrl+-"), ("Resize items", "Ctrl+Wheel")),
        (("Reset zoom", "Ctrl+0"), ("List / Grid", "Ctrl+Shift+1 / 2")),
        (("New home tab", "Ctrl+T"), ("Edit address", "Ctrl+L")),
        (("Reopen tab", "Ctrl+Shift+T"), ("Split panes", "F6")),
        (("Undo file operation", "Ctrl+Z"), ("Redo", "Ctrl+Y")),
        (("Close tab", "Ctrl+W"), ("Filter folder", "Ctrl+F")),
        (("Next tab", "Ctrl+Tab"), ("Copy path", "Ctrl+Shift+C")),
        (("Preview", "Space"), ("Rename", "F2")),
        (("Refresh", "F5"), ("Parent folder", "Alt+Up")),
    ];
    // Reuse the page's scroll viewport. Fixed heights preserve the scroll range
    // without measuring every keycap when the page is first opened.
    let narrow = width < 550.0;
    let count = SHORTCUTS.len() * if narrow { 2 } else { 1 };
    let list = col().key("folder-shortcuts").w_full()
        .growth(rune::GrowthSpec::default())
        .virtual_row_heights(|_: &AppState, _| 37.0)
        .virtual_rows_version((narrow, p.cache_key()))
        .virtual_overscan(0.1, 0.05)
        .virtual_rows(count, 37.0, |_: &AppState, i| format!("folder-shortcut-{i}").into(),
            move |_: &AppState, i| {
                let (a, b) = SHORTCUTS[if narrow { i / 2 } else { i }];
                let line = row().w_full().h(37.0).gap(36.0).center_y();
                if narrow {
                    line.child(shortcut(if i % 2 == 0 { a } else { b }))
                } else {
                    line.child(shortcut(a)).child(shortcut(b))
                }
            });
    let keys = card(p).child(list);
    body.child(saves).child(section("Keyboard shortcuts", p)).child(keys)
}

fn ssh_page(s: &AppState, p: Palette, body: El) -> El {
    let profiles = &s.server.profiles;
    let profile_card = if let Some(draft) = &profiles.draft {
        card(p).child(super::server_view::profile_editor(s, draft, p))
    } else {
        let mut list = card(p);
        match profiles.saved() {
            Ok(saved) => {
                list = list.child(row().w_full().center_y().justify_between()
                    .child(section("Saved profiles", p))
                    .child(control("ssh-profile-add", "Add profile", true, p).on_press_tx(|s: &mut AppState, tx| {
                        profiles::begin(s, None);
                        tx.focus("ssh-profile-name", true);
                    })));
                if saved.is_empty() {
                    list = list.child(text("No saved profiles yet.").font(fs(12.5)).color(p.text_muted));
                }
                for profile in saved {
                    let name = profile.name.clone();
                    let details = format!("{} · {}", profile.name, profile.endpoint());
                    list = list.child(h_div(p.border)).child(
                        row().w_full().gap(12.0).center_y()
                            .child(text(details).font(fs(13.0)).color(p.text).grow(1.0).min_w(0.0).truncate())
                            .child(control(&format!("ssh-profile-edit-{name}"), "Edit", false, p)
                                .label(format!("Edit {name}"))
                                .on_press_tx(move |s: &mut AppState, tx| {
                                    profiles::begin(s, Some(&name));
                                    tx.focus("ssh-profile-name", true);
                                })),
                    );
                }
            }
            Err(error) => {
                list = list.child(section("Saved profiles", p)).child(
                    text(format!("Could not load SSH profiles. {error}"))
                        .role("status").font(fs(12.5)).color(p.error_fg).w_full().wrap(),
                );
            }
        }
        list
    };

    let active = s.server.transfers.active();
    let ready = transfers::ready(s);
    let toggle = toggle("ssh-transfer-enable", "SFTP file transfers", s.server.transfers.enabled, p);
    let toggle = if ready && !active {
        toggle.on_press(transfers::toggle)
    } else {
        toggle.focusable(false).layer_opacity(0.6)
    };
    let hint = if active {
        "Finish or cancel the current transfer to change this setting."
    } else if !ready {
        "Connect to a server to enable uploads and downloads for that connection."
    } else {
        "Allow uploads and downloads of individual files for this connection."
    };
    body.child(profile_card)
        .child(card(p).child(setting("SFTP file transfers", hint, toggle, p)))
}

fn page(s: &AppState, p: Palette, width: f32) -> El {
    let body = col().w_full().gap(16.0);
    match s.preferences.page {
        Page::Appearance => super::dialogs::appearance_body(s, p, width)
            .fill(p.surface)
            .border(1.0, p.border)
            .radius(10.0),
        Page::General => general(s, p, body, width),
        Page::Explorer => explorer_page(s, p, body, width),
        Page::Ssh => ssh_page(s, p, body),
    }
}
