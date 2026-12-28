use super::{fs, fs_bold, fs_medium, h_div, history_state::run_bg, state::AppState};
use crate::backend::monitor::MonitorSample;
use crate::theme::Palette;
use chrono::{Local, TimeZone};
use rune::{El, FileDialogOptions, ScrollSpec, Tx, col, row, text};
use std::collections::{BTreeMap, HashSet};

#[derive(Default, Clone, serde::Serialize)]
struct Usage {
    running_ms: i64,
    focused_ms: i64,
}

fn button(label: &'static str, palette: Palette) -> El {
    row()
        .key(format!("workflow-{label}"))
        .role("button")
        .label(label)
        .focusable(true)
        .h(28.0)
        .px(10.0)
        .center_y()
        .radius(5.0)
        .fill(palette.surface_raised)
        .hover(palette.hover)
        .child(text(label).font(fs_medium(12.0)).color(palette.text))
}

pub fn entry(state: &AppState, palette: Palette) -> El {
    button(
        if state.workflow.running {
            "Workflow running"
        } else {
            "Workflow"
        },
        palette,
    )
    .on_press(|state: &mut AppState| state.workflow.visible = true)
}

fn export(_: &mut AppState, tx: &mut Tx) {
    let options = FileDialogOptions {
        title: "Export all workflow hours".into(),
        file_name: Some(format!("workflow-{}.json", Local::now().format("%Y%m%d-%H%M%S"))),
        ..Default::default()
    }
    .filter("Workflow JSON", &["json"]);
    tx.save_file(options, |state: &mut AppState, result, _| match result {
        Ok(Some(path)) => {
            let hours = state.workflow.hours.clone();
            run_bg(
                state,
                move || -> std::io::Result<()> {
                    let bytes = serde_json::to_vec_pretty(&hours)?;
                    std::fs::write(path, bytes)
                },
                |state, result| match result {
                    Ok(()) => state.show_toast("Workflow exported".into(), String::new(), false),
                    Err(error) => state.show_toast("Export failed".into(), error.to_string(), true),
                },
            );
        }
        Ok(None) => (),
        Err(error) => state.show_toast("Export failed".into(), error.to_string(), true),
    });
}

fn duration(ms: i64) -> String {
    format!("{}m {:02}s", ms / 60_000, ms / 1000 % 60)
}

fn control(label: &'static str, icon: El, palette: Palette) -> El {
    super::tool(label, icon, palette).key(format!("workflow-{label}"))
}

