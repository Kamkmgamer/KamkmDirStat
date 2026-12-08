//! History timeline view (5m..72h, CPU/Memory/GPU/Network) and Events log.

use crate::backend::history::{EventKind, EventSeverity, HistoryPoint};
use crate::format::{format_bytes, format_rate};
use crate::theme::{Palette, with_alpha};
use crate::ui::state::{AppState, ConfirmAction, HistoryMetric, MachineTab};
use crate::ui::{fs, fs_bold, fs_medium, h_div, icons};
use rune::{Color, El, LineCap, PopupMenu, ScrollSpec, Shape, ShapeGradient, Tx, canvas, col, el, row, text};

fn pill(key: &str, label: &str, active: bool, p: Palette) -> El {
    row()
        .key(key.to_string())
        .h(24.0)
        .px(9.0)
        .center_y()
        .radius(5.0)
        .fill(if active { p.accent_surface } else { p.surface_raised })
        .border(1.0, if active { p.accent } else { p.border })
        .hover(p.hover)
        .child(
            text(label)
                .font(fs(11.5))
                .color(if active { p.accent_text } else { p.text_muted }),
        )
}

fn svg_icon(d: &str, size: f32, color: Color) -> El {
    canvas(
        Shape::new()
            .view_box(16.0, 16.0)
            .stroke_svg(d, 1.5, LineCap::Round, color),
    )
    .size(size, size)
}

const ICON_REFRESH: &str = "M13.25 3.25v3h-3M13 6.25A5.25 5.25 0 1 0 13.25 9";
const ICON_TRASH: &str = "M2.75 4.25h10.5M6.25 4.25V3c0-.41.34-.75.75-.75h2c.41 0 .75.34.75.75v1.25M4 4.25l.6 8.4c.05.62.57 1.1 1.2 1.1h4.4c.63 0 1.15-.48 1.2-1.1l.6-8.4";
const ICON_CHEVRON: &str = "M5 6.5 8 9.5 11 6.5";

fn range_label(secs: i64) -> &'static str {
    match secs {
        300 => "last 5 minutes",
        900 => "last 15 minutes",
        3600 => "last 1 hour",
        10800 => "last 3 hours",
        21600 => "last 6 hours",
        86400 => "last 24 hours",
        _ => "last 72 hours",
    }
}

fn pct0(v: f32) -> String {
    if v.is_finite() { format!("{}%", v.round() as i64) } else { "–".into() }
}

/// Short time labels for the x axis, at round steps like the original's `historyTicks`.
fn time_ticks(from_ms: i64, to_ms: i64, count: usize) -> Vec<(f32, String)> {
    use chrono::{Local, TimeZone};
    let from = from_ms as f64 / 1000.0;
    let to = to_ms as f64 / 1000.0;
    let span = (to - from).max(0.001);
    let steps = [
        5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 900.0, 1800.0, 3600.0, 7200.0, 10800.0,
        21600.0, 43200.0, 86400.0,
    ];
    let step = steps
        .iter()
        .copied()
        .find(|s| span / s <= (count.max(2) - 1) as f64)
        .unwrap_or(86400.0);
    let offset = Local::now().offset().local_minus_utc() as f64;
    let mut out = Vec::new();
    let mut t = ((from + offset) / step).ceil() * step - offset;
    while t <= to {
        if let Some(d) = Local.timestamp_opt(t as i64, 0).single() {
            let label = if span <= 900.0 {
                d.format("%-I:%M:%S %p").to_string()
            } else if span <= 86400.0 {
                d.format("%-I:%M %p").to_string()
            } else {
                d.format("%a %-I:%M %p").to_string()
            };
            out.push((((t - from) / span) as f32, label));
        }
        t += step;
    }
    out
}

/// The machine the History tab shows: the one picked in its menu, or else the one selected
/// in the sidebar.
pub fn history_machine(s: &AppState) -> String {
    s.history_machine.clone().unwrap_or_else(|| match s.machine_tab {
        MachineTab::Local => "local".to_string(),
        MachineTab::Remote => s.ssh.machine_key(),
    })
}

/// Whether `machine` is being monitored right now.
fn is_monitored(s: &AppState, machine: &str) -> bool {
    if machine == "local" {
        s.local.monitor_running
    } else {
        s.remote.monitor_running && s.ssh.machine_key() == machine
    }
}

