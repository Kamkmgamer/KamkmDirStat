//! Inline details for the selected live process.
use crate::backend::monitor::{MonitorSample, ProcessSample};
use crate::format::format_bytes;
use crate::theme::Palette;
use crate::ui::state::{AppState, MachineTab};
use crate::ui::{fs, fs_bold};
use rune::{Color, El, Shape, canvas, col, row, text};
use std::collections::VecDeque;

#[derive(Default)]
pub struct Processes {
    selected: Option<Detail>,
}

struct Detail {
    machine: MachineTab,
    process: ProcessSample,
    points: VecDeque<(i64, f32, u64)>,
    group_count: usize,
    group_cpu: f32,
    group_mem: u64,
}

impl Processes {
    fn choose(&mut self, machine: MachineTab, sample: &MonitorSample, pid: u32) {
        self.selected = sample
            .processes
            .iter()
            .find(|p| p.pid == pid)
            .map(|p| Detail {
                machine,
                process: p.clone(),
                points: VecDeque::new(),
                group_count: 0,
                group_cpu: 0.0,
                group_mem: 0,
            });
        self.observe(machine, sample);
    }

    fn observe(&mut self, machine: MachineTab, sample: &MonitorSample) {
        let Some(detail) = self.selected.as_mut() else {
            return;
        };
        if detail.machine != machine {
            return;
        }
        if sample.processes.is_empty() && !sample.processes_complete {
            return;
        }
        let Some(process) = sample
            .processes
            .iter()
            .find(|p| p.pid == detail.process.pid)
        else {
            if sample.processes_complete {
                self.selected = None;
            }
            return;
        };
        if process.start_time != detail.process.start_time {
            self.selected = None;
            return;
        }
        detail.process = process.clone();
        let group = sample.processes.iter().filter(|p| p.name == process.name);
        let (mut count, mut cpu, mut mem) = (0usize, 0.0f32, 0u64);
        for p in group {
            count += 1;
            cpu += p.cpu_pct;
            mem = mem.saturating_add(p.mem_bytes);
        }
        detail.group_count = count;
        detail.group_cpu = cpu;
        detail.group_mem = mem;
        let t = sample.timestamp_ms;
        if detail.points.back().is_some_and(|v| t < v.0) {
            detail.points.clear();
        }
        if detail.points.back().is_some_and(|v| t == v.0) {
            detail.points.pop_back();
        }
        detail
            .points
            .push_back((t, process.cpu_pct, process.mem_bytes));
        while detail
            .points
            .front()
            .is_some_and(|v| v.0 < t.saturating_sub(60_000))
        {
            detail.points.pop_front();
        }
        while detail.points.len() > 600 {
            detail.points.pop_front();
        }
    }
}

pub fn reset(s: &mut AppState, which: MachineTab) {
    if s.processes
        .selected
        .as_ref()
        .is_some_and(|d| d.machine == which)
    {
        s.processes.selected = None;
    }
}

pub fn observe(s: &mut AppState, which: MachineTab, sample: &MonitorSample) {
    s.processes.observe(which, sample);
}

pub fn select(s: &mut AppState, pid: u32) {
    let machine = s.machine_tab;
    let ws = match machine {
        MachineTab::Local => &s.local,
        MachineTab::Remote => &s.remote,
    };
    let sample = ws
        .monitor_sample
        .as_ref()
        .filter(|m| m.processes.iter().any(|p| p.pid == pid))
        .or_else(|| {
            ws.mon
                .process_sample
                .as_ref()
                .filter(|_| ws.monitor_sample.as_ref().is_none_or(|m| !m.processes_complete))
        })
        .or(ws.monitor_sample.as_ref())
        .cloned();
    if let Some(sample) = sample {
        s.processes.choose(machine, &sample, pid);
    }
}

