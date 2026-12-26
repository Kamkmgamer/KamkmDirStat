//! The History and Events tabs, as the original's `#history` and `#events` views
//! (`ui/history.js`). History draws one metric over a range read from the history store, with
//! the alerts as marks along the top; hovering inspects a time (the readout, a tip and the
//! nearest process snapshot), dragging across zooms, and the arrow keys step through the
//! samples. Events lists what was recorded, searchable and filtered, newest first.
//! The state and the reads behind both live in `history_state`.

use crate::backend::history::{EventSeverity, HistProcess, Point, SystemEvent};
use crate::format::{format_count, format_rate, process_line};
use crate::theme::{Palette, with_alpha};
use crate::ui::history_state::{
    EVENT_PAGE, EVENT_TYPES, HistoryData, alerts_near_in, PROCESS_HINT, ProcessPanel, chart_layout, coverage_text, date_time_label,
    event_type_label, event_when, history_gap, history_ticks, metric_label, metric_value, process_meta,
    rate_max, readout_text, severity_label, smooth, time_label, trace_smooth,
};
use crate::ui::state::{AppState, HistoryMetric, ViewTab};
use crate::ui::{fs, fs_bold, fs_medium, h_div, icons};
use rune::{
    Color, Cursor, Drag, El, GrowthSpec, Key, LineCap, Phase, PopupMenu, ScrollSpec, Shape, ShapeGradient, Tx, canvas,
    col, el, row, text, text_input,
};
use std::borrow::Cow;
use std::sync::Arc;

fn svg_icon(d: &'static str, size: f32, color: Color) -> El {
    icons::svg_stroke(d, size, color)
}

const ICON_REFRESH: &str = "M13.25 3.25v3h-3M13 6.25A5.25 5.25 0 1 0 13.25 9";
const ICON_TRASH: &str = "M2.75 4.25h10.5M6.25 4.25V3c0-.41.34-.75.75-.75h2c.41 0 .75.34.75.75v1.25M4 4.25l.6 8.4c.05.62.57 1.1 1.2 1.1h4.4c.63 0 1.15-.48 1.2-1.1l.6-8.4";
const ICON_CHEVRON: &str = "M5 6.5 8 9.5 11 6.5";

const RANGES: [(&str, i64, &str); 7] = [
    ("5m", 300, "Last 5 minutes"),
    ("15m", 900, "Last 15 minutes"),
    ("1h", 3600, "Last hour"),
    ("3h", 10800, "Last 3 hours"),
    ("6h", 21600, "Last 6 hours"),
    ("24h", 86400, "Last 24 hours"),
    ("72h", 259200, "Last 72 hours"),
];

/// The chart's size before its first layout.
const CHART_FALLBACK: (f32, f32) = (820.0, 360.0);

// ---- Shared pieces ----

/// A select-like button that opens a picker menu.
fn picker_button(key: &str, label: &str, value: String, min_w: f32, p: Palette) -> El {
    row()
        .key(key.to_string())
        .role("button")
        .label(label)
        .focusable(true)
        .hover(p.hover)
        .h(28.0)
        .min_w(min_w)
        .pl(10.0)
        .pr(8.0)
        .gap(8.0)
        .center_y()
        .justify_between()
        .radius(6.0)
        .fill(p.input_bg)
        .border(1.0, p.input)
        .child(text(value).font(fs(12.0)).color(p.text).truncate())
        .child(svg_icon(ICON_CHEVRON, 14.0, p.text_muted))
}

fn open_machine_menu(s: &mut AppState, tx: &mut Tx, key: &'static str) {
    let current = s.shown_history_machine();
    let options: Vec<(String, String)> = s.picker_machines().into_iter().map(|m| (m.clone(), s.picker_label(&m))).collect();
    tx.popup_menu(PopupMenu::picker(options, &current), key, |s: &mut AppState, picked, _| {
        if let Some(id) = picked {
            s.select_history_machine(id);
        }
    });
}

fn machine_picker(s: &AppState, key: &'static str, label: &str, p: Palette) -> El {
    let shown = s.shown_history_machine();
    picker_button(key, label, s.picker_label(&shown), 228.0, p).on_press_tx(move |s: &mut AppState, tx: &mut Tx| open_machine_menu(s, tx, key))
}

fn refresh_button(key: &str, p: Palette) -> El {
    row()
        .key(key.to_string())
        .role("button")
        .label("Refresh")
        .help("Refresh")
        .focusable(true)
        .size(30.0, 30.0)
        .center()
        .radius(6.0)
        .hover(p.hover)
        .child(svg_icon(ICON_REFRESH, 15.0, p.text_muted))
}

/// A storage problem, as the original's `.notice.error` under the header.
fn storage_notice(key: &str, msg: &str, p: Palette) -> Option<El> {
    (!msg.is_empty()).then(|| {
        row()
            .key(key.to_string())
            .role("status")
            .w_full()
            .px(12.0)
            .py(8.0)
            .radius(8.0)
            .fill(p.error_surface)
            .border(1.0, p.error)
            .child(text(msg.to_string()).font(fs(12.5)).color(p.error_fg).w_full().wrap())
    })
}

fn header(title: &str, p: Palette) -> El {
    text(title).font(fs_bold(16.0)).color(p.text).grow(1.0).min_w(72.0)
}

fn empty_state(key: &str, title: &str, detail: &str, p: Palette) -> El {
    let mut c = col().key(key.to_string()).w_full().grow(1.0).min_h(0.0).center().gap(6.0).padding(24.0).child(text(title).font(fs_bold(15.0)).color(p.text));
    if !detail.is_empty() {
        c = c.child(text(detail.to_string()).font(fs(13.0)).color(p.text_muted).wrap());
    }
    c
}

/// A dashed line between two points, as `setLineDash([2,4])`.
fn dashed(mut shape: Shape, a: [f32; 2], b: [f32; 2], color: Color) -> Shape {
    let len = (b[0] - a[0]).hypot(b[1] - a[1]);
    if len <= 0.0 {
        return shape;
    }
    let (ux, uy) = ((b[0] - a[0]) / len, (b[1] - a[1]) / len);
    let mut t = 0.0;
    while t < len {
        let e = (t + 2.0).min(len);
        shape = shape.line([a[0] + ux * t, a[1] + uy * t], [a[0] + ux * e, a[1] + uy * e], 1.0, LineCap::Butt, color);
        t += 6.0;
    }
    shape
}