fn machine_name(machine: &str) -> String {
    if machine == "local" { "This computer".to_string() } else { machine.to_string() }
}

/// A machine's name as the picker shows it, with "· monitoring" while it is monitored.
pub fn machine_label(s: &AppState, machine: &str) -> String {
    let who = machine_name(machine);
    if is_monitored(s, machine) { format!("{who} · monitoring") } else { who }
}

/// The machines the picker offers: this computer, machines with recorded history, and the
/// SSH machine being monitored now.
pub fn history_machines(s: &AppState) -> Vec<String> {
    let mut list = s.history.machines();
    if s.remote.monitor_running {
        let key = s.ssh.machine_key();
        if !list.contains(&key) {
            list.push(key);
        }
    }
    list
}

fn open_machine_menu(s: &mut AppState, tx: &mut Tx) {
    let current = history_machine(s);
    let options: Vec<(String, String)> =
        history_machines(s).into_iter().map(|m| (m.clone(), machine_label(s, &m))).collect();
    tx.popup_menu(PopupMenu::picker(options, &current), "hist-machine", |s: &mut AppState, picked, _| {
        if let Some(id) = picked {
            s.history_machine = Some(id.to_string());
            s.history_refreshed_ms = chrono::Utc::now().timestamp_millis();
        }
    });
}

/// A dashed horizontal rule, as the original's `setLineDash([2,4])` gridlines: a dashed ring
/// clipped to its top edge.
fn dashed_rule(c: Color) -> El {
    el().w_full()
        .h(1.0)
        .clip_rounded(0.0)
        .child(el().w_full().h(6.0).border(1.0, c).border_dash(2.0, 4.0))
}