pub fn view(state: &AppState, palette: Palette) -> El {
    use super::icons;
    let workflow = &state.workflow;
    let ink = palette.text_muted;
    let mut actions = row()
        .w_full()
        .center_y()
        .gap(6.0)
        .flex_wrap()
        .child(
            control("Back to history", icons::chev_left(17.0, ink), palette)
                .on_press(|state: &mut AppState| state.workflow.visible = false),
        )
        .child(text("Workflow").font(fs_bold(16.0)).color(palette.text))
        .child(text("This PC").font(fs(12.0)).color(ink))
        .child(
            control("Tracking details", icons::lock(15.0, ink), palette)
                .checked(workflow.details)
                .on_press(|state: &mut AppState| state.workflow.details ^= true),
        )
        .child(rune::el().grow(1.0));
    #[cfg(windows)]
    {
        actions = actions.child(
            control("Open screen snipping", icons::camera(16.0, ink), palette)
                .help("Screenshot · Win+Shift+R for video where supported")
                .on_press(|state: &mut AppState| {
                    if let Err(error) = crate::backend::open::open_default("ms-screenclip:") {
                        state.show_toast("Cannot open screen snipping".into(), error, true);
                    }
                }),
        );
        if workflow.running {
            let enabled = workflow.reminder.is_some();
            actions = actions.child(
                control(
                    if enabled {
                        "Disable reminders"
                    } else {
                        "Remind me every 10–30 active minutes"
                    },
                    icons::history(16.0, if enabled { palette.accent_text } else { ink }),
                    palette,
                )
                .checked(enabled)
                .fill(if enabled { palette.accent_surface } else { palette.canvas })
                .on_press(|state: &mut AppState| {
                    state.workflow.reminder = if state.workflow.reminder.is_some() {
                        None
                    } else {
                        Some(next_reminder())
                    };
                }),
            );
        }
    }
    if !workflow.hours.is_empty() {
        actions = actions.child(
            control("Export all hours", icons::download(16.0, ink), palette)
                .help("Export all hours as JSON")
                .on_press_tx(export),
        );
        if workflow.confirm_clear {
            actions = actions
                .child(
                    button("Stop and erase", palette)
                        .fill(palette.error_surface)
                        .on_press(|state: &mut AppState| {
                            state.workflow = Workflow {
                                visible: true,
                                ..Default::default()
                            };
                        }),
                )
                .child(button("Cancel", palette).on_press(|state: &mut AppState| state.workflow.confirm_clear = false));
        } else {
            actions = actions.child(
                control("Clear", icons::trash_can(16.0, palette.error_fg), palette)
                    .on_press(|state: &mut AppState| state.workflow.confirm_clear = true),
            );
        }
    }
    let label = if workflow.running {
        "Pause tracking"
    } else {
        "Start tracking"
    };
    actions = actions.child(
        row()
            .key(format!("workflow-{label}"))
            .role("button")
            .label(label)
            .focusable(true)
            .h(31.0)
            .px(12.0)
            .center_y()
            .gap(7.0)
            .radius(6.0)
            .fill(palette.accent)
            .hover(palette.accent_hover)
            .child(if workflow.running {
                icons::pause(14.0, palette.accent_fg)
            } else {
                icons::pulse(16.0, palette.accent_fg)
            })
            .child(text(label).font(fs_medium(12.5)).color(palette.accent_fg))
            .on_press(|state: &mut AppState| {
                if state.workflow.running {
                    state.workflow.pause();
                } else {
                    if !state.local.monitor_running {
                        state.start_local_monitor();
                    }
                    state.workflow.running = state.local.monitor_running;
                }
            }),
    );
    let note = move |value: &'static str| text(value).font(fs(12.0)).color(ink).w_full().wrap();
    let mut panel = col()
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .padding(16.0)
        .gap(12.0)
        .fill(palette.canvas)
        .child(actions);
    if workflow.details {
        panel = panel.child(note("Tracking continues in the tray. Only your app names and timings are kept, for 24 sampled hours or until exit. Exports and regular monitor history are separate."));
        #[cfg(windows)]
        {
            panel = panel.child(note("Focus stops after 60 seconds idle. Reminders are in-app only. Windows handles manual captures; nothing is captured automatically."));
        }
    }
    #[cfg(not(windows))]
    {
        panel = panel.child(note("Only running time is available here. Focus tracking requires Windows."));
    }
    let Some((hour, apps)) = workflow
        .selected
        .as_ref()
        .and_then(|key| workflow.hours.get_key_value(key))
        .or_else(|| workflow.hours.last_key_value())
    else {
        return panel.child(
            col()
                .grow(1.0)
                .w_full()
                .center()
                .gap(10.0)
                .child(icons::pulse(36.0, palette.accent_text))
                .child(
                    text(if workflow.running {
                        "Waiting for samples…"
                    } else {
                        "See where your time goes"
                    })
                    .font(fs_bold(17.0))
                    .color(palette.text),
                )
                .child(
                    text("App names and focus time stay in memory until exit.")
                        .font(fs(13.0))
                        .color(ink)
                        .wrap(),
                )
                .child(
                    text("Tracking continues in the tray. No automatic captures.")
                        .font(fs(12.0))
                        .color(ink)
                        .wrap(),
                ),
        );
    };
    let focus = |apps: &BTreeMap<String, Usage>| apps.values().map(|usage| usage.focused_ms).sum::<i64>();
    let mut timeline = row().w_full().gap(4.0).scroll_x().center_y();
    for (key, values) in workflow.hours.iter().rev() {
        let selected = key.clone();
        let total = focus(values);
        let active = key == hour;
        let color = if active { palette.accent } else { palette.text_faint };
        timeline = timeline.child(
            col()
                .key(format!("hour-{key}"))
                .role("button")
                .label(key.clone())
                .help(format!("{key} · {} focused", duration(total)))
                .focusable(true)
                .checked(active)
                .w(50.0)
                .h(76.0)
                .center()
                .gap(4.0)
                .radius(5.0)
                .fill(if active { palette.accent_surface } else { palette.surface })
                .hover(palette.hover)
                .child(
                    col().h(44.0).w(26.0).justify_end().child(
                        rune::el()
                            .w_full()
                            .h((total as f32 / 3_600_000.0 * 44.0).clamp(2.0, 44.0))
                            .radius(2.0)
                            .fill(color),
                    ),
                )
                .child(
                    text(key.split_whitespace().nth(1).unwrap_or(key).to_owned())
                        .font(fs_medium(11.5))
                        .color(if active { palette.accent_text } else { ink }),
                )
                .on_press(move |state: &mut AppState| state.workflow.selected = Some(selected.clone())),
        );
    }
    panel = panel.child(
        col()
            .w_full()
            .gap(8.0)
            .padding(12.0)
            .fill(palette.surface)
            .border(1.0, palette.border)
            .radius(8.0)
            .child(
                row()
                    .w_full()
                    .gap(10.0)
                    .center_y()
                    .child(
                        text(format!("{} focused", duration(focus(apps))))
                            .font(fs_bold(15.0))
                            .color(palette.text),
                    )
                    .child(text(hour.clone()).font(fs(12.0)).color(ink).grow(1.0).min_w(0.0).truncate())
                    .child(
                        button("Follow latest", palette)
                            .checked(workflow.selected.is_none())
                            .on_press(|state: &mut AppState| state.workflow.selected = None),
                    ),
            )
            .child(timeline),
    );
    let mut rows: Vec<_> = apps.iter().map(|(name, usage)| (name.clone(), usage.clone())).collect();
    rows.sort_by_key(|(_, usage)| (-usage.focused_ms, -usage.running_ms));
    let total = focus(apps).max(1) as f32;
    let line = move |name: String, focused: String, running: String, share: f32| {
        let mut bar = row().grow(1.0).min_w(0.0).h(5.0).radius(2.5);
        if share > 0.0 {
            bar = bar
                .fill(palette.border)
                .child(rune::el().grow(share).h_full().radius(2.5).fill(palette.accent))
                .child(rune::el().grow(1.0 - share).h_full());
        }
        row()
            .w_full()
            .h(34.0)
            .center_y()
            .px(14.0)
            .gap(12.0)
            .child(
                text(name.clone())
                    .help(name)
                    .grow(2.0)
                    .min_w(0.0)
                    .font(fs_medium(12.5))
                    .color(palette.text)
                    .truncate(),
            )
            .child(bar)
            .child(text(focused).w(78.0).font(fs(12.0)).color(palette.text))
            .child(text(running).w(78.0).font(fs(12.0)).color(ink))
    };
    let list = col()
        .key(format!("workflow-list-{hour}"))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .child(col().growth(rune::GrowthSpec::default()).w_full().virtual_overscan(0.5, 0.2).virtual_rows(
            rows.len(),
            34.0,
            |_: &AppState, index| format!("workflow-app-{index}").into(),
            move |_: &AppState, index| {
                let (name, usage) = &rows[index];
                line(
                    name.clone(),
                    if usage.focused_ms == 0 {
                        "—".into()
                    } else {
                        duration(usage.focused_ms)
                    },
                    duration(usage.running_ms),
                    usage.focused_ms as f32 / total,
                )
                .hover(palette.hover)
            },
        ));
    panel.child(
        col()
            .grow(1.0)
            .min_h(0.0)
            .w_full()
            .fill(palette.surface)
            .border(1.0, palette.border)
            .radius(8.0)
            .child(line("Application".into(), "Focused".into(), "Running".into(), 0.0))
            .child(h_div(palette.border))
            .child(list),
    )
}