// ---- History ----

/// The time inspected or under the pointer.
fn shown_time(s: &AppState) -> Option<i64> {
    s.hist.hover.or(s.hist.cursor)
}

/// The readout for a time: the values nearest it and up to three alerts beside it, from the
/// loaded range (Go: `historyReadoutText`).
fn readout(data: &HistoryData, ms: i64) -> String {
    let base = readout_text(data, ms, &[]);
    let near: Vec<&str> = alerts_near_in(data, ms).into_iter().map(|e| e.title.as_str()).collect();
    if near.is_empty() || !base.contains(" · CPU ") { base } else { format!("{base} · {}", near.join(" · ")) }
}

/// The time at a point across the chart.
fn time_at(data: &HistoryData, x: f32, w: f32, h: f32) -> i64 {
    let (left, right, _, _) = chart_layout(w, h, scale_width(data, HistoryMetric::Cpu));
    let f = ((x - left) / (right - left).max(1.0)).clamp(0.0, 1.0) as f64;
    data.from_ms + (f * (data.to_ms - data.from_ms) as f64).round() as i64
}

fn metric_max(m: HistoryMetric, points: &[Point]) -> f64 {
    match m {
        HistoryMetric::Disk => rate_max(points.iter().map(|p| p.disk_read.max(p.disk_write)).fold(1.0, f64::max)),
        HistoryMetric::Network => rate_max(points.iter().map(|p| p.rx.max(p.tx)).fold(1.0, f64::max)),
        _ => 100.0,
    }
}

fn scale_label(m: HistoryMetric, v: f64) -> String {
    if matches!(m, HistoryMetric::Disk | HistoryMetric::Network) {
        format_rate(v)
    } else {
        format!("{}%", v.round() as i64)
    }
}

/// About how wide the scale's labels are; a fixed width keeps the time under the pointer the
/// same whichever metric is shown.
fn scale_width(_data: &HistoryData, _m: HistoryMetric) -> f32 {
    62.0
}

/// One series, split where samples are missing or far apart; a lone sample is a dot. With
/// `base`, the area under it is shaded (Go: `drawHistorySeries`).
#[allow(clippy::too_many_arguments)]
fn draw_series(
    mut shape: Shape,
    points: &[Point],
    get: impl Fn(&Point) -> Option<f64>,
    radius: f64,
    gap: f64,
    x: &dyn Fn(f64) -> f32,
    y: &dyn Fn(f64) -> f32,
    color: Color,
    width: f32,
    base: Option<f32>,
) -> Shape {
    let values = smooth(points, get, radius, gap);
    let mut segments: Vec<Vec<[f32; 2]>> = Vec::new();
    let mut current: Vec<[f32; 2]> = Vec::new();
    let mut previous: Option<f64> = None;
    for (p, v) in points.iter().zip(values) {
        let missing = v.is_none_or(|v| !v.is_finite());
        if missing || previous.is_some_and(|t| p.time - t > gap) {
            if !current.is_empty() {
                segments.push(std::mem::take(&mut current));
            }
        }
        previous = Some(p.time);
        if let Some(v) = v.filter(|v| v.is_finite()) {
            current.push([x(p.time), y(v)]);
        }
    }
    if !current.is_empty() {
        segments.push(current);
    }
    for pts in segments {
        if pts.len() == 1 {
            let [cx, cy] = pts[0];
            shape = shape.rounded_rect([cx - 2.2, cy - 2.2, 4.4, 4.4], 2.2, color);
            continue;
        }
        let curve = trace_smooth(&pts);
        if let Some(base) = base {
            let mut area = Vec::with_capacity(curve.len() + 2);
            area.extend(curve.iter().copied());
            area.push([pts[pts.len() - 1][0], base]);
            area.push([pts[0][0], base]);
            shape = shape.fill_gradient(area, ShapeGradient::vertical(with_alpha(color, 0.28), with_alpha(color, 0.0)));
        }
        shape = shape.stroke(curve, width, color);
    }
    shape
}

fn active_metric(s: &AppState, has_gpu: bool) -> HistoryMetric {
    if s.history_metric == HistoryMetric::Gpu && !has_gpu {
        HistoryMetric::Cpu
    } else {
        s.history_metric
    }
}