pub fn view_history(s: &AppState, p: Palette) -> El {
    let machine_key = history_machine(s);
    let points = s.history.points_for(&machine_key, s.history_range_secs);
    let is_local = machine_key == "local";
    let who = machine_name(&machine_key);
    let monitored = is_monitored(s, &machine_key);

    // ---- Toolbar ----
    let machine_label = machine_label(s, &machine_key);
    let machine_box = row()
        .key("hist-machine")
        .role("button")
        .label("Computer whose history is shown")
        .focusable(true)
        .hover(p.hover)
        .on_press_tx(open_machine_menu)
        .h(28.0)
        .min_w(228.0)
        .pl(10.0)
        .pr(8.0)
        .gap(8.0)
        .center_y()
        .justify_between()
        .radius(6.0)
        .fill(p.input_bg)
        .border(1.0, p.input)
        .child(text(machine_label).font(fs(12.0)).color(p.text).truncate())
        .child(svg_icon(ICON_CHEVRON, 14.0, p.text_muted));
    let refresh_btn = row()
        .key("hist-refresh")
        .role("button")
        .label("Refresh")
        .focusable(true)
        .size(30.0, 30.0)
        .center()
        .radius(6.0)
        .hover(p.hover)
        .on_press(|s: &mut AppState| s.history_refreshed_ms = chrono::Utc::now().timestamp_millis())
        .child(svg_icon(ICON_REFRESH, 15.0, p.text_muted));
    let clear_key = machine_key.clone();
    let clear_label = if is_local { "this computer".to_string() } else { machine_key.clone() };
    let clear_btn = row()
        .key("hist-clear")
        .role("button")
        .label("Clear")
        .focusable(true)
        .h(26.0)
        .px(9.0)
        .gap(7.0)
        .center_y()
        .radius(6.0)
        .hover(p.error_surface)
        .on_press(move |s: &mut AppState| {
            s.confirm = Some(ConfirmAction::ClearHistory {
                machine: clear_key.clone(),
                label: clear_label.clone(),
            })
        })
        .child(svg_icon(ICON_TRASH, 15.0, p.error_fg))
        .child(text("Clear").font(fs_medium(12.0)).color(p.error_fg));

    let head = row()
        .w_full()
        .px(16.0)
        .pt(14.0)
        .pb(12.0)
        .gap(8.0)
        .center_y()
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(text("History").font(fs_bold(16.0)).color(p.text))
                .child(
                    text(format!("{} · {}", who.to_lowercase(), range_label(s.history_range_secs)))
                        .font(fs(12.0))
                        .color(p.text_muted),
                ),
        )
        .child(machine_box)
        .child(refresh_btn)
        .child(clear_btn);

    // ---- Metric tabs with the latest value of each ----
    let last = points.last();
    let metrics = [
        ("CPU", HistoryMetric::Cpu, last.map(|l| pct0(l.cpu_pct))),
        ("Memory", HistoryMetric::Memory, last.map(|l| pct0(l.mem_pct))),
        ("GPU", HistoryMetric::Gpu, last.map(|l| pct0(l.gpu_pct))),
        (
            "Network",
            HistoryMetric::Network,
            last.map(|l| format!("↓{} ↑{}", format_rate(l.net_rx_bps), format_rate(l.net_tx_bps))),
        ),
    ];
    let mut metric_row = row().gap(4.0).center_y().flex_wrap();
    for (lbl, m, value) in metrics {
        let on = s.history_metric == m;
        metric_row = metric_row.child(
            row()
                .key(format!("hm-{lbl}"))
                .role("button")
                .label(lbl)
                .checked(on)
                .focusable(true)
                .h(28.0)
                .px(12.0)
                .gap(6.0)
                .center_y()
                .radius(14.0)
                .fill(if on { p.accent_surface } else { Color::TRANSPARENT })
                .hover(if on { p.accent_surface } else { p.surface_raised })
                .on_press(move |s: &mut AppState| s.history_metric = m)
                .child(
                    text(lbl)
                        .font(fs_bold(12.5))
                        .color(if on { p.accent_text } else { p.text_muted }),
                )
                .child(
                    text(value.unwrap_or_else(|| "–".into()))
                        .font(fs_medium(11.0))
                        .color(if on { with_alpha(p.accent_text, 0.85) } else { p.text_faint }),
                ),
        );
    }

    let ranges = [
        ("5m", 300i64),
        ("15m", 900),
        ("1h", 3600),
        ("3h", 10800),
        ("6h", 21600),
        ("24h", 86400),
        ("72h", 259200),
    ];
    let mut range_row = row()
        .gap(2.0)
        .padding(2.0)
        .radius(7.0)
        .fill(p.surface_raised)
        .border(1.0, p.border);
    for (lbl, secs) in ranges {
        let on = s.history_range_secs == secs;
        range_row = range_row.child(
            row()
                .key(format!("hr-{lbl}"))
                .role("button")
                .label(lbl)
                .checked(on)
                .focusable(true)
                .h(22.0)
                .px(9.0)
                .center_y()
                .radius(4.0)
                .fill(if on { p.surface_overlay } else { Color::TRANSPARENT })
                .border(1.0, if on { p.border_strong } else { Color::TRANSPARENT })
                .on_press(move |s: &mut AppState| s.history_range_secs = secs)
                .child(
                    text(lbl)
                        .font(if on { fs_bold(12.0) } else { fs_medium(12.0) })
                        .color(if on { p.text } else { p.text_muted }),
                ),
        );
    }

    let panel_head = row()
        .w_full()
        .min_h(42.0)
        .pl(14.0)
        .pr(10.0)
        .py(6.0)
        .gap(14.0)
        .center_y()
        .flex_wrap()
        .justify_between()
        .child(metric_row)
        .child(range_row);

    // ---- Chart ----
    let network = s.history_metric == HistoryMetric::Network;
    let metric = s.history_metric;
    let get = move |pt: &HistoryPoint| -> f32 {
        match metric {
            HistoryMetric::Cpu => pt.cpu_pct,
            HistoryMetric::Memory => pt.mem_pct,
            HistoryMetric::Gpu => pt.gpu_pct,
            HistoryMetric::Network => pt.net_rx_bps as f32,
        }
    };
    let max_val = if network {
        let m = points
            .iter()
            .map(|pt| pt.net_rx_bps.max(pt.net_tx_bps) as f32)
            .fold(1.0f32, f32::max);
        let mag = 10f32.powf(m.log10().floor());
        let n = m / mag;
        (if n <= 1.0 {
            1.0
        } else if n <= 2.0 {
            2.0
        } else if n <= 5.0 {
            5.0
        } else {
            10.0
        }) * mag
    } else {
        100.0
    };
    let scale_label = |v: f32| -> String {
        if network { format_rate(v as f64) } else { format!("{}%", v.round() as i64) }
    };

    let now_ms = chrono::Utc::now().timestamp_millis();
    // The chart ends now while the machine is monitored, as the original's does, and at the
    // last reload (or the last sample, if later) otherwise.
    let last_ms = points.last().map(|l| l.timestamp_ms).unwrap_or(now_ms);
    let to_ms = if monitored { now_ms.max(last_ms) } else { s.history_refreshed_ms.max(last_ms) };
    let window_from = to_ms - s.history_range_secs * 1000;
    // Live ranges start at the first sample so a short recording fills the chart.
    let from_ms = points
        .first()
        .map(|f| f.timestamp_ms.min(to_ms - 30_000).max(window_from))
        .unwrap_or(window_from);
    let span = (to_ms - from_ms).max(1) as f32;

    let (w, h) = (1000.0f32, 400.0f32);
    let mut shape = Shape::new().view_box(w, h);
    shape = shape.line([0.0, h - 0.5], [w, h - 0.5], 1.0, LineCap::Butt, p.border_strong);
    let xy = |pt: &HistoryPoint, v: f32| -> [f32; 2] {
        [
            ((pt.timestamp_ms - from_ms) as f32 / span).clamp(0.0, 1.0) * w,
            h - (v / max_val).clamp(0.0, 1.0) * h,
        ]
    };
    if points.len() >= 2 {
        let line: Vec<[f32; 2]> = points.iter().map(|pt| xy(pt, get(pt))).collect();
        let mut area = Vec::with_capacity(line.len() + 2);
        area.push([line[0][0], h]);
        area.extend(line.iter().copied());
        area.push([line[line.len() - 1][0], h]);
        let grad = ShapeGradient::vertical(with_alpha(p.chart1, 0.28), with_alpha(p.chart1, 0.02));
        shape = shape.fill_gradient(area, grad).stroke(line, 1.75, p.chart1);
        if network {
            let tx: Vec<[f32; 2]> = points.iter().map(|pt| xy(pt, pt.net_tx_bps as f32)).collect();
            shape = shape.stroke(tx, 1.5, p.chart2);
        }
    }

    // Scale labels on the right, centred on the quarter lines.
    let mut scale_col = col().w(52.0).h_full().pl(8.0);
    for q in (1..=4).rev() {
        let gap = if q == 4 { 0.0001 } else { 1.0 };
        scale_col = scale_col.child(el().grow(gap).w_full()).child(
            el().w_full().h(0.0).child(
                text(scale_label(max_val * q as f32 / 4.0))
                    .font(fs_medium(10.0))
                    .color(p.text_faint)
                    .absolute(0.0, -7.0),
            ),
        );
    }
    scale_col = scale_col.child(el().grow(1.0).w_full());

    // Time labels below the chart.
    let ticks = time_ticks(from_ms, to_ms, 7);
    let mut tick_row = row().w_full().h(18.0).pr(52.0);
    let mut prev = 0.0f32;
    for (f, label) in ticks {
        let est = label.chars().count() as f32 * 5.4;
        tick_row = tick_row.child(el().grow((f - prev).max(0.0001)).h_full()).child(
            el().w(0.0).h_full().child(
                text(label)
                    .font(fs_medium(10.0))
                    .color(p.text_faint)
                    .absolute(-est / 2.0, 5.0),
            ),
        );
        prev = f;
    }
    tick_row = tick_row.child(el().grow((1.0 - prev).max(0.0001)).h_full());

    let chart_area: El = if points.is_empty() {
        col()
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .center()
            .gap(8.0)
            .child(
                text(if is_local { "No local history yet" } else { "No history for this server yet" })
                    .font(fs_bold(15.0))
                    .color(p.text),
            )
            .child(text("Recorded while monitoring runs.").font(fs(13.0)).color(p.text_muted))
    } else {
        col()
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .pl(14.0)
            .pt(22.0)
            .pb(9.0)
            .pr(18.0)
            .child(
                row()
                    .w_full()
                    .grow(1.0)
                    .min_h(0.0)
                    .child(
                        el().grow(1.0)
                            .h_full()
                            .min_w(0.0)
                            .child(
                                col()
                                    .absolute(0.0, 0.0)
                                    .w_full()
                                    .h_full()
                                    .child(dashed_rule(p.border_strong))
                                    .child(el().grow(1.0).w_full())
                                    .child(dashed_rule(p.border_strong))
                                    .child(el().grow(1.0).w_full())
                                    .child(dashed_rule(p.border_strong))
                                    .child(el().grow(1.0).w_full())
                                    .child(dashed_rule(p.border_strong))
                                    .child(el().grow(1.0).w_full()),
                            )
                            .child(canvas(shape).w_full().h_full()),
                    )
                    .child(scale_col),
            )
            .child(tick_row)
    };

    let coverage = match (points.first(), points.last()) {
        (Some(f), Some(l)) if points.len() > 1 => format!(
            "{} samples · {}",
            points.len(),
            crate::format::format_duration(((l.timestamp_ms - f.timestamp_ms) / 1000).max(0) as u64)
        ),
        (Some(_), _) => "1 sample".to_string(),
        _ => "No samples loaded".to_string(),
    };
    let foot = row()
        .w_full()
        .h(35.0)
        .px(14.0)
        .gap(16.0)
        .center_y()
        .child(
            row().grow(1.0).min_w(0.0).child(
                text("Hover to inspect · drag to zoom")
                    .font(fs(11.5))
                    .color(p.text_muted)
                    .truncate(),
            ),
        )
        .child(text(coverage).font(fs(11.5)).color(p.text_faint));

    let chart_panel = col()
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .radius(9.0)
        .fill(p.surface)
        .border(1.0, p.border)
        .clip_rounded(9.0)
        .child(panel_head)
        .child(h_div(p.border))
        .child(chart_area)
        .child(h_div(p.border))
        .child(foot);

    // ---- Processes ----
    let mut proc_body = col().w_full().px(14.0).py(12.0);
    match last {
        Some(l) if !l.top_procs.is_empty() => {
            let at = chrono::DateTime::from_timestamp_millis(l.timestamp_ms)
                .map(|d| d.with_timezone(&chrono::Local).format("%-I:%M:%S %p").to_string())
                .unwrap_or_default();
            proc_body = proc_body.child(
                el().w_full().pb(12.0).child(
                    text(format!("Latest sample · {at}"))
                        .font(fs(11.5))
                        .color(p.text_faint)
                        .wrap(),
                ),
            );
            for (i, (name, cpu, mem)) in l.top_procs.iter().enumerate() {
                if i > 0 {
                    proc_body = proc_body.child(h_div(p.border));
                }
                let item = col()
                    .w_full()
                    .gap(3.0)
                    .pt(if i == 0 { 0.0 } else { 10.0 })
                    .pb(10.0)
                    .child(
                        row()
                            .w_full()
                            .gap(10.0)
                            .child(
                                row().grow(1.0).min_w(0.0).child(
                                    text(name.clone()).font(fs_bold(13.0)).color(p.text).truncate(),
                                ),
                            )
                            .child(text(format!("{cpu:.1}%")).font(fs(13.0)).color(p.text)),
                    )
                    .child(
                        text(format!("{} memory", format_bytes(*mem)))
                            .font(fs(11.5))
                            .color(p.text_muted),
                    );
                proc_body = proc_body.child(item);
            }
        }
        _ => {
            proc_body = proc_body.child(
                text("Hover the timeline to see them.")
                    .font(fs(11.5))
                    .color(p.text_faint),
            );
        }
    }
    let proc_panel = col()
        .w(310.0)
        .h_full()
        .radius(9.0)
        .fill(p.surface)
        .border(1.0, p.border)
        .clip_rounded(9.0)
        .child(
            row()
                .w_full()
                .min_h(42.0)
                .pl(14.0)
                .pr(10.0)
                .gap(7.0)
                .center_y()
                .child(icons::list(16.0, p.text_faint))
                .child(text("Processes").font(fs_bold(12.5)).color(p.text)),
        )
        .child(h_div(p.border))
        .child(proc_body.scroll(ScrollSpec::default()).grow(1.0).min_h(0.0));

    let grid = row()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(16.0)
        .pb(16.0)
        .gap(12.0)
        .child(chart_panel)
        .child(proc_panel);

    col()
        .grow(1.0)
        .h_full()
        .min_h(0.0)
        .min_w(0.0)
        .fill(p.canvas)
        .child(head)
        .child(grid)
}