fn graph(points: &VecDeque<(i64, f32, u64)>, memory: bool, color: Color, border: Color) -> El {
    let (w, h) = (200.0f32, 32.0f32);
    let mut shape = Shape::new().view_box(w, h).line(
        [0.0, h - 1.0],
        [w, h - 1.0],
        1.0,
        rune::LineCap::Butt,
        border,
    );
    if let Some(end) = points.back().map(|p| p.0) {
        let max = if memory {
            points.iter().map(|p| p.2 as f32).fold(1.0f32, f32::max)
        } else {
            100.0
        };
        let line: Vec<[f32; 2]> = points
            .iter()
            .map(|p| {
                let value = if memory {
                    p.2 as f32
                } else if p.1.is_finite() {
                    p.1
                } else {
                    0.0
                };
                [
                    w * (1.0 - (end.saturating_sub(p.0) as f32 / 60_000.0).clamp(0.0, 1.0)),
                    h - 2.0 - (h - 4.0) * (value / max).clamp(0.0, 1.0),
                ]
            })
            .collect();
        if line.len() > 1 {
            shape = shape.stroke(line, 1.5, color);
        }
    }
    canvas(shape).w_full().h(h)
}

pub fn panel(s: &AppState, p: Palette) -> Option<El> {
    let d = s
        .processes
        .selected
        .as_ref()
        .filter(|d| d.machine == s.machine_tab)?;
    let proc = &d.process;
    let group = if d.group_count > 1 {
        format!(
            "{} same-name processes · {:.1}% CPU · {} memory{}",
            d.group_count,
            d.group_cpu,
            format_bytes(d.group_mem),
            if match d.machine {
                MachineTab::Local => &s.local,
                MachineTab::Remote => &s.remote,
            }
            .monitor_sample
            .as_ref()
            .is_some_and(|s| !s.processes_complete)
            {
                " (partial list)"
            } else {
                ""
            }
        )
    } else {
        format!(
            "User: {}",
            if proc.user.is_empty() {
                "unknown"
            } else {
                &proc.user
            }
        )
    };
    let metric = |label: String, memory: bool, color: Color| {
        col()
            .grow(1.0)
            .min_w(0.0)
            .gap(3.0)
            .child(text(label).font(fs(11.0)).color(p.text_muted).truncate())
            .child(graph(&d.points, memory, color, p.border))
    };
    Some(
        col()
            .w_full()
            .px(14.0)
            .py(8.0)
            .gap(5.0)
            .fill(p.surface_raised)
            .child(
                row()
                    .w_full()
                    .gap(8.0)
                    .center_y()
                    .child(
                        text(format!("{} · PID {}", proc.name, proc.pid))
                            .font(fs_bold(12.5))
                            .color(p.text)
                            .grow(1.0)
                            .min_w(0.0)
                            .truncate(),
                    )
                    .child(
                        text("Close")
                            .font(fs(11.5))
                            .color(p.accent_text)
                            .role("button")
                            .focusable(true)
                            .on_press(|s: &mut AppState| s.processes.selected = None),
                    ),
            )
            .child(
                text(group)
                    .font(fs(11.0))
                    .color(p.text_muted)
                    .w_full()
                    .truncate(),
            )
            .child(
                row()
                    .w_full()
                    .gap(12.0)
                    .child(metric(
                        format!("CPU {:.1}% · last minute", proc.cpu_pct),
                        false,
                        p.chart1,
                    ))
                    .child(metric(
                        format!("Memory {} · last minute", format_bytes(proc.mem_bytes)),
                        true,
                        p.chart2,
                    )),
            ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample(t: i64, pid: u32, start: u64) -> MonitorSample {
        MonitorSample {
            timestamp_ms: t,
            processes_complete: true,
            processes: vec![ProcessSample {
                pid,
                start_time: start,
                name: "test".into(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }
    #[test]
    fn selection_is_machine_and_start_time_scoped() {
        let mut state = Processes::default();
        state.choose(MachineTab::Local, &sample(1000, 7, 10), 7);
        state.observe(MachineTab::Remote, &sample(2000, 7, 11));
        assert!(state.selected.is_some());
        state.observe(MachineTab::Local, &sample(2000, 7, 11));
        assert!(state.selected.is_none());
    }
    #[test]
    fn history_expires_and_partial_lists_do_not_clear_selection() {
        let mut state = Processes::default();
        state.choose(MachineTab::Local, &sample(1000, 7, 10), 7);
        state.observe(MachineTab::Local, &sample(62000, 7, 10));
        assert_eq!(state.selected.as_ref().unwrap().points.len(), 1);
        state.observe(
            MachineTab::Local,
            &MonitorSample {
                processes_complete: false,
                ..Default::default()
            },
        );
        assert!(state.selected.is_some());
        state.observe(
            MachineTab::Local,
            &MonitorSample {
                processes_complete: true,
                ..Default::default()
            },
        );
        assert!(state.selected.is_none());
    }
}