/// The chart and its labels for a size (Go: `drawResourceHistory`).
fn chart(s: &AppState, data: &HistoryData, w: f32, h: f32, p: Palette) -> El {
    let m = active_metric(s, data.has_gpu);
    let (left, right, top, bottom) = chart_layout(w, h, scale_width(data, m));
    let (from, to) = (data.from_ms as f64 / 1000.0, data.to_ms as f64 / 1000.0);
    let span = (to - from).max(0.001);
    let x = move |t: f64| left + ((t - from) / span) as f32 * (right - left);
    let palette_key = p.cache_key();
    // Static horizontal quarter grid lines depend only on chart dimensions and palette,
    // so live 10 Hz samples and metric switches never rebuild dashed grid geometry.
    let grid = rune::memo("history-grid", (w.to_bits(), h.to_bits(), palette_key), || {
        let ch = (bottom - top).max(1.0);
        let mut shape = Shape::new().view_box(w, h);
        for f in [0.0f32, 0.25, 0.5, 0.75, 1.0] {
            let gy = (bottom - f * ch).round() + 0.5;
            if f == 0.0 {
                shape = shape.line([left, gy], [right, gy], 1.0, LineCap::Butt, p.border);
            } else {
                shape = dashed(shape, [left, gy], [right, gy], p.border);
            }
        }
        canvas(shape).size(w, h)
    });
    // Scrubbing changes the cursor and tooltip, never the underlying series.
    let version = (s.hist.chart_revision, m as u8, w.to_bits(), h.to_bits(), palette_key);
    let background = rune::memo("history-plot", version, || {
        let points = &data.points;
        let max = metric_max(m, points);
        let ch = (bottom - top).max(1.0);
        let y = move |v: f64| bottom - (v / max).clamp(0.0, 1.0) as f32 * ch;
        let gap = history_gap(points);
        let mut shape = Shape::new().view_box(w, h);
        let mut labels: Vec<El> = Vec::new();
        let label = |t: String, lx: f32, ly: f32, c: Color| text(t).font(fs_medium(10.0)).color(c).absolute(lx, ly);

        // Breaks in the recording.
        for pair in points.windows(2) {
            if pair[1].time - pair[0].time > gap {
                let gx = x(pair[1].time);
                shape = dashed(shape, [gx, top], [gx, bottom], p.border);
            }
        }
        // Quarter line labels on the right.
        for f in [0.25f32, 0.5, 0.75, 1.0] {
            let gy = (bottom - f * ch).round() + 0.5;
            labels.push(label(scale_label(m, max * f as f64), right + 8.0, gy - 7.0, p.text_faint));
        }
        // About twelve points' worth of time is averaged, so the curve looks alike at every range.
        let radius = (span / (right - left).max(1.0) as f64 * 12.0).max(2.0);
        shape = draw_series(shape, points, |pt| metric_value(m, pt), radius, gap, &x, &y, p.chart1, 1.8, Some(bottom));
        if matches!(m, HistoryMetric::Disk | HistoryMetric::Network) {
            shape = draw_series(shape, points, |pt| if m == HistoryMetric::Disk { super::history_state::disk_present(pt).then_some(pt.disk_write) } else { Some(pt.tx) }, radius, gap, &x, &y, p.chart2, 1.5, None);
            let mut kx = left + 8.0;
            for (name, color) in if m == HistoryMetric::Disk {
                [("Read", p.chart1), ("Write", p.chart2)]
            } else {
                [("Download", p.chart1), ("Upload", p.chart2)]
            } {
                shape = shape.rect([kx, top + 6.0, 10.0, 2.5], color);
                labels.push(text(name).font(fs_medium(10.5)).color(p.text_muted).absolute(kx + 15.0, top + 1.0));
                kx += 15.0 + name.len() as f32 * 6.0 + 16.0;
            }
        }
        // Alerts stay visible even when their series is flat.
        for e in &data.events {
            if e.time < from || e.time > to {
                continue;
            }
            let ex = x(e.time);
            let color = match e.severity.as_str() {
                "warning" => p.warning_fg,
                "notice" => p.accent,
                _ => p.text_faint,
            };
            shape = shape.fill(vec![[ex, 5.0], [ex + 3.5, 9.0], [ex, 13.0], [ex - 3.5, 9.0]], color);
        }
        // Time labels that do not overlap.
        let mut last_right = f32::NEG_INFINITY;
        for (t, name) in history_ticks(data.from_ms, data.to_ms, right - left) {
            let tx = x(t as f64 / 1000.0);
            let tw = name.chars().count() as f32 * 5.6;
            let lx = (tx - tw / 2.0).min(right - tw).max(left);
            if lx < last_right + 12.0 {
                continue;
            }
            shape = shape.line([tx.round() + 0.5, bottom], [tx.round() + 0.5, bottom + 4.0], 1.0, LineCap::Butt, p.border);
            labels.push(label(name, lx, h - 19.0, p.text_faint));
            last_right = lx + tw;
        }
        let mut layer = el().size(w, h).child(canvas(shape).size(w, h));
        for l in labels {
            layer = layer.child(l);
        }
        layer
    });
    let mut layer = el().size(w, h).child(grid).child(background.absolute(0.0, 0.0));
    let mut shape = Shape::new().view_box(w, h);
    if let Some(sel) = &s.hist.selected_event {
        let sx = x(sel.time) + 0.5;
        shape = shape.line([sx, top], [sx, bottom], 1.5, LineCap::Butt, p.warning_fg);
    }
    // The pinned time, whose processes are shown, and the time under the pointer.
    let pinned = s.hist.cursor.filter(|c| s.hist.pinned && *c >= data.from_ms && *c <= data.to_ms);
    if let Some(c) = pinned {
        let cx = x(c as f64 / 1000.0) + 0.5;
        shape = shape.line([cx, top], [cx, bottom], 2.0, LineCap::Butt, p.accent);
    }
    if let Some(c) = shown_time(s).filter(|c| *c >= data.from_ms && *c <= data.to_ms && Some(*c) != pinned) {
        let cx = x(c as f64 / 1000.0) + 0.5;
        shape = shape.line([cx, top], [cx, bottom], 1.0, LineCap::Butt, p.text_faint);
    }
    if let Some(d) = s.hist.drag.filter(|d| d.moved) {
        let a = x(d.start_ms.min(d.current_ms) as f64 / 1000.0);
        let b = x(d.start_ms.max(d.current_ms) as f64 / 1000.0);
        let rw = (b - a).max(1.0);
        shape = shape.rect([a, top, rw, bottom - top], with_alpha(p.accent, 0.14));
        shape = shape
            .line([a + 0.5, top], [a + 0.5, bottom], 1.0, LineCap::Butt, p.accent)
            .line([a + rw - 0.5, top], [a + rw - 0.5, bottom], 1.0, LineCap::Butt, p.accent)
            .line([a, top + 0.5], [a + rw, top + 0.5], 1.0, LineCap::Butt, p.accent)
            .line([a, bottom - 0.5], [a + rw, bottom - 0.5], 1.0, LineCap::Butt, p.accent);
    }
    layer = layer.child(canvas(shape).size(w, h).absolute(0.0, 0.0));
    // The tip above the chart while hovering; at the pinned time once the pointer leaves.
    let dragging = s.hist.drag.is_some_and(|d| d.moved);
    let tip_at = match (s.hist.hover, pinned) {
        (Some(t), _) => Some((t, s.hist.hover_x, false)),
        (None, Some(c)) => Some((c, x(c as f64 / 1000.0), true)),
        (None, None) => None,
    };
    if let Some((t, at, at_pin)) = tip_at.filter(|_| !dragging) {
        let tip = if at_pin { format!("{} · Pinned, click it again to let go", readout(data, t)) } else { readout(data, t) };
        let est = (tip.chars().count() as f32 * 5.5 + 22.0).min(w - 8.0);
        let tx = at.clamp(90.0, (w - 90.0).max(90.0));
        let lx = (tx - est / 2.0).clamp(4.0, (w - est - 4.0).max(4.0));
        layer = layer.child(
            row()
                .key("history-tip")
                .absolute(lx, 34.0)
                .w(est)
                .px(10.0)
                .py(6.0)
                .radius(6.0)
                .fill(p.surface_overlay)
                .border(1.0, p.border_strong)
                .child(text(tip).font(fs(11.5)).color(p.text).w_full().wrap()),
        );
    }
    layer
}