pub fn view_events(s: &AppState, p: Palette) -> El {
    let head = col().w_full().child(
        row()
            .w_full()
            .px(14.0)
            .py(10.0)
            .justify_between()
            .center_y()
            .child(
                col()
                    .gap(2.0)
                    .child(text("Events").font(fs_medium(15.0)).color(p.text))
                    .child(
                        text("High CPU, memory, GPU, and process threshold alerts")
                            .font(fs(11.5))
                            .color(p.text_muted),
                    ),
            ),
    ).child(h_div(p.border));

    let filters = col().w_full().child(
        row()
            .w_full()
            .px(14.0)
            .py(8.0)
            .gap(6.0)
            .center_y()
            .fill(p.surface)
            .child(
                pill("ev-all", "All", s.event_filter_kind.is_none(), p)
                    .on_press(|s: &mut AppState| s.event_filter_kind = None),
            )
            .child(
                pill("ev-cpu", "CPU", s.event_filter_kind == Some(EventKind::ResourceCpu), p)
                    .on_press(|s: &mut AppState| s.event_filter_kind = Some(EventKind::ResourceCpu)),
            )
            .child(
                pill("ev-mem", "Memory", s.event_filter_kind == Some(EventKind::ResourceMemory), p)
                    .on_press(|s: &mut AppState| s.event_filter_kind = Some(EventKind::ResourceMemory)),
            )
            .child(
                pill("ev-gpu", "GPU", s.event_filter_kind == Some(EventKind::ResourceGpu), p)
                    .on_press(|s: &mut AppState| s.event_filter_kind = Some(EventKind::ResourceGpu)),
            )
            .child(el().grow(1.0))
            .child(
                pill("sev-all", "Any severity", s.event_filter_severity.is_none(), p)
                    .on_press(|s: &mut AppState| s.event_filter_severity = None),
            )
            .child(
                pill("sev-warn", "Warning", s.event_filter_severity == Some(EventSeverity::Warning), p)
                    .on_press(|s: &mut AppState| s.event_filter_severity = Some(EventSeverity::Warning)),
            ),
    ).child(h_div(p.border));

    let mut list = col().w_full().padding(14.0).gap(8.0);
    let query = crate::backend::history::EventQuery {
        kind: s.event_filter_kind.map_or(Default::default(), crate::backend::history::EventTypeFilter::Kind),
        severity: s.event_filter_severity,
        ..Default::default()
    };
    let filtered = s.history.events(&history_machine(s), &query, 0, 0).events;

    if filtered.is_empty() {
        list = list.child(
            col()
                .w_full()
                .padding(24.0)
                .center()
                .gap(4.0)
                .child(text("No events recorded").font(fs_medium(14.0)).color(p.text))
                .child(
                    text("Resource alerts appear automatically when CPU, memory, or GPU spikes.")
                        .font(fs(12.0))
                        .color(p.text_muted),
                ),
        );
    } else {
        for (i, ev) in filtered.iter().enumerate() {
            let border_col = match ev.severity {
                EventSeverity::Warning => p.warning,
                EventSeverity::Notice => p.accent,
                EventSeverity::Info => p.border,
            };
            list = list.child(
                col()
                    .key(format!("event-{i}"))
                    .w_full()
                    .padding(10.0)
                    .gap(3.0)
                    .radius(6.0)
                    .fill(p.surface)
                    .border(1.0, border_col)
                    .child(text(ev.title.clone()).font(fs_medium(12.5)).color(p.text))
                    .child(text(ev.detail.clone()).font(fs(11.5)).color(p.text_muted)),
            );
        }
    }

    col()
        .grow(1.0)
        .h_full()
        .min_h(0.0)
        .min_w(0.0)
        .fill(p.canvas)
        .child(head)
        .child(filters)
        .child(list.scroll(ScrollSpec::default()).grow(1.0).min_h(0.0))
}