pub fn demo(state: &mut AppState) {
    state.workflow.visible = true;
    for (index, minutes) in [22, 41, 35, 13, 48, 25, 44, 31].into_iter().enumerate() {
        let apps = state
            .workflow
            .hours
            .entry(format!("2026-12-13 {:02}:00 +02:00", index + 9))
            .or_default();
        for (name, share) in [
            ("Code.exe", 60),
            ("chrome.exe", 25),
            ("WindowsTerminal.exe", 15),
            ("explorer.exe", 0),
        ] {
            apps.insert(
                name.to_owned(),
                Usage {
                    focused_ms: minutes * share * 600,
                    running_ms: 3_600_000,
                },
            );
        }
    }
}

#[derive(Default)]
pub struct Workflow {
    details: bool,
    pub visible: bool,
    pub running: bool,
    hours: BTreeMap<String, BTreeMap<String, Usage>>,
    previous: Option<i64>,
    reminder: Option<i64>,
    selected: Option<String>,
    confirm_clear: bool,
}

#[cfg(windows)]
fn foreground() -> Option<u32> {
    use windows::Win32::{
        System::SystemInformation::GetTickCount,
        UI::{
            Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO},
            WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId},
        },
    };
    let mut input = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    let mut pid = 0;
    unsafe {
        if !GetLastInputInfo(&mut input).as_bool() || GetTickCount().wrapping_sub(input.dwTime) >= 60_000 {
            return None;
        }
        GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid));
    }
    (pid != 0).then_some(pid)
}