fn on_chart_drag(s: &mut AppState, d: &mut Drag) {
    let Some(data) = s.hist.data.as_ref().filter(|d| !d.points.is_empty()) else { return };
    let t = time_at(data, d.x, d.w, d.h);
    // How far a few points are in time: a click that close to the pinned time lets go of it.
    let near = (time_at(data, d.x + 6.0, d.w, d.h) - t).abs().max((time_at(data, d.x - 6.0, d.w, d.h) - t).abs());
    match d.phase {
        Phase::Down => {
            s.hist.drag = Some(crate::ui::history_state::ChartDrag { start_ms: t, current_ms: t, start_x: d.x, moved: false });
            s.hist.hover = Some(t);
            s.hist.hover_x = d.x;
        }
        Phase::Move => {
            s.hist.hover = Some(t);
            s.hist.hover_x = d.x;
            let pinned = s.hist.pinned;
            let Some(drag) = s.hist.drag.as_mut() else { return };
            drag.current_ms = t;
            drag.moved = drag.moved || (d.x - drag.start_x).abs() > 5.0;
            if !drag.moved && !pinned {
                s.inspect_history_time(t);
            }
        }
        Phase::Up => {
            let Some(drag) = s.hist.drag.take() else { return };
            s.hist.hover = None;
            if d.cancelled() {
                return;
            }
            if drag.moved && (drag.start_ms - t).abs() >= 1000 {
                s.zoom_history(drag.start_ms, t);
            } else {
                s.click_history_time(t, near);
            }
        }
    }
}

fn chart_area(s: &AppState, p: Palette) -> El {
    let (w, h) = if s.hist.chart_size.0 > 40.0 { s.hist.chart_size } else { CHART_FALLBACK };
    let base = el()
        .key("history-chart")
        .role("img")
        .label("History of the chosen metric. Use the left and right arrow keys to inspect samples.")
        .focusable(true)
        .w_full()
        .grow(1.0)
        .min_h(150.0)
        .on_layout(|s: &mut AppState, r| {
            let size = (r[2].round(), r[3].round());
            if size != s.hist.chart_size {
                let wider = (size.0 - s.hist.chart_size.0).abs() > 80.0;
                s.hist.chart_size = size;
                // More points fit a wider chart.
                if wider && s.hist.data.is_some() {
                    s.load_history();
                }
            }
        });
    let has_points = s.hist.data.as_ref().is_some_and(|d| !d.points.is_empty());
    let Some(data) = s.hist.data.as_ref().filter(|_| has_points) else {
        let (title, detail) = match (&s.hist.data, &s.hist.error) {
            (None, Some(e)) => ("Could not load history", e.clone()),
            (None, None) => ("Loading history…", String::new()),
            (Some(d), _) => ("No samples in this range", if d.oldest > 0.0 { "Try another range.".into() } else { "Recorded while monitoring runs.".into() }),
        };
        return base.child(empty_state("history-empty", title, &detail, p).absolute(0.0, 0.0).w(w).h(h));
    };
    base.cursor(Cursor::Crosshair)
        .child(chart(s, data, w, h, p))
        .on_drag(|s: &mut AppState, d: &mut Drag, _: &mut Tx| on_chart_drag(s, d))
        .on_pointer_move_local(|s: &mut AppState, e, _| {
            if s.hist.drag.is_some() || e.pressing {
                return;
            }
            let Some(data) = s.hist.data.as_ref().filter(|d| !d.points.is_empty()) else { return };
            let t = time_at(data, e.x, e.w, e.h);
            s.hist.hover = Some(t);
            s.hist.hover_x = e.x;
            // A pinned time stays put while the pointer moves.
            if !s.hist.pinned {
                s.inspect_history_time(t);
            }
        })
        .on_hover_change(|s: &mut AppState, inside, _| {
            if !inside && s.hist.drag.is_none() {
                s.hist.hover = None;
            }
        })
        .on_key(|s: &mut AppState, ev: &rune::KeyEvent, _| match ev.key {
            Key::Left | Key::Right | Key::Home | Key::End => s.step_history(&ev.key),
            _ => false,
        })
}

fn process_rows(stamp: i64, version: u64, processes: &Arc<Vec<HistProcess>>, p: Palette) -> El {
    let rows = Arc::clone(processes);
    let keys = Arc::clone(&rows);
    let _ = p;
    col().key("history-processes").w_full().growth(GrowthSpec::default()).virtual_rows_version(version).virtual_overscan(0.5, 0.2).virtual_rows(
        rows.len(),
        58.0,
        move |_: &AppState, i| Cow::Owned(format!("hp{}:{}:{}", stamp, keys[i].pid, keys[i].start)),
        move |s: &AppState, i| {
            let p = s.current_palette();
            let pr = &rows[i];
            let name = if pr.name.is_empty() { "Unknown process".to_string() } else { process_line(&pr.name) };
            let mut item = col()
                .w_full()
                .gap(3.0)
                .py(9.0)
                .help(if pr.cmd.is_empty() { name.clone() } else { pr.cmd.clone() })
                .child(
                    row()
                        .w_full()
                        .gap(10.0)
                        .child(text(name).font(fs_bold(13.0)).color(p.text).grow(1.0).min_w(0.0).truncate())
                        .child(text(format!("{:.1}%", pr.cpu)).font(fs(13.0)).color(p.text)),
                )
                .child(text(process_meta(pr)).font(fs(11.5)).color(p.text_muted).w_full().wrap());
            if !pr.cmd.is_empty() {
                item = item.child(text(process_line(&pr.cmd)).font(fs(11.0)).color(p.text_faint).w_full().truncate());
            }
            col().w_full().child(item).child(h_div(p.border))
        },
    )
}

fn processes_panel(s: &AppState, p: Palette) -> El {
    let hint = |t: &str| text(t.to_string()).font(fs(11.5)).color(p.text_faint).w_full().wrap();
    let mut body = col().w_full().px(14.0).py(12.0).gap(8.0);
    // Each snapshot gets its own scroll viewport, so another time starts at the top of its list
    // instead of where the last list was scrolled to.
    let scroll_key = match &s.hist.processes {
        ProcessPanel::Snapshot { time_ms, .. } => format!("history-process-scroll-{time_ms}"),
        _ => "history-process-scroll".to_string(),
    };
    match &s.hist.processes {
        ProcessPanel::Hint => body = body.child(hint(PROCESS_HINT).key("history-process-time")),
        ProcessPanel::Loading => body = body.child(hint("Finding the nearest process snapshot…").key("history-process-time")),
        ProcessPanel::Missing => {
            body = body
                .child(hint("No process snapshot within 30 seconds of this time.").key("history-process-time"))
                .child(hint("Hover over a recorded sample to find its nearest snapshot."))
        }
        ProcessPanel::Snapshot { time_ms, version, processes } => {
            let pin = if s.hist.pinned { " · pinned" } else { "" };
            body = body.child(hint(&format!("Nearest snapshot: {}{pin}", date_time_label(*time_ms))).key("history-process-time"));
            if processes.is_empty() {
                body = body.child(hint("The snapshot contains no process details."));
            } else {
                body = body.child(process_rows(*time_ms, *version, processes, p));
            }
        }
    }
    col()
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
        .child(body.key(scroll_key).scroll(ScrollSpec::default()).grow(1.0).min_h(0.0))
}