#[cfg(not(windows))]
fn foreground() -> Option<u32> {
    None
}

fn next_reminder() -> i64 {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut random = [0u8];
    let _ = SystemRandom::new().fill(&mut random);
    (10 + i64::from(random[0]) % 21) * 60_000
}

impl Workflow {
    pub fn pause(&mut self) {
        self.running = false;
        self.previous = None;
        self.reminder = None;
    }

    pub fn observe(&mut self, sample: &MonitorSample) -> bool {
        self.record(sample, foreground())
    }

    fn record(&mut self, sample: &MonitorSample, foreground_pid: Option<u32>) -> bool {
        if !self.running {
            return false;
        }
        if sample.processes.is_empty() && !sample.processes_complete {
            return false;
        }
        let now = sample.timestamp_ms;
        let Some(start) = self.previous.replace(now) else {
            return false;
        };
        let elapsed = now.saturating_sub(start);
        if !(1..=3000).contains(&elapsed) {
            return false;
        }
        let mut seen = HashSet::new();
        let mut focused = None;
        for process in &sample.processes {
            if !process.own || process.kernel || process.name.is_empty() {
                continue;
            }
            let name = process.name.as_str();
            seen.insert(name);
            if foreground_pid == Some(process.pid) {
                focused = Some(name);
            }
        }
        let mut cursor = start;
        while cursor < now {
            let Some(local) = Local.timestamp_millis_opt(cursor).single() else {
                return false;
            };
            let end = now.min(cursor + 60_000 - cursor.rem_euclid(60_000));
            let key = local.format("%Y-%m-%d %H:00 %:z").to_string();
            let apps = self.hours.entry(key).or_default();
            for &name in &seen {
                let usage = match apps.get_mut(name) {
                    Some(value) => value,
                    None => apps.entry(name.to_owned()).or_default(),
                };
                usage.running_ms += end - cursor;
                if Some(name) == focused {
                    usage.focused_ms += end - cursor;
                }
            }
            cursor = end;
        }
        while self.hours.len() > 24 {
            self.hours.pop_first();
        }
        if let Some(remaining) = &mut self.reminder
            && focused.is_some()
        {
            *remaining -= elapsed;
            if *remaining <= 0 {
                *remaining = next_reminder();
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::monitor::ProcessSample;

    fn sample(timestamp_ms: i64) -> MonitorSample {
        let app = ProcessSample {
            name: "editor.exe".into(),
            pid: 1,
            own: true,
            ..Default::default()
        };
        MonitorSample {
            timestamp_ms,
            processes: vec![
                app.clone(),
                ProcessSample { pid: 2, ..app },
                ProcessSample {
                    name: "other.exe".into(),
                    pid: 3,
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn private_by_default_and_no_double_counting() {
        let mut workflow = Workflow::default();
        workflow.record(&sample(0), Some(1));
        workflow.record(&sample(1000), Some(1));
        assert!(workflow.hours.is_empty());
        workflow.running = true;
        workflow.reminder = Some(1000);
        workflow.record(&sample(2000), None);
        assert!(!workflow.record(&sample(3000), None));
        assert!(workflow.record(&sample(4000), Some(2)));
        workflow.record(&sample(5000), Some(3));
        workflow.record(&sample(30000), Some(1));
        workflow.pause();
        workflow.record(&sample(31000), Some(1));
        assert!(workflow.reminder.is_none());
        let apps = workflow.hours.values().next().unwrap();
        assert_eq!(apps.len(), 1);
        assert_eq!(apps["editor.exe"].running_ms, 3000);
        assert_eq!(apps["editor.exe"].focused_ms, 1000);
        assert!(!serde_json::to_string(&workflow.hours).unwrap().contains("other.exe"));
    }

    #[test]
    fn splits_local_hours_and_bounds_retention() {
        let mut workflow = Workflow {
            running: true,
            ..Default::default()
        };
        let boundary = Local.with_ymd_and_hms(2026, 1, 12, 10, 0, 0).unwrap().timestamp_millis();
        for hour in 0..26 {
            let time = boundary + hour * 3_600_000;
            workflow.record(&sample(time - 500), Some(1));
            workflow.record(&sample(time + 500), Some(1));
            if hour == 0 {
                assert_eq!(workflow.hours.len(), 2);
                assert!(workflow.hours.values().all(|apps| apps["editor.exe"].focused_ms == 500));
            }
        }
        assert_eq!(workflow.hours.len(), 24);
    }
}