pub fn view_history(s: &AppState, p: Palette, width: f32) -> El {
    if s.workflow.visible {
        return super::workflow::view(s, p);
    }
    let machine = s.shown_history_machine();
    let machine_label = if machine == "local" { "This computer".into() } else { format!("SSH · {machine}") };
    let monitoring = s.monitored_machines().iter().any(|key| *key == machine);
    let source = col().gap(2.0)
        .child(text(if monitoring { "History source · Monitoring" } else { "History source · Not monitoring" })
            .font(fs_medium(11.5)).color(p.text_muted))
        .child(picker_button("hist-machine", "History source computer", machine_label, 228.0, p)
            .on_press_tx(|s: &mut AppState, tx: &mut Tx| open_machine_menu(s, tx, "hist-machine")));
    let refresh = refresh_button("hist-refresh", p).on_press(|s: &mut AppState| s.load_history());
    let clear = row()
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
        .on_press(|s: &mut AppState| s.ask_clear_history())
        .child(svg_icon(ICON_TRASH, 15.0, p.error_fg))
        .child(text("Clear").font(fs_medium(12.0)).color(p.error_fg));
    let head = row()
        .w_full()
        .px(16.0)
        .pt(14.0)
        .pb(12.0)
        .gap(8.0)
        .center_y()
        .flex_wrap()
        .child(header("History", p))
        .child(super::workflow::entry(s, p))
        .child(source)
        .child(refresh)
        .child(clear);

    // Metric tabs with the values under the pointer, or the latest.
    let data = s.hist.data.as_ref();
    let has_gpu = data.is_some_and(|d| d.has_gpu);
    let shown_point = data.and_then(|d| {
        let i = match shown_time(s) {
            Some(t) => crate::ui::history_state::nearest_point(&d.points, t),
            None => d.points.len().checked_sub(1),
        };
        i.map(|i| &d.points[i])
    });
    let shown_metric = active_metric(s, has_gpu);
    let mut metric_row = row().key("history-metrics").gap(4.0).center_y().flex_wrap();
    for (lbl, m) in [
        ("CPU", HistoryMetric::Cpu),
        ("Memory", HistoryMetric::Memory),
        ("GPU", HistoryMetric::Gpu),
        ("Network", HistoryMetric::Network),
        ("Disk", HistoryMetric::Disk),
    ] {
        if m == HistoryMetric::Gpu && !has_gpu {
            continue;
        }
        let on = shown_metric == m;
        let value = shown_point.map(|pt| metric_label(m, pt)).unwrap_or_else(|| "–".into());
        metric_row = metric_row.child(
            row()
                .key(format!("hm-{lbl}"))
                .role("button")
                .label(lbl)
                .checked(on)
                .focusable(true)
                .h(28.0)
                .px(if width < 950.0 { 6.0 } else { 12.0 })
                .gap(6.0)
                .center_y()
                .radius(7.0)
                .fill(if on { p.accent_surface } else { Color::TRANSPARENT })
                .hover(if on { p.accent_surface } else { p.surface_raised })
                .on_press(move |s: &mut AppState| s.set_history_metric(m))
                .child(text(lbl).font(fs_bold(12.5)).color(if on { p.accent_text } else { p.text_muted }))
                .child(text(value).font(fs_medium(11.0)).color(if on { with_alpha(p.accent_text, 0.85) } else { p.text_faint })),
        );
    }
    let mut range_row = row().key("history-ranges").gap(2.0).padding(2.0).radius(7.0).fill(p.surface_raised).border(1.0, p.border);
    for (lbl, secs, title) in RANGES {
        let on = s.hist.custom.is_none() && s.history_range_secs == secs;
        range_row = range_row.child(
            row()
                .key(format!("hr-{lbl}"))
                .role("button")
                .label(title)
                .help(title)
                .checked(on)
                .focusable(true)
                .h(22.0)
                .px(9.0)
                .center_y()
                .radius(4.0)
                .fill(if on { p.surface_overlay } else { Color::TRANSPARENT })
                .border(1.0, if on { p.border_strong } else { Color::TRANSPARENT })
                .on_press(move |s: &mut AppState| s.set_history_range(secs))
                .child(text(lbl).font(if on { fs_bold(12.0) } else { fs_medium(12.0) }).color(if on { p.text } else { p.text_muted })),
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

    let readout_line = match (data, s.hist.drag.filter(|d| d.moved), shown_time(s)) {
        (Some(_), Some(d), _) => {
            format!("Zoom from {} to {}", time_label(d.start_ms.min(d.current_ms)), time_label(d.start_ms.max(d.current_ms)))
        }
        (Some(d), None, Some(t)) if !d.points.is_empty() => readout(d, t),
        _ => "Drag to zoom".to_string(),
    };
    let coverage = match (data, &s.hist.error) {
        (_, Some(_)) => "Could not load history".to_string(),
        (None, None) => "Loading history…".to_string(),
        (Some(d), None) => coverage_text(d, s.hist.custom.is_some(), s.history_range_secs),
    };
    let foot = row()
        .w_full()
        .h(35.0)
        .px(14.0)
        .gap(16.0)
        .center_y()
        .child(row().grow(1.0).min_w(0.0).child(text(readout_line).key("history-readout").font(fs(11.5)).color(p.text_muted).truncate()))
        .child(text(coverage.clone()).key("history-coverage").font(fs(11.5)).color(p.text_muted)
            .max_w((width - 475.0).max(140.0)).truncate().help(coverage));

    let mut chart_panel = col()
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .radius(9.0)
        .fill(p.surface)
        .border(1.0, p.border)
        .clip_rounded(9.0)
        .child(panel_head)
        .child(h_div(p.border))
        .child(chart_area(s, p))
        .child(h_div(p.border))
        .child(foot);
    if data.is_some_and(|d| !d.points.is_empty()) && !has_gpu {
        let notice = "No GPU readings in this range";
        let message = s.live_gpu_note(&machine).map_or_else(|| notice.into(), |note| format!("{notice} · Live monitor reports {note}"));
        chart_panel = chart_panel.child(text(message.clone()).key("history-gpu-unavailable")
            .font(fs(11.5)).color(p.text_faint).px(14.0).pb(8.0).truncate().help(message));
    }

    let processes = processes_panel(s, p).w((width * 0.29).clamp(205.0, 310.0));
    let grid = row().w_full().grow(1.0).min_h(0.0).px(16.0).pb(16.0).gap(12.0).child(chart_panel).child(processes);

    let mut view = col().grow(1.0).h_full().min_h(0.0).min_w(0.0).fill(p.canvas).child(head);
    if let Some(n) = storage_notice("history-storage", &s.hist.storage_warning, p) {
        view = view.child(row().w_full().px(16.0).pb(10.0).child(n));
    }
    view.child(grid).on_mount(|s: &mut AppState, _| s.on_tab_shown(ViewTab::History))
}

// ---- Events ----

fn check(key: &str, label: &str, on: bool, p: Palette) -> El {
    let mut b = el().size(14.0, 14.0).radius(3.0).center().border(1.0, if on { p.accent } else { p.border_strong });
    if on {
        b = b.fill(p.accent).child(icons::check(11.0, p.accent_fg));
    }
    row()
        .key(key.to_string())
        .role("checkbox")
        .label(label)
        .checked(on)
        .focusable(true)
        .h(24.0)
        .px(4.0)
        .gap(6.0)
        .center_y()
        .radius(5.0)
        .hover(p.hover)
        .child(b)
        .child(text(label).font(fs(12.0)).color(p.text))
}

fn severity_color(sev: EventSeverity, p: Palette) -> Color {
    match sev {
        EventSeverity::Warning => p.warning_fg,
        EventSeverity::Notice => p.accent_text,
        EventSeverity::Info => p.text_muted,
    }
}

fn event_row(e: &SystemEvent, p: Palette) -> El {
    let label = if e.type_name.is_empty() || e.kind != crate::backend::history::EventKind::ProcessEvent { e.kind.label().to_string() } else { e.type_name.clone() };
    let when = col()
        .w(150.0)
        .gap(2.0)
        .help(date_time_label(e.timestamp_ms))
        .child(text(event_when(e.timestamp_ms)).font(fs_medium(12.0)).color(p.text))
        .child(text(label).font(fs(11.5)).color(p.text_muted));
    // Routine events carry no severity; the others say it in plain words beside the title.
    let mut title = row().w_full().gap(8.0).child(text(e.title.clone()).font(fs_medium(12.5)).color(p.text).grow(1.0).min_w(0.0).wrap());
    if e.severity != EventSeverity::Info {
        title = title.child(text(severity_label(Some(e.severity))).font(fs_medium(11.5)).color(severity_color(e.severity, p)));
    }
    let mut body = col().grow(1.0).min_w(0.0).gap(3.0).child(title);
    if e.shows_message() && e.kind == crate::backend::history::EventKind::ProcessNew {
        body = body.help(e.detail.clone());
    } else if e.shows_message() {
        body = body.child(text(e.detail.clone()).font(fs(12.0)).color(p.text_muted).w_full().wrap());
    }
    let details = if e.process.is_none() && e.shows_message() { String::new() } else { e.details() };
    let cmd = e.process.as_ref().map(|p| p.cmd.clone()).unwrap_or_default();
    if !details.is_empty() || !cmd.is_empty() {
        let mut meta = row().w_full().gap(10.0);
        if !details.is_empty() {
            meta = meta.child(text(details.clone()).font(fs(11.5)).color(p.text_muted).shrink().truncate().help(details));
        }
        if !cmd.is_empty() {
            meta = meta.child(text(process_line(&cmd)).font(fs(11.5)).color(p.text_faint).grow(1.0).min_w(0.0).truncate().help(cmd));
        }
        body = body.child(meta);
    }
    let accent = match e.severity {
        EventSeverity::Warning => p.warning_fg,
        EventSeverity::Notice => p.accent,
        EventSeverity::Info => Color::TRANSPARENT,
    };
    let ev = e.clone();
    row()
        .key(format!("event-{}", e.id))
        .role("button")
        .label(format!("{}, {}", e.title, date_time_label(e.timestamp_ms)))
        .focusable(true)
        .w_full()
        .pl(12.0)
        .pr(14.0)
        .py(10.0)
        .gap(14.0)
        .hover(p.hover)
        .on_press(move |s: &mut AppState| s.inspect_event(&ev))
        .child(el().w(3.0).h(34.0).radius(1.5).fill(accent))
        .child(when)
        .child(body)
}

fn open_type_menu(s: &mut AppState, tx: &mut Tx) {
    let current = EVENT_TYPES.iter().find(|(_, f)| *f == s.hist.event_type).map(|(k, _)| *k).unwrap_or("all");
    let options: Vec<(String, String)> = EVENT_TYPES.iter().map(|(k, f)| (k.to_string(), event_type_label(*f).to_string())).collect();
    tx.popup_menu(PopupMenu::picker(options, current), "event-type", |s: &mut AppState, picked, _| {
        if let Some(f) = picked.and_then(|k| EVENT_TYPES.iter().find(|(key, _)| *key == k)).map(|(_, f)| *f) {
            s.hist.event_type = f;
            s.refilter_events();
        }
    });
}

const SEVERITIES: [(&str, Option<EventSeverity>); 4] =
    [("", None), ("warning", Some(EventSeverity::Warning)), ("notice", Some(EventSeverity::Notice)), ("info", Some(EventSeverity::Info))];

fn open_severity_menu(s: &mut AppState, tx: &mut Tx) {
    let current = SEVERITIES.iter().find(|(_, v)| *v == s.event_filter_severity).map(|(k, _)| *k).unwrap_or("");
    let options: Vec<(String, String)> = SEVERITIES.iter().map(|(k, v)| (k.to_string(), severity_label(*v).to_string())).collect();
    tx.popup_menu(PopupMenu::picker(options, current), "event-severity", |s: &mut AppState, picked, _| {
        if let Some(v) = picked.and_then(|k| SEVERITIES.iter().find(|(key, _)| *key == k)).map(|(_, v)| *v) {
            s.event_filter_severity = v;
            s.refilter_events();
        }
    });
}

/// "12 events", or "3 of 12 events" when filtered (Go: `#eventCount`).
pub fn event_count_text(s: &AppState) -> String {
    match &s.hist.events {
        None if s.hist.events_loading => "Loading events…".into(),
        None if !s.hist.events_warning.is_empty() => "Could not load events".into(),
        None => String::new(),
        Some(pg) if pg.matching == pg.total => format!("{} events", format_count(pg.matching)),
        Some(pg) => format!("{} of {} events", format_count(pg.matching), format_count(pg.total)),
    }
}

pub fn view_events(s: &AppState, p: Palette) -> El {
    let refresh = refresh_button("events-refresh", p).on_press(|s: &mut AppState| {
        s.load_machine_list();
        s.load_events();
    });
    let head = row()
        .w_full()
        .px(16.0)
        .pt(14.0)
        .pb(12.0)
        .gap(8.0)
        .center_y()
        .flex_wrap()
        .child(header("Events", p))
        .child(machine_picker(s, "events-machine", "Computer whose events are shown", p))
        .child(refresh);

    let search = row()
        .w(260.0)
        .h(28.0)
        .px(8.0)
        .gap(7.0)
        .center_y()
        .radius(6.0)
        .fill(p.input_bg)
        .border(1.0, p.input)
        .child(icons::search(14.0, p.text_faint))
        .child(
            text_input(&s.hist.event_search, fs(12.0))
                .key("event-search")
                .label("Search events")
                .single_line()
                .w_full()
                .placeholder("Search events", p.text_faint)
                .color(p.text)
                .on_edit(|s: &mut AppState| &mut s.hist.event_search)
                .on_input_change(|s: &mut AppState, _| s.refilter_events()),
        );
    let type_box = picker_button("event-type", "Event type", event_type_label(s.hist.event_type).to_string(), 170.0, p).on_press_tx(open_type_menu);
    let sev_box = picker_button("event-severity", "Event severity", severity_label(s.event_filter_severity).to_string(), 120.0, p).on_press_tx(open_severity_menu);
    let toolbar = row()
        .w_full()
        .px(14.0)
        .py(9.0)
        .gap(8.0)
        .center_y()
        .flex_wrap()
        .child(search)
        .child(type_box)
        .child(sev_box)
        .child(text(event_count_text(s)).key("event-count").font(fs(12.0)).color(p.text_muted));
    let st = &s.settings;
    let prefs = row()
        .key("alert-preferences")
        .w_full()
        .px(14.0)
        .pb(9.0)
        .gap(8.0)
        .center_y()
        .help("Events are recorded even when pop-ups are off")
        .child(text("Pop-ups").font(fs_medium(12.0)).color(p.text_muted))
        .child(check("alert-first-run", "First run", st.alert_first_run, p).on_press(|s: &mut AppState| {
            let on = !s.settings.alert_first_run;
            s.set_popup_pref("first_run", on)
        }))
        .child(check("alert-unsigned", "Unsigned", st.alert_unsigned, p).on_press(|s: &mut AppState| {
            let on = !s.settings.alert_unsigned;
            s.set_popup_pref("unsigned", on)
        }))
        .child(check("alert-resource", "High use", st.alert_resource, p).on_press(|s: &mut AppState| {
            let on = !s.settings.alert_resource;
            s.set_popup_pref("resource", on)
        }));

    let list: El = match &s.hist.events {
        None if s.hist.events_loading => empty_state("event-empty", "Loading events…", "", p),
        None => empty_state("event-empty", "No events yet", "Recorded while monitoring runs.", p),
        Some(pg) if pg.events.is_empty() => {
            if pg.total > 0 {
                empty_state("event-empty", "No matching events", "Try other filters.", p)
            } else {
                empty_state("event-empty", "No events yet", "Recorded while monitoring runs.", p)
            }
        }
        Some(pg) => {
            let rows = Arc::clone(&pg.events);
            let keys = Arc::clone(&rows);
            let rest = pg.matching.saturating_sub(pg.events.len());
            let version = pg.version;
            let mut c = col().w_full().child(
                col().key("event-list").w_full().growth(GrowthSpec::default()).virtual_rows_version(version).virtual_overscan(0.5, 0.2).virtual_rows(
                    rows.len(),
                    64.0,
                    move |_: &AppState, i| Cow::Owned(format!("{}:{}", keys[i].id, keys[i].timestamp_ms)),
                    move |s: &AppState, i| {
                        let p = s.current_palette();
                        col().w_full().child(event_row(&rows[i], p)).child(h_div(p.border))
                    },
                ),
            );
            if rest > 0 {
                let label = format!("Show {} more · {} not shown", format_count(rest.min(EVENT_PAGE)), format_count(rest));
                c = c.child(
                    row().w_full().py(10.0).center().child(
                        row()
                            .key("event-more")
                            .role("button")
                            .label(label.clone())
                            .focusable(true)
                            .h(26.0)
                            .px(10.0)
                            .center_y()
                            .radius(6.0)
                            .hover(p.hover)
                            .on_press(|s: &mut AppState| s.show_more_events())
                            .child(text(label).font(fs_medium(12.0)).color(p.text)),
                    ),
                );
            }
            c.scroll(ScrollSpec::default()).grow(1.0).min_h(0.0)
        }
    };

    let panel = col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .radius(9.0)
        .fill(p.surface)
        .border(1.0, p.border)
        .clip_rounded(9.0)
        .child(toolbar)
        .child(prefs)
        .child(h_div(p.border))
        .child(list);

    let mut view = col().grow(1.0).h_full().min_h(0.0).min_w(0.0).fill(p.canvas).child(head);
    if let Some(n) = storage_notice("events-storage", &s.hist.events_warning, p) {
        view = view.child(row().w_full().px(16.0).pb(10.0).child(n));
    }
    view.child(col().w_full().grow(1.0).min_h(0.0).px(16.0).pb(16.0).child(panel)).on_mount(|s: &mut AppState, _| s.on_tab_shown(ViewTab::Events))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data() -> HistoryData {
        let points = (0..10).map(|i| Point { time: 1000.0 + i as f64 * 10.0, cpu: 10.0 * i as f64, memory: 50.0, ..Default::default() }).collect();
        HistoryData { from_ms: 1_000_000, to_ms: 1_090_000, points, oldest: 1000.0, ..Default::default() }
    }

    #[test]
    fn pointer_maps_across_the_plot() {
        let d = data();
        let (w, h) = (800.0, 360.0);
        let (left, right, _, _) = chart_layout(w, h, 62.0);
        assert_eq!(time_at(&d, left, w, h), d.from_ms);
        assert_eq!(time_at(&d, right, w, h), d.to_ms);
        assert_eq!(time_at(&d, -50.0, w, h), d.from_ms);
        let mid = time_at(&d, (left + right) / 2.0, w, h);
        assert!((mid - 1_045_000).abs() <= 1, "{mid}");
    }

    #[test]
    fn readout_adds_nearby_alerts() {
        let mut d = data();
        d.events.push(crate::backend::history::StoredEvent { time: 1040.0, title: "High CPU use".into(), ..Default::default() });
        let r = readout(&d, 1_040_000);
        assert!(r.contains("CPU 40%") && r.ends_with(" · High CPU use"), "{r}");
        assert!(!readout(&d, 1_000_000).contains("High CPU use"));
    }

    #[test]
    fn gpu_tab_and_live_note_follow_the_history_source_and_range() {
        use crate::backend::history::HistorySample;
        use crate::backend::monitor::{MonitorHello, MonitorSample};
        use crate::ui::state::MachineTab;

        let remote = "user@server:22";
        let note = "No supported GPU found.";
        let now = chrono::Utc::now().timestamp_millis();
        let mut s = AppState::default();
        s.active_tab = ViewTab::History;
        s.history_range_secs = 3600;
        s.history_metric = HistoryMetric::Gpu;
        s.remote.mon.machine = remote.into();
        s.show_demo_sample(MachineTab::Remote, MonitorSample { gpu_note: note.into(), ..Default::default() }, MonitorHello::default(), remote);
        s.history.record_sample(remote, HistorySample {
            point: Point { time: (now - 10_000) as f64 / 1000.0, cpu: 27.0, ..Default::default() },
            ..Default::default()
        });
        s.history.record_sample("local", HistorySample {
            point: Point { time: (now - 600_000) as f64 / 1000.0, gpu: Some(0.0), ..Default::default() },
            ..Default::default()
        });
        s.select_history_machine(remote);

        let mut rt = rune::Runtime::new(s, crate::ui::view, (1200.0, 750.0), rune::Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.016);
        assert_eq!(rt.state.machine_tab, MachineTab::Local);
        assert_eq!(rt.state.history_metric, HistoryMetric::Cpu);
        assert!(rt.find("hm-GPU").is_none());
        assert!(rt.find("history-gpu-unavailable").is_some());
        let remote_texts: Vec<_> = rt.elements().into_iter().filter_map(|e| e.text).collect();
        assert!(remote_texts.iter().any(|text| text.contains(remote)));
        assert!(remote_texts.iter().any(|text| text.contains(note)));
        assert!(!readout(rt.state.hist.data.as_ref().unwrap(), now).contains("GPU"));

        rt.update(|s, _| s.select_history_machine("local"));
        rt.frame(0.016);
        assert!(rt.find("hm-GPU").is_some(), "an idle GPU supplies a known reading");
        assert!(rt.find("history-gpu-unavailable").is_none());
        assert!(readout(rt.state.hist.data.as_ref().unwrap(), now).contains("GPU 0%"));

        rt.update(|s, _| {
            s.history_metric = HistoryMetric::Gpu;
            s.set_history_range(300);
        });
        rt.frame(0.016);
        assert_eq!(rt.state.history_metric, HistoryMetric::Cpu);
        assert!(rt.find("hm-GPU").is_none());
        assert!(rt.state.live_gpu_note("local").is_none());
    }

    #[test]
    fn event_counts_read_as_in_the_original() {
        let mut s = AppState::default();
        assert_eq!(event_count_text(&s), "");
        s.hist.events = Some(crate::ui::history_state::EventPage { matching: 12, total: 12, ..Default::default() });
        assert_eq!(event_count_text(&s), "12 events");
        s.hist.events = Some(crate::ui::history_state::EventPage { matching: 3, total: 12, ..Default::default() });
        assert_eq!(event_count_text(&s), "3 of 12 events");
    }
}
