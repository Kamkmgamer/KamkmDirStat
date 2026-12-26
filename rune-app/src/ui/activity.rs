//! The Activity tab, as the original's `#activity` view (`ui/monitor.js` and `ui/layout.js`):
//! the machine's name, privilege and uptime, the notice bar, then the sections in a grid of 12
//! columns: four tiles with the last minute drawn as a line (CPU, memory, GPU, network), the
//! processor with a graph per logical processor (or a heat map past 32), memory with standby
//! or cache and the commit charge, each GPU, each network interface, and the processes.
//! In edit mode (the layout button) sections are dragged to move, resized from any edge or
//! corner, hidden and shown again; see `activity_layout` for how the others adjust.

use crate::backend::monitor::{MonitorHistoryRing, MonitorSample, SPARK_LEN, SPARK_WINDOW_MS, gpu_average};
use crate::format::{format_bytes, format_count, format_duration, format_rate, process_line};
use crate::theme::{Palette, with_alpha};
use crate::ui::activity_layout::{
    self as dl, DASH_GAP, DASH_MAX_ROWS, DASH_ROW, DashState, Engine, NARROW_WIDTH, Pos, Rect, Sizes, Sz,
};
use crate::ui::activity_state::{
    NoticeKind, can_end, can_free_cache, end_reason, on_windows, press_sort, privilege_info, privilege_of,
    sorted_process_indices,
};
use crate::ui::icons;
use crate::ui::state::{AppState, MachineTab, ProcSortCol};
use crate::ui::{fs, fs_bold, fs_medium, h_div};
use rune::{
    Color, Cursor, Drag, El, GrowthSpec, Key, LineCap, Phase, ScrollSpec, Shape, Tx, canvas, col, el, row,
    memo, text, text_input,
};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;

fn svg_icon(d: &'static str, size: f32, width: f32, color: Color) -> El {
    if (width - 1.5).abs() < f32::EPSILON {
        return icons::svg_stroke(d, size, color);
    }
    type CacheKey = (usize, usize, u32, [u32; 4]);
    thread_local! {
        static CACHE: std::cell::RefCell<std::collections::HashMap<CacheKey, Shape>> =
            std::cell::RefCell::new(std::collections::HashMap::new());
    }
    let key = (
        d.as_ptr() as usize,
        d.len(),
        width.to_bits(),
        [color.r.to_bits(), color.g.to_bits(), color.b.to_bits(), color.a.to_bits()],
    );
    let shape = CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(shape) = cache.get(&key) {
            return shape.clone();
        }
        if cache.len() >= 64 {
            cache.clear();
        }
        let shape = Shape::new().view_box(16.0, 16.0).stroke_svg(d, width, LineCap::Round, color);
        cache.insert(key, shape.clone());
        shape
    });
    canvas(shape).size(size, size)
}

const ICON_GRIP: &str = "M6 3.5h.01M10 3.5h.01M6 8h.01M10 8h.01M6 12.5h.01M10 12.5h.01";
const ICON_RESIZE: &str = "M13 7.5 7.5 13M13 11l-2 2";

fn pct0(v: f32) -> String {
    if v.is_finite() { format!("{}%", v.round() as i64) } else { "–".into() }
}

fn pct0_opt(v: Option<f32>) -> String {
    v.map(pct0).unwrap_or_else(|| "–".into())
}

// ---- Small pieces ----

fn timed_end(times: &VecDeque<i64>) -> Option<i64> {
    let end = *times.back()?;
    let first = *times.front()?;
    (end > 0 && first > 0).then_some(end)
}

// Anchor the first reading of each half second to the clock. Only the live
// endpoint moves within a bucket. Sliding or resizing the chart cannot regroup
// old samples, even when the sampling rate changes partway through a minute.
const TRACE_STEP_MS: i64 = 500;

fn trace_point_step(times: &VecDeque<i64>, i: usize, step_ms: i64) -> bool {
    i == 0 || i + 1 == times.len() || times[i] / step_ms != times[i - 1] / step_ms
}

fn trace_point(times: &VecDeque<i64>, i: usize) -> bool {
    trace_point_step(times, i, TRACE_STEP_MS)
}

/// Maps a series onto the last minute, clipping the oldest segment at the left edge.
#[cfg(test)]
fn spark_points(times: &VecDeque<i64>, vals: &VecDeque<f32>, w: f32, y: impl Fn(f32) -> f32) -> Vec<[f32; 2]> {
    spark_points_step(times, vals, w, TRACE_STEP_MS, y)
}

fn spark_points_step(
    times: &VecDeque<i64>,
    vals: &VecDeque<f32>,
    w: f32,
    step_ms: i64,
    y: impl Fn(f32) -> f32,
) -> Vec<[f32; 2]> {
    if vals.len() < 2 {
        return Vec::new();
    }
    let Some(end) = timed_end(times) else {
        let step = w / (SPARK_LEN - 1) as f32;
        let off = SPARK_LEN.saturating_sub(vals.len());
        return vals.iter().enumerate().map(|(i, &v)| [(off + i) as f32 * step, y(v)]).collect();
    };
    let start = end - SPARK_WINDOW_MS;
    let time_off = times.len().saturating_sub(vals.len());
    let x_at = |t: i64| (((t - start) as f64 / SPARK_WINDOW_MS as f64).clamp(0.0, 1.0) as f32) * w;
    let mut points = Vec::with_capacity(vals.len().min((SPARK_WINDOW_MS / step_ms) as usize + 3));
    let mut prev: Option<(i64, f32)> = None;
    for (i, &v) in vals.iter().enumerate() {
        let t = times[time_off + i];
        if t < start {
            prev = Some((t, v));
            continue;
        }
        if i > 0 && !trace_point_step(times, time_off + i, step_ms) {
            continue;
        }
        if points.is_empty()
            && let Some((pt, pv)) = prev
            && t > start
            && t > pt
            && t - pt <= 15_000
        {
            let f = ((start - pt) as f64 / (t - pt) as f64).clamp(0.0, 1.0) as f32;
            points.push([0.0, y(pv + (v - pv) * f)]);
        }
        points.push([x_at(t), y(v)]);
    }
    points
}

/// Resolves a hovered age (`0..=60_000` ms from the right edge) to `(times_index, x_px, age_ms)`.
fn hover_sample(times: &VecDeque<i64>, len: usize, age_ms: i64, w: f32) -> Option<(usize, f32, i64)> {
    if len == 0 {
        return None;
    }
    let age_ms = age_ms.clamp(0, SPARK_WINDOW_MS);
    let Some(end) = timed_end(times) else {
        let frac = 1.0 - age_ms as f32 / SPARK_WINDOW_MS as f32;
        let slot = (frac * (SPARK_LEN - 1) as f32).round() as usize;
        let off = SPARK_LEN.saturating_sub(len);
        if slot < off {
            return None;
        }
        let idx = (slot - off).min(len - 1);
        let hx = slot as f32 * w / (SPARK_LEN - 1) as f32;
        let age = ((SPARK_LEN - 1 - slot) as i64) * 1000;
        return Some((idx, hx, age));
    };
    let start = end - SPARK_WINDOW_MS;
    let off = times.len().saturating_sub(len);
    let mut visible = (off..times.len()).filter(|&i| times[i] >= start && (i == off || trace_point(times, i)));
    let first_visible = visible.next()?;
    let target = end - age_ms;
    if target < times[first_visible] - 500 {
        return None;
    }
    let idx = std::iter::once(first_visible).chain(visible).min_by_key(|&i| target.abs_diff(times[i]))?;
    let t = times[idx];
    let hx = (((t - start) as f64 / SPARK_WINDOW_MS as f64).clamp(0.0, 1.0) as f32) * w;
    Some((idx, hx, end.saturating_sub(t)))
}

/// A line over the last minute, newest on the right, with a faint midline. One series gets a
/// shaded area under it.
fn spark(
    times: &VecDeque<i64>,
    series: &[(&VecDeque<f32>, Color)],
    max: f32,
    w: f32,
    h: f32,
    border: Color,
) -> El {
    let w = w.max(8.0);
    let h = h.max(8.0);
    let mut shape = Shape::new().view_box(w, h);
    let mid = (h * 0.5).round() + 0.5;
    shape = shape.line([0.0, mid], [w, mid], 1.0, LineCap::Butt, with_alpha(border, 0.7));
    let y = |v| spark_y(v, max, h);
    let single = series.len() == 1;
    // Narrow per-core sparklines (< 220 pt) cannot resolve 0.5 s buckets; 1 s buckets keep
    // identical visual fidelity while halving segment and triangle counts at 10 Hz.
    let step_ms = if w < 220.0 { 1000 } else { TRACE_STEP_MS };
    for (vals, color) in series {
        let line = spark_points_step(times, vals, w, step_ms, y);
        if line.len() < 2 {
            continue;
        }
        if single {
            let mut area = Vec::with_capacity(line.len() + 2);
            area.push([line[0][0], h]);
            area.extend(line.iter().copied());
            area.push([line[line.len() - 1][0], h]);
            // Use a crisp translucent polygon instead of `fill_gradient`: Rune's polygon
            // gradient slices every triangle into ~16 horizontal bands (~20,000+ triangles
            // per 10 Hz frame), while the anti-aliased 1.5 pt stroke cleanly covers the top edge.
            shape = shape.fill_crisp(area, with_alpha(*color, 0.14));
        }
        shape = shape.stroke(line, 1.5, *color);
    }
    canvas(shape).size(w, h)
}

fn spark_y(value: f32, max: f32, h: f32) -> f32 {
    h - 1.5 - (value / max.max(1e-6)).clamp(0.0, 1.0) * (h - 6.0)
}

fn kv(label: &str, value: String, p: Palette) -> El {
    col()
        .grow(1.0)
        .min_w(0.0)
        .gap(2.0)
        .child(text(label).font(fs(11.5)).color(p.text_muted).truncate())
        .child(text(value).font(fs_bold(13.0)).color(p.text).truncate())
}

fn kv_row(items: Vec<El>) -> El {
    let mut r = row().w_full().gap(14.0);
    for i in items {
        r = r.child(i);
    }
    r
}

fn meter(parts: &[(f32, Color)], p: Palette) -> El {
    let mut m = row().w_full().h(6.0).radius(3.0).fill(p.border).clip_rounded(3.0);
    let mut used = 0.0;
    for (v, c) in parts {
        let f = (v / 100.0).clamp(0.0, 1.0 - used);
        used += f;
        m = m.child(el().grow(f.max(0.0001)).h_full().fill(*c));
    }
    m.child(el().grow((1.0 - used).max(0.0001)).h_full())
}

fn meter_line(label: &str, value: f32, right: String, p: Palette) -> El {
    row()
        .w_full()
        .gap(10.0)
        .center_y()
        .child(text(label).font(fs(12.0)).color(p.text_muted).w(76.0))
        .child(el().grow(1.0).child(meter(&[(value, p.chart1)], p)))
        .child(text(right).font(fs(12.0)).color(p.text_muted))
}

fn key_chip(color: Color, label: String, p: Palette) -> El {
    row()
        .gap(5.0)
        .center_y()
        .child(el().size(8.0, 8.0).radius(2.0).fill(color))
        .child(text(label).font(fs(11.5)).color(p.text_muted))
}

fn icon_btn(key: &str, label: &str, icon: El, p: Palette) -> El {
    row()
        .key(key.to_string())
        .role("button")
        .label(label)
        .help(label)
        .focusable(true)
        .size(30.0, 30.0)
        .center()
        .radius(6.0)
        .hover(p.hover)
        .child(icon)
}

fn small_btn(key: String, label: &str, enabled: bool, danger: bool, p: Palette) -> El {
    let b = row()
        .key(key)
        .role("button")
        .label(label)
        .focusable(enabled)
        .h(24.0)
        .px(8.0)
        .center()
        .radius(5.0)
        .border(1.0, p.border)
        .child(text(label).font(fs(11.5)).color(if danger { p.error_fg } else { p.text }));
    if enabled { b.hover(if danger { p.error_surface } else { p.surface_raised }) } else { b.opacity(0.4) }
}

/// A section's frame: a title row and a body that fills the rest.
fn panel(icon: El, title: &str, sub: Option<String>, right: Option<El>, body: El, p: Palette) -> El {
    let mut left = row().gap(7.0).center_y().grow(1.0).min_w(0.0).child(icon).child(text(title).font(fs_bold(12.5)).color(p.text));
    if let Some(sub) = sub.filter(|s| !s.is_empty()) {
        left = left.child(text(sub).font(fs(12.0)).color(p.text_muted).truncate());
    }
    let mut head = row().w_full().h(40.0).px(14.0).gap(10.0).center_y().child(left);
    if let Some(r) = right {
        head = head.child(r);
    }
    col()
        .w_full()
        .h_full()
        .radius(9.0)
        .fill(p.surface)
        .border(1.0, p.border)
        .clip_rounded(9.0)
        .child(head)
        .child(h_div(p.border))
        .child(body.grow(1.0).min_h(0.0))
}

// ---- Tiles ----

struct TileSpec<'a, F> {
    id: &'static str,
    icon: El,
    title: &'static str,
    big: El,
    sub: String,
    times: &'a VecDeque<i64>,
    series: &'a [(&'a VecDeque<f32>, Color)],
    max: f32,
    fmt: F,
}

fn tile(t: TileSpec<'_, impl Fn(&[Option<f32>]) -> String>, r: Rect, p: Palette, graphs: Graphs<'_>, hover: SparkHover) -> El {
    let id = t.id;
    let head = row()
        .w_full()
        .px(12.0)
        .pt(12.0)
        .pb(6.0)
        .gap(6.0)
        .center_y()
        .child(t.icon)
        .child(text(t.title).font(fs_medium(12.0)).color(p.text_muted))
        .child(t.big)
        .child(text(t.sub.clone()).font(fs(11.5)).color(p.text_muted).grow(1.0).min_w(0.0).truncate().help(t.sub));
    let (sw, sh) = (r.w - 2.0, (r.h - 48.0).max(16.0));
    let chart = memo("spark-base", (graphs.version, sw.to_bits(), sh.to_bits(), graphs.palette), || {
        spark(t.times, t.series, t.max, sw, sh, p.border)
    });
    let mut spark_box = el()
        .key(format!("spark-{id}"))
        .w(sw)
        .h(sh)
        .child(chart)
        .on_pointer_move_local(move |s: &mut AppState, e, tx| {
            let frac = (e.x / e.w.max(1.0)).clamp(0.0, 1.0);
            let raw_age = ((1.0 - frac) * SPARK_WINDOW_MS as f32).round() as i64;
            let age_ms = ((raw_age + 25) / 50 * 50).clamp(0, SPARK_WINDOW_MS);
            if s.act.spark_hover == Some((id, age_ms)) {
                tx.live_only();
            } else {
                s.act.spark_hover = Some((id, age_ms));
            }
        })
        .on_hover_change(move |s: &mut AppState, inside, _| {
            if !inside && s.act.spark_hover.is_some_and(|(k, _)| k == id) {
                s.act.spark_hover = None;
            }
        });
    if let Some((idx, hx, age)) = hover {
        let (w, h) = (sw.max(8.0), sh.max(8.0));
        let mut shape = Shape::new().view_box(w, h)
            .line([hx + 0.5, 0.0], [hx + 0.5, h], 1.0, LineCap::Butt, p.text_faint);
        let mut vals = [None; 2];
        for ((series, color), value) in t.series.iter().zip(&mut vals) {
            let off = t.times.len().saturating_sub(series.len());
            *value = idx.checked_sub(off).and_then(|i| series.get(i).copied());
            if let Some(v) = *value {
                let vy = spark_y(v, t.max, h);
                shape = shape
                    .rounded_rect([hx - 4.5, vy - 4.5, 9.0, 9.0], 4.5, p.surface)
                    .rounded_rect([hx - 3.5, vy - 3.5, 7.0, 7.0], 3.5, *color);
            }
        }
        spark_box = spark_box.child(canvas(shape).size(w, h).absolute(0.0, 0.0));
        let when = if graphs.paused {
            if age <= 0 { "at pause".into() } else { format!("{:.1} s before pause", age as f64 / 1000.0) }
        } else if age <= 0 { "now".into() } else { format!("{:.1} s ago", age as f64 / 1000.0) };
        let label = format!("{} · {when}", (t.fmt)(&vals));
        let est = label.chars().count() as f32 * 6.2 + 16.0;
        let x = (hx - est / 2.0).clamp(2.0, (sw - est - 2.0).max(2.0));
        spark_box = spark_box.child(
            row()
                .key(format!("spark-tip-{id}"))
                .absolute(x, 2.0)
                .h(22.0)
                .px(8.0)
                .center_y()
                .radius(5.0)
                .fill(p.surface_overlay)
                .border(1.0, p.border_strong)
                .child(text(label).font(fs(11.0)).color(p.text)),
        );
    }
    col()
        .w_full()
        .h_full()
        .radius(9.0)
        .fill(p.surface)
        .border(1.0, p.border)
        .clip_rounded(9.0)
        .child(head)
        .child(el().grow(1.0))
        .child(spark_box)
}

// ---- Processor ----

const CORE_CARD_LIMIT: usize = 32;
const CORE_MIN_HEIGHT: f32 = 44.0;

/// The rows and columns whose graphs are closest to a 1.6:1 shape (Go: `coreLayout`).
fn core_layout(w: f32, n: usize, h: f32) -> Option<(usize, usize, f32, f32)> {
    let gap = 8.0;
    let mut best: Option<(usize, usize, f32, f32, f32)> = None;
    for rows in 1..=n {
        let cols = n.div_ceil(rows);
        let cw = (w - gap * (cols as f32 - 1.0)) / cols as f32;
        let ch = ((h - gap * (rows as f32 - 1.0)) / rows as f32).floor();
        if cw < 64.0 {
            continue;
        }
        if ch < CORE_MIN_HEIGHT {
            break;
        }
        let score = (cw / ch / 1.6).ln().abs() + 0.3 * (rows * cols - n) as f32 / n as f32;
        if best.is_none_or(|b| score < b.4) {
            best = Some((cols, rows, cw, ch, score));
        }
    }
    best.map(|b| (b.0, b.1, b.2, b.3))
}

fn mix(a: Color, b: Color, f: f32) -> Color {
    Color { r: a.r + (b.r - a.r) * f, g: a.g + (b.g - a.g) * f, b: a.b + (b.b - a.b) * f, a: 1.0 }
}

/// Square root, so light load still shows against idle cores.
fn heat_shade(v: f32) -> f32 {
    0.08 + 0.92 * v.clamp(0.0, 1.0).sqrt()
}

fn cores_view(graphs: Graphs<'_>, latest: &[f32], w: f32, h: f32, p: Palette) -> El {
    let times = &graphs.ring.times;
    let ring = &graphs.ring.per_core;
    let version = (graphs.version, w.to_bits(), h.to_bits(), graphs.palette);
    let n = ring.len();
    if n == 0 || w < 40.0 || h < 20.0 {
        return el();
    }
    if n <= CORE_CARD_LIMIT
        && let Some((cols, _rows, cw, ch)) = core_layout(w, n, h)
    {
        let mut grid = col().key("core-cards").w(w).gap(8.0);
        let mut i = 0;
        // Narrow graphs show only the core number.
        let prefix = if cw >= 96.0 { "CPU " } else { "" };
        while i < n {
            let mut r = row().gap(8.0);
            for _ in 0..cols {
                if i >= n {
                    break;
                }
                let vals = &ring[i];
                let now = latest.get(i).copied().unwrap_or(0.0);
                let top = if ch >= 52.0 { 22.0 } else { 18.0 };
                let spark = memo(format!("core-spark-{i}"), version, || {
                    spark(times, &[(vals, p.chart1)], 100.0, cw - 2.0, ch - top - 2.0, p.border)
                });
                r = r.child(
                    col()
                        .key(format!("core-{i}"))
                        .size(cw, ch)
                        .radius(6.0)
                        .fill(p.surface_raised)
                        .border(1.0, p.border)
                        .clip_rounded(6.0)
                        .child(
                            row()
                                .w_full()
                                .h(top)
                                .px(8.0)
                                .center_y()
                                .justify_between()
                                .child(text(format!("{prefix}{i}")).font(fs_medium(11.0)).color(p.text_muted))
                                .child(text(pct0(now)).font(fs_bold(11.0)).color(if now >= 90.0 { p.warning_fg } else { p.text })),
                        )
                        .child(spark),
                );
                i += 1;
            }
            grid = grid.child(r);
        }
        return grid;
    }
    memo("core-heat", version, || core_heat(times, ring, w, h, p))
}

fn core_heat(times: &VecDeque<i64>, ring: &[VecDeque<f32>], w: f32, h: f32, p: Palette) -> El {
    // A heat map: one thin row per core, the last minute across, brighter when busier.
    let n = ring.len();
    let (left, top, bottom) = (58.0, 30.0, 20.0);
    let rowh = ((h - top - bottom) / n as f32).clamp(0.5, 10.0);
    let (mx, mw, mh) = (left, w - left, n as f32 * rowh);
    let mut shape = Shape::new().view_box(w, top + mh + bottom);
    let cell = mw / SPARK_LEN as f32;
    let end = timed_end(times);
    for (i, q) in ring.iter().enumerate() {
        if let Some(end) = end {
            let mut bins = [None::<f32>; SPARK_LEN];
            let time_off = times.len().saturating_sub(q.len());
            for (k, &v) in q.iter().enumerate() {
                let age_seconds = end / 1000 - times[time_off + k] / 1000;
                if (0..SPARK_LEN as i64).contains(&age_seconds) {
                    let col = SPARK_LEN - 1 - age_seconds as usize;
                    bins[col] = Some(bins[col].map_or(v, |prev| prev.max(v)));
                }
            }
            for (t, v) in bins.into_iter().enumerate() {
                let c = match v {
                    None => p.surface_raised,
                    Some(v) => mix(p.surface_raised, p.chart1, heat_shade(v / 100.0)),
                };
                shape = shape.rect([mx + t as f32 * cell, top + i as f32 * rowh, cell + 0.5, rowh + 0.25], c);
            }
        } else {
            let off = SPARK_LEN.saturating_sub(q.len());
            for t in 0..SPARK_LEN {
                let c = if t < off { p.surface_raised } else { mix(p.surface_raised, p.chart1, heat_shade(q[t - off] / 100.0)) };
                shape = shape.rect([mx + t as f32 * cell, top + i as f32 * rowh, cell + 0.5, rowh + 0.25], c);
            }
        }
    }
    // The colour key.
    let kx = mx + mw - 34.0 - 80.0;
    for k in 0..20 {
        let f = k as f32 / 19.0;
        shape = shape.rect([kx + k as f32 * 4.0, top / 2.0 - 6.0, 4.2, 8.0], mix(p.surface_raised, p.chart1, heat_shade(f)));
    }
    let mut every = 1;
    while (every as f32) * rowh < 16.0 {
        every *= 2;
    }
    let mut layer = el().size(w, top + mh + bottom).child(canvas(shape).size(w, top + mh + bottom));
    let label = |t: String, x: f32, y: f32, c: Color| text(t).font(fs_medium(10.5)).color(c).absolute(x, y);
    layer = layer
        .child(label(format!("{n} logical processors"), 0.0, top / 2.0 - 9.0, p.text_muted))
        .child(label("0%".into(), kx - 22.0, top / 2.0 - 9.0, p.text_faint))
        .child(label("100%".into(), kx + 86.0, top / 2.0 - 9.0, p.text_faint))
        .child(label("Earlier".into(), mx, top + mh + 3.0, p.text_faint))
        .child(label("now".into(), mx + mw - 22.0, top + mh + 3.0, p.text_faint));
    let mut i = 0;
    while i < n {
        layer = layer.child(label(format!("CPU {i}"), 4.0, top + (i as f32 + 0.5) * rowh - 7.0, p.text_faint));
        i += every;
    }
    layer
}

// ---- Process table ----

const COL_PID: f32 = 64.0;
const COL_USER: f32 = 110.0;
/// The process table's scroll viewport (a sort change scrolls it back to the top).
const PROC_SCROLL: &str = "proc-scroll";
const COL_CPU: f32 = 62.0;
const COL_MEM: f32 = 84.0;
const COL_ACT: f32 = 150.0;

fn sort_header(s: &AppState, label: &str, col_id: ProcSortCol, w: Option<f32>, p: Palette) -> El {
    let active = s.proc_sort == col_id;
    let arrow = if active { if s.proc_sort_desc { " ▼" } else { " ▲" } } else { "" };
    let mut t = row()
        .key(format!("sort-{label}"))
        .role("button")
        .label(format!("Sort by {label}"))
        .focusable(true)
        .h_full()
        .center_y()
        .on_press_tx(move |s: &mut AppState, tx: &mut Tx| {
            press_sort(s, col_id);
            // A new order starts at its top: the busiest (or first) processes, not wherever the
            // row the view was on moved to.
            tx.scroll_to_y(PROC_SCROLL, 0.0);
        })
        .child(text(format!("{label}{arrow}")).font(fs_medium(11.5)).color(if active { p.text } else { p.text_muted }));
    t = match w {
        Some(w) => t.w(w),
        None => t.grow(1.0).min_w(0.0),
    };
    t
}

fn proc_row(sample: &Arc<MonitorSample>, index: usize, depth: usize, priv_: &str, pal: Palette) -> El {
    let p = &sample.processes[index];
    let ok = can_end(p, priv_);
    let pid = p.pid;
    let mut name_col = col().grow(1.0).min_w(0.0).h_full().justify_center().gap(1.0).clip_rounded(0.0)
        .child(text(if depth == 0 { process_line(&p.name) } else { format!("{}└ {}", "  ".repeat(depth.min(8)), process_line(&p.name)) }).font(fs(12.5)).color(pal.text).w_full().truncate());
    if !p.cmd.is_empty() {
        name_col = name_col.child(text(process_line(&p.cmd)).font(fs(10.5)).color(pal.text_faint).w_full().truncate());
    }
    let mut end = small_btn(format!("end-{pid}"), "End", ok, false, pal).help(end_reason(p, priv_, false));
    let mut kill = small_btn(format!("kill-{pid}"), "Force end", ok, true, pal).help(end_reason(p, priv_, true));
    if ok {
        let end_sample = Arc::clone(sample);
        let kill_sample = Arc::clone(sample);
        end = end.on_press(move |s: &mut AppState| s.ask_end_process(&end_sample.processes[index], false));
        kill = kill.on_press(move |s: &mut AppState| s.ask_end_process(&kill_sample.processes[index], true));
    }
    row()
        .key(format!("proc-{pid}"))
        .w_full()
        .h(40.0)
        .px(14.0)
        .gap(10.0)
        .center_y()
        .hover(pal.hover)
        .help(if p.cmd.is_empty() { p.name.clone() } else { p.cmd.clone() })
        .child(name_col.key(format!("proc-info-{pid}")).role("button").focusable(true)
            .help("Show CPU and memory history")
            .on_press(move |s: &mut AppState| super::processes::select(s, pid)))
        .child(text(format!("{pid}")).font(fs(12.0)).color(pal.text_muted).w(COL_PID).truncate())
        .child(text(if p.user.is_empty() { "–".into() } else { process_line(&p.user) }).font(fs(12.0)).color(pal.text_muted).w(COL_USER).truncate())
        .child(text(format!("{:.1}%", p.cpu_pct)).font(fs(12.0)).color(pal.text).w(COL_CPU))
        .child(text(format_bytes(p.mem_bytes)).font(fs(12.0)).color(pal.text).w(COL_MEM))
        .child(text(p.io_bps.map_or_else(|| "—".into(), |[r,w]| format_rate(r+w)))
            .help(p.io_bps.map_or_else(|| "No I/O counters".into(), |[r,w]| format!("Read {} · Write {} · Windows includes network and device I/O", format_rate(r), format_rate(w))))
            .w(86.0).font(fs(12.0)).color(pal.text))
        .child(row().w(COL_ACT).gap(6.0).center_y().child(end).child(kill))
}

// Iterative DFS also handles partial lists, reused parent PIDs and cycles.
fn process_tree(sample: &MonitorSample, indices: &[usize]) -> (Vec<usize>, Vec<usize>) {
    use std::collections::HashMap;
    let procs = &sample.processes;
    let by_pid: HashMap<_, _> = indices.iter().map(|&i| (procs[i].pid, i)).collect();
    let mut children = vec![Vec::new(); procs.len()];
    let mut roots = Vec::new();
    for &i in indices {
        let p = &procs[i];
        if let Some(&parent) = by_pid.get(&p.ppid).filter(|&&j| j != i && procs[j].start_time <= p.start_time) {
            children[parent].push(i);
        } else {
            roots.push(i);
        }
    }
    let mut seen = vec![false; procs.len()];
    let mut rows = Vec::new();
    let mut depths = Vec::new();
    let mut stack = Vec::new();
    for &root in roots.iter().chain(indices.iter()) {
        stack.push((root, 0usize));
        while let Some((i, depth)) = stack.pop() {
            if std::mem::replace(&mut seen[i], true) {
                continue;
            }
            rows.push(i);
            depths.push(depth);
            stack.extend(children[i].iter().rev().map(|&j| (j, depth + 1)));
        }
    }
    (rows, depths)
}

fn process_table(s: &AppState, sample: &Arc<MonitorSample>, priv_: &str, p: Palette, width: f32) -> El {
    let list = sorted_process_indices(sample, &s.proc_filter_edit.text, s.proc_sort, s.proc_sort_desc);
    let (list, depths) =
        if s.proc_sort == ProcSortCol::Tree { process_tree(sample, &list) } else { (list, Vec::new()) };
    let head = row()
        .w_full()
        .h(32.0)
        .px(14.0)
        .gap(10.0)
        .center_y()
        .fill(p.surface_raised)
        .child(sort_header(s, "Name", ProcSortCol::Name, None, p))
        .child(sort_header(s, "PID", ProcSortCol::Pid, Some(COL_PID), p))
        .child(sort_header(s, "User", ProcSortCol::User, Some(COL_USER), p))
        .child(sort_header(s, "CPU", ProcSortCol::Cpu, Some(COL_CPU), p))
        .child(sort_header(s, "Memory", ProcSortCol::Memory, Some(COL_MEM), p))
        .child(sort_header(s, "I/O", ProcSortCol::Io, Some(86.0), p))
        .child(sort_header(s, "Tree", ProcSortCol::Tree, Some(COL_ACT), p));
    let body: El = if list.is_empty() {
        col().w_full().padding(16.0).child(
            text(if s.proc_filter_edit.text.trim().is_empty() {
                "No processes reported."
            } else {
                "No matching processes among the busiest shown."
            })
            .font(fs(12.0))
            .color(p.text_muted),
        )
    } else {
        let rows = Rc::new(list);
        let keys = Rc::clone(&rows);
        let key_sample = Arc::clone(sample);
        let row_sample = Arc::clone(sample);
        let privs = priv_.to_string();
        // New metrics may leave row identity and ordering intact.
        let mut order = std::collections::hash_map::DefaultHasher::new();
        for &i in rows.iter() {
            let process = &sample.processes[i];
            (process.pid, process.start_time).hash(&mut order);
        }
        let version = order.finish();
        col().key(PROC_SCROLL).scroll(ScrollSpec::default()).w_full().grow(1.0).min_h(0.0).child(
            col()
                .key("proc-rows")
                .w_full()
                .growth(GrowthSpec::default())
                // The rows reorder on every sample and on every sort: anchoring would follow the row
                // that was on top down the list, away from the busiest processes.
                .no_scroll_anchor()
                .virtual_rows_version(version)
                .virtual_overscan(0.5, 0.2)
                .virtual_rows(
                    rows.len(),
                    41.0,
                    move |_: &AppState, i| {
                        let process = &key_sample.processes[keys[i]];
                        Cow::Owned(format!("p{}:{}", process.pid, process.start_time))
                    },
                    move |_: &AppState, i| {
                        col()
                            .w_full()
                            .child(proc_row(&row_sample, rows[i], depths.get(i).copied().unwrap_or(0), &privs, p))
                            .child(h_div(p.border))
                    },
                ),
        )
    };
    // Keep headers and actions aligned on narrow, user-resized cards.
    let table = col().child(head).child(h_div(p.border)).child(body);
    if width < 782.0 {
        col().w_full().scroll_x().child(table.w(782.0).h_full())
    } else {
        table.w_full()
    }
}

fn processes(s: &AppState, sample: &Arc<MonitorSample>, priv_: &str, p: Palette, width: f32, version: Snapshot, palette: u64) -> El {
    let filter_box = memo("activity-process-filter", (&s.proc_filter_edit, width.to_bits(), palette), || {
        row()
            .w((width - 156.0).clamp(90.0, 230.0))
            .h(28.0)
            .px(8.0)
            .gap(7.0)
            .center_y()
            .radius(6.0)
            .fill(p.input_bg)
            .border(1.0, p.input)
            .child(icons::search(14.0, p.text_faint))
            .child(
                text_input(&s.proc_filter_edit, fs(12.0))
                    .key("input-proc-filter")
                    .label("Filter processes")
                    .single_line()
                    .w_full()
                    .placeholder("Filter by name, user or PID", p.text_faint)
                    .color(p.text)
                    .on_edit(|s: &mut AppState| &mut s.proc_filter_edit),
            )
    });
    let table = memo("activity-process-table", (version, &s.proc_filter_edit.text, s.proc_sort as u8, s.proc_sort_desc, priv_, palette, width < 782.0), || {
        process_table(s, sample, priv_, p, width)
    });
    let table = if let Some(detail) = super::processes::panel(s, p) {
        col().w_full().min_h(0.0).child(detail).child(table.grow(1.0).min_h(0.0))
    } else { table };
    panel(
        icons::list(15.0, p.text_faint),
        "Processes",
        (width >= 420.0).then(|| format!("Top {} of {}", format_count(sample.processes.len()), format_count(sample.total_process_count.max(sample.processes.len())))),
        Some(filter_box),
        table,
        p,
    )
}

// ---- The view ----

pub fn view(s: &AppState, p: Palette, content_width: f32) -> El {
    let which = s.machine_tab;
    let ws = s.active_ws();
    let mon = &ws.mon;
    let hello = mon.hello.as_ref();
    let local = which == MachineTab::Local;

    let mut title = if !mon.who.is_empty() {
        mon.who.clone()
    } else if local {
        "This computer".to_string()
    } else if s.ssh.host.trim().is_empty() {
        "No server".to_string()
    } else {
        s.ssh.target_spec()
    };
    if local && let Some(h) = hello.filter(|h| !h.system.is_empty()) {
        title = h.system.clone();
    }
    let sub = match &ws.monitor_sample {
        Some(m) => {
            let mut parts: Vec<String> = Vec::new();
            if !local && let Some(h) = hello.filter(|h| !h.system.is_empty()) {
                parts.push(h.system.clone());
            }
            if m.uptime_secs > 0 {
                parts.push(format!("up {}", format_duration(m.uptime_secs)));
            }

            let updated = if m.timestamp_ms > 0 { crate::ui::history_state::time_label(m.timestamp_ms) } else { String::new() };
            if !ws.monitor_running && !mon.sub.is_empty() {
                parts.push(mon.sub.clone());
            } else if !updated.is_empty() {
                parts.push(format!("updated {updated}"));
            }
            parts.join(" · ")
        }
        None if !mon.sub.is_empty() => mon.sub.clone(),
        None => "Not monitoring.".into(),
    };

    let mut actions = row().gap(5.0).center_y();
    if ws.monitor_sample.is_some() {
        actions = actions.child(chart_controls(s, p));
    }
    let elevated_known = hello.map(|h| h.privilege != "none").unwrap_or(s.is_elevated);
    if cfg!(windows) && local && !elevated_known && (hello.is_none() || on_windows(hello)) {
        actions = actions.child(
            icon_btn("btn-act-elevate", "Restart as administrator", icons::shield(15.0, p.text_muted), p)
                .help("Restart as administrator to end any process and free the cache. Current results are not kept.")
                .on_press(|s: &mut AppState| s.restart_elevated()),
        );
    }
    actions = actions.child(if ws.monitor_running {
        icon_btn("btn-toggle-monitor", "Stop monitoring", icons::stop(15.0, p.text_muted), p).on_press(|s: &mut AppState| s.stop_active_monitor())
    } else {
        icon_btn("btn-toggle-monitor", "Start monitoring", icons::pulse(15.0, p.accent_text), p).on_press(|s: &mut AppState| {
            if s.machine_tab == MachineTab::Local {
                s.start_local_monitor();
            } else {
                s.start_remote_monitor();
            }
        })
    });

    let mut identity = row().w_full().min_w(0.0).center_y().gap(9.0);
    let name = if local {
        let badge = row().key("act-source").gap(5.0).center_y().px(7.0).h(21.0).radius(6.0)
            .fill(if ws.monitor_running { p.accent_surface } else { p.surface_raised })
            .child(el().size(6.0, 6.0).radius(3.0).fill(if ws.monitor_running { p.success } else { p.text_faint }))
            .child(text(if ws.monitor_running { "This PC · Live" } else { "This PC · Stopped" })
                .font(fs_medium(11.5)).color(if ws.monitor_running { p.accent_text } else { p.text_muted }));
        identity = identity.child(badge);
        title.as_str()
    } else if s.server.connecting || (!s.server.connected && mon.machine.is_empty()) {
        title.as_str()
    } else {
        s.server.profiles.monitor_name(mon.machine.as_str()).unwrap_or(&title)
    };
    let help = if !local && hello.is_some() {
        let (role, detail) = privilege_info(hello);
        format!("{title}\n{role} · {detail}")
    } else {
        title.clone()
    };
    identity = identity.child(text(name.to_owned()).key("act-title").help(help)
        .font(fs_bold(16.0)).color(p.text).min_w(0.0).truncate());
    if local && content_width >= 540.0 {
        // What this account may do on the machine shown, in plain words.
        let (label, detail) = if hello.is_some() {
            privilege_info(hello)
        } else if s.is_elevated {
            privilege_info(Some(&crate::backend::monitor::MonitorHello { privilege: "admin".into(), ..Default::default() }))
        } else {
            privilege_info(Some(&crate::backend::monitor::MonitorHello {
                privilege: "none".into(),
                platform: if cfg!(windows) { "windows".into() } else { String::new() },
                ..Default::default()
            }))
        };
        identity = identity.child(text(label).help(detail).key("act-privilege").font(fs(11.5)).color(p.text_muted).truncate());
    }
    let heading = col().grow(1.0).min_w(0.0).gap(4.0).child(identity)
        .child(text(sub).key("act-sub").font(fs(12.0)).color(p.text_muted).truncate());
    let head = row().w_full().px(16.0).pt(14.0).pb(6.0).gap(10.0).center_y().child(heading).child(actions);

    let mut content = col().w_full().px(16.0).py(10.0).gap(12.0);
    if let Some(d) = ws.monitor_sample.as_ref().and_then(|sample| sample.disk) {
        let mut metrics = vec![format!("Read {}", format_rate(d.read)), format!("Write {}", format_rate(d.write))];
        if let Some(v) = d.active {
            metrics.push(format!("{v:.0}% active"));
        }
        if let Some(v) = d.latency_ms {
            metrics.push(format!("{v:.1} ms / transfer"));
        }
        if let Some(v) = d.mhz {
            metrics.push(format!("CPU {v:.0} MHz"));
        }
        if let Some(v) = d.temp_c {
            metrics.push(format!("{v:.0} °C"));
        }
        content = content.child(
            row()
                .key("act-disk")
                .role("button")
                .focusable(true)
                .label("Open disk history")
                .w_full()
                .px(12.)
                .h(32.)
                .gap(14.)
                .center_y()
                .radius(6.)
                .fill(p.surface)
                .hover(p.hover)
                .child(text("Disk").font(fs_bold(12.)).color(p.accent_text))
                .child(text(metrics.join("   ·   ")).font(fs(12.)).color(p.text).min_w(0.).grow(1.).truncate())
                .child(icons::chev_right(14., p.text_muted))
                .on_press(|s: &mut AppState| {
                    s.history_machine = None;
                    s.set_tab(super::state::ViewTab::History);
                    s.history_metric = super::state::HistoryMetric::Disk;
                }),
        );
    }
    if let Some(n) = &mon.notice {
        let (fill, border, fg) = match n.kind {
            NoticeKind::Error => (p.error_surface, p.error, p.error_fg),
            NoticeKind::Busy => (p.surface, p.border, p.text_muted),
            NoticeKind::Ok => (p.surface, p.border, p.text),
        };
        content = content.child(
            row()
                .key("act-notice")
                .role("status")
                .w_full()
                .pl(12.0)
                .pr(6.0)
                .py(6.0)
                .gap(8.0)
                .center_y()
                .radius(8.0)
                .fill(fill)
                .border(1.0, border)
                .child(text(n.text.clone()).font(fs(12.5)).color(fg).grow(1.0).min_w(0.0).wrap())
                .child(
                    row()
                        .key("act-notice-close")
                        .role("button")
                        .label("Dismiss")
                        .help("Dismiss")
                        .focusable(true)
                        .size(24.0, 24.0)
                        .center()
                        .radius(5.0)
                        .hover(p.hover)
                        .on_press(|s: &mut AppState| s.active_ws_mut().mon.notice = None)
                        .child(icons::x(13.0, p.text_muted)),
                ),
        );
    }
    if let Some(msg) = &s.notice {
        // Messages from other views (deletes, elevation) keep their old place.
        content = content.child(
            row()
                .w_full()
                .px(12.0)
                .py(8.0)
                .justify_between()
                .center_y()
                .radius(8.0)
                .fill(p.surface)
                .border(1.0, p.border)
                .child(text(msg.clone()).font(fs(12.5)).color(p.text_muted))
                .child(text("Dismiss").font(fs(11.5)).color(p.accent_text).on_press(|s: &mut AppState| s.notice = None)),
        );
    }

    let Some(sample) = ws.monitor_sample.clone() else {
        return col()
            .grow(1.0)
            .h_full()
            .min_h(0.0)
            .min_w(0.0)
            .fill(p.canvas)
            .child(head)
            .child(content)
            .child(
                col()
                    .key("act-empty")
                    .w_full()
                    .grow(1.0)
                    .center()
                    .gap(6.0)
                    .child(text("Watch what the computer is doing").font(fs_bold(16.0)).color(p.text))
                    .child(text("Live CPU, memory, GPU and network.").font(fs(12.5)).color(p.text_muted)),
            );
    };

    if s.layout_editing {
        content = content.child(layout_bar(s, p));
    }

    content = content.child(dashboard(s, &sample, privilege_of(hello), p, content_width));

    col()
        .grow(1.0)
        .h_full()
        .min_h(0.0)
        .min_w(0.0)
        .fill(p.canvas)
        .child(head)
        .child(content.scroll(ScrollSpec::default()).key("act-scroll").grow(1.0).min_h(0.0))
}

fn chart_controls(s: &AppState, p: Palette) -> El {
    let paused = s.act.paused_graph.as_ref().is_some_and(|(machine, _)| *machine == s.machine_tab);
    let pause = if paused { svg_icon("M4 2.5 13 8 4 13.5Z", 15.0, 1.5, p.accent_text) }
        else { icons::pause(15.0, p.text_muted) };
    row().center_y().gap(5.0)
        .child(icon_btn("chart-pause", if paused { "Resume charts" } else { "Pause charts" }, pause, p)
            .checked(paused)
            .help(if paused { "Resume charts — return to the live last minute" } else { "Pause charts — freeze the last minute of charts. Readings and history stay live." })
            .on_press(|s: &mut AppState| s.toggle_activity_charts()))
        .child(icon_btn("chart-history", "History", icons::history(15.0, p.text_muted), p)
            .help("History — explore recorded readings and change the time range")
            .on_press(|s: &mut AppState| s.set_tab(crate::ui::state::ViewTab::History)))
}

/// Builds one section's content for its rectangle.
type Snapshot = (u8, u64, usize);
type SparkHover = Option<(usize, f32, i64)>;

#[derive(Clone, Copy)]
struct Graphs<'a> {
    ring: &'a MonitorHistoryRing,
    version: (u8, u64),
    paused: bool,
    palette: u64,
}

fn activity_palette_key(p: Palette) -> u64 {
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    for c in [p.surface, p.surface_raised, p.surface_overlay, p.hover, p.border, p.border_strong,
        p.input, p.input_bg, p.text, p.text_muted, p.text_faint, p.accent, p.accent_hover,
        p.accent_fg, p.accent_text, p.accent_surface, p.warning_fg, p.error, p.error_fg,
        p.error_surface, p.chart1, p.chart2] {
        [c.r.to_bits(), c.g.to_bits(), c.b.to_bits(), c.a.to_bits()].hash(&mut hash);
    }
    hash.finish()
}

impl<'a> Graphs<'a> {
    fn new(s: &'a AppState, palette: u64) -> Self {
        let ws = s.active_ws();
        let (ring, revision, paused) = match &s.act.paused_graph {
            Some((machine, ring)) if *machine == s.machine_tab => (ring, s.act.paused_graph_revision, true),
            _ => (&ws.monitor_ring, ws.mon.display_revision, false),
        };
        Self { ring, version: (s.machine_tab as u8, revision), paused, palette }
    }

    fn hover(self, id: &str, pointer: Option<(&str, i64)>, width: f32) -> SparkHover {
        let (_, age) = pointer.filter(|(tile, _)| *tile == id)?;
        let series = match id {
            "tile-cpu" => &self.ring.cpu,
            "tile-mem" => &self.ring.mem,
            "tile-gpu" => &self.ring.gpu,
            "tile-net" => &self.ring.net_rx,
            _ => return None,
        };
        hover_sample(&self.ring.times, series.len(), age, width - 2.0)
    }
}

fn card_data_key(id: &str, sample: &MonitorSample) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    match id {
        "mem" => {
            [
                sample.mem_total,
                sample.mem_used,
                sample.mem_available,
                sample.mem_cached,
                sample.mem_buffers,
                sample.mem_free,
                sample.mem_dirty,
                sample.mem_shmem,
                sample.swap_total,
                sample.swap_used,
            ]
            .hash(&mut h);
            (
                sample.mem_wired,
                sample.mem_compressed,
                sample.commit_used,
                sample.commit_limit,
            )
            .hash(&mut h);
        }
        "gpu" => {
            sample.gpu_note.hash(&mut h);
            sample.gpus.len().hash(&mut h);
            for g in &sample.gpus {
                g.name.hash(&mut h);
                g.vendor.hash(&mut h);
                g.util.map(|v| v.round() as i32).hash(&mut h);
                g.mem_used_bytes.unwrap_or(g.mem_used_mb << 20).hash(&mut h);
                g.mem_total_bytes.unwrap_or(g.mem_total_mb << 20).hash(&mut h);
                g.temp_c.map(|v| v.round() as i32).hash(&mut h);
                g.power_w.map(|v| v.round() as i32).hash(&mut h);
            }
        }
        "net" => {
            sample.interfaces.len().hash(&mut h);
            for n in &sample.interfaces {
                n.name.hash(&mut h);
                (n.rx_bps as u64).hash(&mut h);
                (n.tx_bps as u64).hash(&mut h);
                n.total_rx.hash(&mut h);
                n.total_tx.hash(&mut h);
            }
        }
        _ => {}
    }
    h.finish()
}

fn card(s: &AppState, id: &'static str, sample: &Arc<MonitorSample>, priv_: &str, r: Rect, p: Palette, graphs: Graphs<'_>) -> El {
    let ws = s.active_ws();
    if id == "procs" {
        let proc_sample = ws.mon.process_sample.as_ref().unwrap_or(sample);
        let proc_version = (
            s.machine_tab as u8,
            ws.mon.process_display_revision,
            Arc::as_ptr(proc_sample) as usize,
        );
        return processes(s, proc_sample, priv_, p, r.w, proc_version, graphs.palette);
    }
    let hello = ws.mon.hello.as_ref();
    let hover = graphs.hover(id, s.act.spark_hover, r.w);
    let hover_version = hover.map(|(i, _, age)| (i, age, graphs.paused));
    let dims = (r.w.to_bits(), r.h.to_bits());
    let metadata = hello.map(|h| (h.platform.as_str(), h.cpu_model.as_str()));
    let graph_version = matches!(id, "tile-cpu" | "tile-mem" | "tile-gpu" | "tile-net" | "cpu").then_some(graphs.version);
    let local = s.machine_tab == MachineTab::Local;
    let version = if matches!(id, "mem" | "gpu" | "net") {
        (s.machine_tab as u8, card_data_key(id, sample), 0usize)
    } else {
        (s.machine_tab as u8, ws.mon.display_revision, Arc::as_ptr(sample) as usize)
    };
    memo(id, (version, dims, metadata, priv_, graphs.palette, graph_version, hover_version), || {
        card_content(id, sample, priv_, local, r, p, hello, graphs, hover)
    })
}

fn card_content(
    id: &'static str,
    sample: &MonitorSample,
    priv_: &str,
    local: bool,
    r: Rect,
    p: Palette,
    hello: Option<&crate::backend::monitor::MonitorHello>,
    graphs: Graphs<'_>,
    hover: SparkHover,
) -> El {
    let ring = graphs.ring;
    let win = on_windows(hello);
    let mem_pct = if sample.mem_total > 0 { 100.0 * sample.mem_used as f32 / sample.mem_total as f32 } else { 0.0 };
    match id {
        "tile-cpu" => {
            let load = sample.load_avg.first().map(|l| format!(" · load {l:.2}")).unwrap_or_default();
            let unit = if win || hello.is_none() && cfg!(windows) { "logical processors" } else { "cores" };
            tile(
                TileSpec {
                    id,
                    icon: icons::cpu(15.0, p.text_faint),
                    title: "CPU",
                    big: text(pct0(sample.cpu_pct)).font(fs_bold(18.0)).color(p.text),
                    sub: format!("{} {unit}{load}", sample.per_core.len()),
                    times: &ring.times,
                    series: &[(&ring.cpu, p.chart1)],
                    max: 100.0,
                    fmt: |v: &[Option<f32>]| pct0_opt(v[0]),
                },
                r,
                p,
                graphs,
                hover,
            )
        }
        "tile-mem" => tile(
            TileSpec {
                id,
                icon: icons::mem(15.0, p.text_faint),
                title: "Memory",
                big: text(pct0(mem_pct)).font(fs_bold(18.0)).color(p.text),
                sub: format!("{} of {} in use", format_bytes(sample.mem_used), format_bytes(sample.mem_total)),
                times: &ring.times,
                series: &[(&ring.mem, p.chart1)],
                max: 100.0,
                fmt: |v: &[Option<f32>]| pct0_opt(v[0]),
            },
            r,
            p,
            graphs,
            hover,
        ),
        "tile-gpu" => {
            let g = gpu_average(sample);
            let gpus = &sample.gpus;
            let sub = if gpus.is_empty() {
                sample.gpu_note.clone()
            } else {
                let name = if gpus.len() > 1 { format!("{} GPUs", gpus.len()) } else { gpus[0].name.clone() };
                let vram: u64 = gpus.iter().map(|x| x.mem_used_bytes.unwrap_or(x.mem_used_mb << 20)).sum();
                let has_total = gpus[0].mem_total_bytes.is_some() || gpus[0].mem_total_mb > 0;
                if has_total { format!("{name} · {} VRAM", format_bytes(vram)) } else { name }
            };
            let any_util = gpus.iter().any(|x| x.util.is_some());
            tile(
                TileSpec {
                    id,
                    icon: icons::gpu(15.0, p.text_faint),
                    title: "GPU",
                    big: text(if gpus.is_empty() { "None".into() } else { pct0_opt(g) }).font(fs_bold(18.0)).color(p.text),
                    sub,
                    times: &ring.times,
                    series: &[(&ring.gpu, p.chart1)],
                    max: 100.0,
                    fmt: |v: &[Option<f32>]| if any_util { pct0_opt(v[0]) } else { "No data".into() },
                },
                r,
                p,
                graphs,
                hover,
            )
        }
        "tile-net" => {
            let net_max = ring.net_rx.iter().chain(ring.net_tx.iter()).copied().fold(1024.0f32, f32::max);
            let big = row()
                .min_w(0.0)
                .gap(8.0)
                .center_y()
                .child(row().gap(2.0).center_y().help("Download (in)").child(text("↓").font(fs_bold(13.0)).color(p.chart1)).child(text(format_rate(sample.net_rx_bps)).font(fs_bold(12.5)).color(p.text)))
                .child(row().gap(2.0).center_y().help("Upload (out)").child(text("↑").font(fs_bold(13.0)).color(p.chart2)).child(text(format_rate(sample.net_tx_bps)).font(fs_bold(12.5)).color(p.text)));
            tile(
                TileSpec {
                    id,
                    icon: icons::net(15.0, p.text_faint),
                    title: "Network",
                    big,
                    sub: format!("{} interfaces", sample.interfaces.len()),
                    times: &ring.times,
                    series: &[(&ring.net_rx, p.chart1), (&ring.net_tx, p.chart2)],
                    max: net_max,
                    fmt: |v: &[Option<f32>]| {
                        format!("In {} · Out {}", format_rate(v[0].unwrap_or(0.0) as f64), format_rate(v.get(1).copied().flatten().unwrap_or(0.0) as f64))
                    },
                },
                r,
                p,
                graphs,
                hover,
            )
        }
        "cpu" => {
            let mut kvs = vec![
                kv("Total", pct0(sample.cpu_pct), p),
                kv("User", pct0(sample.cpu_user_pct), p),
                kv(if win { "Kernel" } else { "System" }, pct0(sample.cpu_kernel_pct), p),
            ];
            if let Some(io) = sample.cpu_iowait_pct {
                kvs.push(kv("I/O wait", pct0(io), p));
            }
            if !sample.load_avg.is_empty() {
                kvs.push(kv("Load 1 / 5 / 15 min", sample.load_avg.iter().map(|v| format!("{v:.2}")).collect::<Vec<_>>().join(" / "), p));
            }
            kvs.push(kv("Uptime", if sample.uptime_secs > 0 { format_duration(sample.uptime_secs) } else { "–".into() }, p));
            let (cw, ch) = (r.w - 28.0, r.h - 41.0 - 28.0 - 34.0 - 14.0);
            let body = col().w_full().padding(14.0).gap(14.0).child(kv_row(kvs))
                .child(cores_view(graphs, &sample.per_core, cw, ch, p));
            let model = hello.map(|h| h.cpu_model.clone()).filter(|m| !m.is_empty()).unwrap_or_else(|| sample.cpu_brand.clone());
            panel(icons::cpu(15.0, p.text_faint), "Processor", Some(model), None, body.clip_rounded(0.0), p)
        }
        "mem" => {
            let cache = sample.mem_cached + sample.mem_buffers;
            let total = sample.mem_total.max(1) as f32;
            let used_pct = 100.0 * sample.mem_used as f32 / total;
            let cache_pct = 100.0 * cache.min(sample.mem_total.saturating_sub(sample.mem_used)) as f32 / total;
            let linux = hello.is_some_and(|h| h.platform == "linux");
            let mut k2 = vec![kv("Total", format_bytes(sample.mem_total), p), kv("Available", format_bytes(sample.mem_available), p)];
            if linux {
                k2.push(kv("Shared", format_bytes(sample.mem_shmem), p));
            }
            if win || linux {
                k2.push(kv(if win { "Modified" } else { "Waiting to be written" }, format_bytes(sample.mem_dirty), p));
            }
            if let Some(w) = sample.mem_wired {
                k2.push(kv("Wired", format_bytes(w), p));
                k2.push(kv("Compressed", format_bytes(sample.mem_compressed.unwrap_or(0)), p));
            }
            let last = match (sample.commit_used, sample.commit_limit) {
                (Some(u), Some(l)) if l > 0 => meter_line("Committed", 100.0 * u as f32 / l as f32, format!("{} of {}", format_bytes(u), format_bytes(l)), p),
                _ if sample.swap_total > 0 => meter_line(
                    "Swap",
                    100.0 * sample.swap_used as f32 / sample.swap_total as f32,
                    format!("{} of {}", format_bytes(sample.swap_used), format_bytes(sample.swap_total)),
                    p,
                ),
                _ => text("No swap").font(fs(12.0)).color(p.text_muted),
            };
            let body = col()
                .w_full()
                .padding(14.0)
                .gap(14.0)
                .child(meter(&[(used_pct, p.chart1), (cache_pct, p.chart2)], p))
                .child(
                    row()
                        .w_full()
                        .gap(14.0)
                        .flex_wrap()
                        .child(key_chip(p.chart1, format!("In use {}", format_bytes(sample.mem_used)), p))
                        .child(key_chip(p.chart2, format!("{} {}", if win { "Standby" } else { "Cache" }, format_bytes(cache)), p))
                        .child(key_chip(p.border_strong, format!("Free {}", format_bytes(sample.mem_free)), p)),
                )
                .child(kv_row(k2))
                .child(last);
            let free = can_free_cache(priv_).then(|| small_btn("btn-free-cache".into(), "Free cache", true, false, p).on_press(|s: &mut AppState| s.ask_free_cache()));
            panel(icons::mem(15.0, p.text_faint), "Memory", None, free, body.scroll(ScrollSpec::default()), p)
        }
        "gpu" => {
            let mut body = col().w_full().padding(14.0).gap(12.0);
            if sample.gpus.is_empty() {
                body = body.child(text(if sample.gpu_note.is_empty() { "No GPU found.".to_string() } else { sample.gpu_note.clone() }).font(fs(12.0)).color(p.text_muted).wrap());
            }
            for (gi, g) in sample.gpus.iter().enumerate() {
                if gi > 0 {
                    body = body.child(h_div(p.border));
                }
                body = body.child(text(g.name.clone()).font(fs_bold(12.5)).color(p.text)).child(meter_line(
                    "Use",
                    g.util.unwrap_or(0.0),
                    g.util.map(pct0).unwrap_or_else(|| "Not reported".into()),
                    p,
                ));
                let total = g.mem_total_bytes.unwrap_or(g.mem_total_mb << 20);
                if total > 0 {
                    let used = g.mem_used_bytes.unwrap_or(g.mem_used_mb << 20);
                    body = body.child(meter_line("Memory", 100.0 * used as f32 / total as f32, format!("{} of {}", format_bytes(used), format_bytes(total)), p));
                }
                body = body.child(kv_row(vec![
                    kv("Temperature", g.temp_c.filter(|t| *t > 0.0).map(|t| format!("{} °C", t.round() as i64)).unwrap_or_else(|| "–".into()), p),
                    kv("Power", g.power_w.map(|w| format!("{w:.0} W")).unwrap_or_else(|| "–".into()), p),
                    kv("Vendor", if g.vendor.is_empty() { "–".into() } else { g.vendor.clone() }, p),
                ]));
            }
            if !sample.gpus.is_empty() && !sample.gpu_note.is_empty() {
                body = body.child(text(sample.gpu_note.clone()).font(fs(11.5)).color(p.text_faint).wrap());
            }
            panel(icons::gpu(15.0, p.text_faint), "Graphics", None, None, body.scroll(ScrollSpec::default()), p)
        }
        "net" => {
            let mut body = col().w_full().px(14.0).py(10.0);
            if sample.interfaces.is_empty() {
                body = body.child(text("No network interfaces reported.").font(fs(12.0)).color(p.text_muted));
            } else {
                let num = |c: El, w: f32| row().w(w).justify_end().child(c);
                body = body.child(
                    row()
                        .w_full()
                        .pb(7.0)
                        .gap(10.0)
                        .child(text("Interface").font(fs_medium(11.5)).color(p.text).grow(1.0))
                        .child(num(text("In").font(fs_medium(11.5)).color(p.text_muted), 74.0))
                        .child(num(text("Out").font(fs_medium(11.5)).color(p.text_muted), 74.0))
                        .child(num(text("Received").font(fs_medium(11.5)).color(p.text_muted), 72.0))
                        .child(num(text("Sent").font(fs_medium(11.5)).color(p.text_muted), 72.0)),
                );
                let mut nets: Vec<_> = sample.interfaces.iter().collect();
                nets.sort_by(|a, b| (b.rx_bps + b.tx_bps).partial_cmp(&(a.rx_bps + a.tx_bps)).unwrap_or(std::cmp::Ordering::Equal));
                for n in nets {
                    body = body.child(h_div(p.border)).child(
                        row()
                            .w_full()
                            .py(6.0)
                            .gap(10.0)
                            .center_y()
                            .child(text(n.name.clone()).font(fs(12.0)).color(p.text).grow(1.0).min_w(0.0).truncate().help(n.name.clone()))
                            .child(num(text(format_rate(n.rx_bps)).font(fs(12.0)).color(p.text_muted), 74.0))
                            .child(num(text(format_rate(n.tx_bps)).font(fs(12.0)).color(p.text_muted), 74.0))
                            .child(num(text(format_bytes(n.total_rx)).font(fs(12.0)).color(p.text_muted), 72.0))
                            .child(num(text(format_bytes(n.total_tx)).font(fs(12.0)).color(p.text_muted), 72.0)),
                    );
                }
            }
            let ports_btn = local.then(|| {
                small_btn("btn-open-ports".into(), "Ports & connections", true, false, p)
                    .on_press(crate::ui::ports::open)
            });
            panel(icons::net(15.0, p.text_faint), "Network interfaces", None, ports_btn, body.scroll(ScrollSpec::default()), p)
        }
        _ => el(),
    }
}

// ---- Layout editing ----

/// A section being dragged to a new place.
#[derive(Debug, Clone)]
pub struct CardDrag {
    pub id: &'static str,
    pub started: bool,
    /// Where in the section it was picked up, and where the pointer is, in dashboard points.
    pub grab: [f32; 2],
    pub pointer: [f32; 2],
    pub home: Vec<&'static str>,
    pub base: Sizes,
    pub closed: Sizes,
}

/// A section being resized from an edge or corner.
#[derive(Debug, Clone)]
pub struct CardResize {
    pub id: &'static str,
    pub edge: &'static str,
    pub ids: Vec<&'static str>,
    pub base: Sizes,
    pub home: Pos,
    pub order: Vec<&'static str>,
    pub key: String,
    pub pointer: [f32; 2],
    pub free: bool,
}

fn no_gpu(s: &AppState) -> bool {
    s.active_ws().monitor_sample.as_ref().is_none_or(|m| m.gpus.is_empty())
}

fn dash_width(s: &AppState) -> f32 {
    if s.act.dash_rect[2] > 40.0 { s.act.dash_rect[2] } else { 1000.0 }
}

fn engine(s: &AppState) -> Engine {
    Engine { narrow: dash_width(s) < NARROW_WIDTH }
}

/// The sections shown, in order.
#[cfg(test)]
pub fn visible_cards(s: &AppState) -> Vec<&'static str> {
    s.act.dash.visible(no_gpu(s))
}

/// Moves a section one place earlier (-1) or later (+1) among the visible ones; it joins the
/// row of the one it passes (the move handle's arrow keys).
pub fn move_card(s: &mut AppState, id: &'static str, step: i32) {
    let g = no_gpu(s);
    let e = engine(s);
    let ids = s.act.dash.visible(g);
    let Some(i) = ids.iter().position(|x| *x == id) else { return };
    let j = i as i32 + step;
    if j < 0 || j as usize >= ids.len() {
        return;
    }
    let other = ids[j as usize];
    let base = s.act.dash.sizes_of(&ids, g);
    let order = &mut s.act.dash.order;
    let a = order.iter().position(|x| *x == id).unwrap();
    order.remove(a);
    let b = order.iter().position(|x| *x == other).unwrap();
    order.insert(b + usize::from(step > 0), id);
    let mut closed = e.vanish(&ids, &base, id);
    closed.insert(id, base[id]);
    let now = s.act.dash.visible(g);
    let sizes = e.adjust(&now, &closed, id, base[id], other, false);
    s.act.dash.commit(&sizes, g);
    s.save_dash();
}

/// Resizes a section by a column or row from its bottom-right corner (Shift and the arrow
/// keys); `only` leaves the others alone (with Alt as well).
pub fn resize_card_by(s: &mut AppState, id: &'static str, dw: i32, dh: i32, only: bool) {
    let g = no_gpu(s);
    let e = engine(s);
    let ids = s.act.dash.visible(g);
    if !ids.contains(&id) {
        return;
    }
    let base = s.act.dash.sizes_of(&ids, g);
    let m = dl::min_of(id);
    let next = Sz { w: (base[id].w + dw).clamp(m.w, 12), h: (base[id].h + dh).clamp(m.h, DASH_MAX_ROWS) };
    if only {
        let mut sz = base.clone();
        sz.insert(id, next);
        s.act.dash.commit(&sz, g);
    } else {
        let (order, sz) = e.resize_to(&ids, &base, id, next);
        s.act.dash.commit(&sz, g);
        s.act.dash.set_order(&order, g);
    }
    s.save_dash();
}

pub fn hide_card(s: &mut AppState, id: &'static str) {
    let g = no_gpu(s);
    let e = engine(s);
    let was = s.act.dash.visible(g);
    let base = s.act.dash.sizes_of(&was, g);
    s.act.dash.hidden.insert(id);
    let sizes = e.vanish(&was, &base, id);
    s.act.dash.commit(&sizes, g);
    s.save_dash();
}

pub fn reveal_card(s: &mut AppState, id: &'static str) {
    let g = no_gpu(s);
    let e = engine(s);
    s.act.dash.hidden.remove(id);
    let ids = s.act.dash.visible(g);
    if ids.contains(&id) {
        let base = s.act.dash.sizes_of(&ids, g);
        if let Some(best) = e.reveal(&ids, &base, id) {
            s.act.dash.commit(&best, g);
        }
    }
    s.save_dash();
}

pub fn reset_layout(s: &mut AppState) {
    s.act.dash = DashState::default();
    s.save_dash();
}

/// Escape: puts back a section being dragged or resized.
pub fn cancel_layout_gesture(s: &mut AppState) {
    let g = no_gpu(s);
    if let Some(d) = s.act.drag.take() {
        s.act.dash.order = d.home;
        s.act.dash.commit(&d.base, g);
    }
    if let Some(r) = s.act.resize.take() {
        s.act.dash.order = r.order;
        s.act.dash.commit(&r.base, g);
    }
}

fn to_dash(s: &AppState, d: &Drag) -> [f32; 2] {
    let w = d.window_point();
    [w[0] - s.act.dash_rect[0], w[1] - s.act.dash_rect[1]]
}

fn on_move_drag(s: &mut AppState, id: &'static str, d: &mut Drag, _tx: &mut Tx) {
    let g = no_gpu(s);
    let e = engine(s);
    match d.phase {
        Phase::Down => {
            let ids = s.act.dash.visible(g);
            let (rects, _) = dl::place(&s.act.dash, &ids, g, dash_width(s));
            let pt = to_dash(s, d);
            let r = rects.get(id).copied().unwrap_or_default();
            let base = s.act.dash.sizes_of(&ids, g);
            let mut closed = e.vanish(&ids, &base, id);
            closed.insert(id, base[id]);
            s.act.drag = Some(CardDrag {
                id,
                started: false,
                grab: [pt[0] - r.x, pt[1] - r.y],
                pointer: pt,
                home: s.act.dash.order.clone(),
                base,
                closed,
            });
        }
        Phase::Move => {
            let pt = to_dash(s, d);
            let Some(drag) = s.act.drag.as_mut() else { return };
            drag.pointer = pt;
            if !drag.started {
                if d.dx.hypot(d.dy) <= 4.0 {
                    return;
                }
                drag.started = true;
            }
            let (closed, base) = (drag.closed.clone(), drag.base.clone());
            let ids = s.act.dash.visible(g);
            let width = dash_width(s);
            let (rects, _) = dl::place(&s.act.dash, &ids, g, width);
            let Some((&q, qr)) = rects.iter().find(|(k, r)| **k != id && r.contains(pt[0], pt[1])) else { return };
            let wide = qr.w > width * 0.6;
            let before = if wide { pt[1] < qr.y + qr.h / 2.0 } else { pt[0] < qr.x + qr.w / 2.0 };
            let from = ids.iter().position(|x| *x == id).unwrap_or(0);
            let mut to = ids.iter().position(|x| *x == q).unwrap_or(0) + usize::from(!before);
            if to > from {
                to -= 1;
            }
            if to == from {
                return;
            }
            let mut flow = ids.clone();
            flow.remove(from);
            flow.insert(to.min(flow.len()), id);
            let sizes = e.adjust(&flow, &closed, id, base[id], q, false);
            s.act.dash.commit(&sizes, g);
            s.act.dash.set_order(&flow, g);
        }
        Phase::Up => {
            let Some(drag) = s.act.drag.take() else { return };
            if d.cancelled() {
                s.act.dash.order = drag.home;
                s.act.dash.commit(&drag.base, g);
            } else if drag.started {
                s.save_dash();
            }
        }
    }
}

/// Where a resized section should span on one axis, as grid lines: dragging an edge past the
/// opposite one grows the section the other way (Go: `span`).
fn span_axis(side: i32, lo: i32, hi: i32, p: i32, min: i32, max: i32, end: i32) -> (i32, i32) {
    if side > 0 {
        if p < lo { ((p).max(lo + min - max).max(0), lo + min) } else { (lo, end.min(lo + max).min((lo + min).max(p))) }
    } else if side < 0 {
        if p > hi { (hi - min, end.min(p).min(hi - min + max)) } else { (0.max(hi - max).max((hi - min).min(p)), hi) }
    } else {
        (lo, hi)
    }
}

fn on_resize_drag(s: &mut AppState, id: &'static str, edge: &'static str, d: &mut Drag, tx: &mut Tx) {
    let g = no_gpu(s);
    let e = engine(s);
    let width = dash_width(s);
    match d.phase {
        Phase::Down => {
            let ids = s.act.dash.visible(g);
            let base = s.act.dash.sizes_of(&ids, g);
            let home = dl::layout(&ids, &base).pos.get(id).copied().unwrap_or_default();
            s.act.resize = Some(CardResize {
                id,
                edge,
                ids,
                base,
                home,
                order: s.act.dash.order.clone(),
                key: String::new(),
                pointer: to_dash(s, d),
                free: d.press_mods().shift,
            });
        }
        Phase::Move => {
            let pt = to_dash(s, d);
            let free = tx.mods().shift;
            let Some(z) = s.act.resize.as_mut() else { return };
            z.pointer = pt;
            z.free = free;
            let z = z.clone();
            let m = dl::min_of(id);
            let col_p = (width + DASH_GAP) / 12.0;
            let row_p = DASH_ROW + DASH_GAP;
            let line_x = |x: f32| (((x + DASH_GAP / 2.0) / col_p).round() as i32).clamp(0, 12);
            let line_y = |y: f32| (((y + DASH_GAP / 2.0) / row_p).round() as i32).max(0);
            if e.narrow {
                let r = dl::cell_rect(z.home, width);
                let mut sz = z.base[id];
                if edge.contains('e') {
                    sz.w = ((line_x(pt[0].max(r.x + 40.0)) - line_x(r.x) + 1) / 2).clamp(m.w, 12);
                }
                if edge.contains('s') {
                    sz.h = (line_y(pt[1].max(r.y + 40.0)) - line_y(r.y)).clamp(m.h, DASH_MAX_ROWS);
                }
                let key = format!("{},{}", sz.w, sz.h);
                if key != z.key {
                    let mut all = z.base.clone();
                    all.insert(id, sz);
                    s.act.dash.commit(&all, g);
                    if let Some(zz) = s.act.resize.as_mut() {
                        zz.key = key;
                    }
                }
                return;
            }
            let a = z.home;
            let v = if edge.contains('n') { -1 } else if edge.contains('s') { 1 } else { 0 };
            let h = if edge.contains('w') { -1 } else if edge.contains('e') { 1 } else { 0 };
            let (top, bottom) = span_axis(v, a.y, a.y + a.h, line_y(pt[1]), m.h, DASH_MAX_ROWS, i32::MAX);
            let (left, right) = span_axis(h, a.x, a.x + a.w, line_x(pt[0]), m.w, 12, 12);
            let key = format!("{top},{bottom},{left},{right},{free}");
            if key == z.key {
                return;
            }
            let mut sizes = z.base.clone();
            let mut order = z.ids.clone();
            if top != a.y
                && let Some(o) = e.move_edge(&order, &mut sizes, id, true, a.y - top, false)
            {
                order = o;
            }
            if left != a.x
                && let Some(o) = e.move_edge(&order, &mut sizes, id, false, a.x - left, false)
            {
                order = o;
            }
            let pp = dl::layout(&order, &sizes).pos.get(id).copied().unwrap_or(a);
            let next = Sz { w: (right - pp.x).clamp(m.w, 12), h: (bottom - pp.y).clamp(m.h, DASH_MAX_ROWS) };
            if free {
                sizes.insert(id, next);
            } else {
                let (o, sz) = e.resize_to(&order, &sizes, id, next);
                order = o;
                sizes = sz;
            }
            s.act.dash.commit(&sizes, g);
            s.act.dash.set_order(&order, g);
            if let Some(zz) = s.act.resize.as_mut() {
                zz.key = key;
            }
        }
        Phase::Up => {
            let Some(z) = s.act.resize.take() else { return };
            if d.cancelled() {
                s.act.dash.order = z.order;
                s.act.dash.commit(&z.base, g);
            } else {
                s.save_dash();
            }
        }
    }
}

fn tool_btn(key: String, label: String, icon: El, p: Palette) -> El {
    row().key(key).role("button").label(label.clone()).help(label).focusable(true).size(26.0, 24.0).center().radius(4.0).hover(p.hover).child(icon)
}

/// The move handle and hide button in a section's corner while editing.
fn card_tools(id: &'static str, p: Palette) -> El {
    let title = dl::card_title(id);
    let grip = tool_btn(format!("card-grip-{id}"), format!("Move or resize {title}"), svg_icon(ICON_GRIP, 14.0, 2.4, p.text_muted), p)
        .help("Drag to move. Arrow keys move it; Shift with the arrow keys resizes it.")
        .cursor(Cursor::Grab)
        .on_drag(move |s: &mut AppState, d: &mut Drag, tx: &mut Tx| on_move_drag(s, id, d, tx))
        .on_key(move |s: &mut AppState, ev: &rune::KeyEvent, _| {
            let step = match ev.key {
                Key::Left | Key::Up => -1,
                Key::Right | Key::Down => 1,
                _ => return false,
            };
            if ev.mods.shift {
                let horizontal = matches!(ev.key, Key::Left | Key::Right);
                let (dw, dh) = if horizontal { (step, 0) } else { (0, step) };
                resize_card_by(s, id, dw, dh, ev.mods.alt);
            } else {
                move_card(s, id, step);
            }
            true
        });
    let hide = tool_btn(format!("card-hide-{id}"), format!("Hide {title}"), icons::eye_off(14.0, p.text_muted), p).on_press(move |s: &mut AppState| hide_card(s, id));
    row()
        .key(format!("card-tools-{id}"))
        .padding(2.0)
        .gap(1.0)
        .radius(6.0)
        .fill(p.surface_overlay)
        .border(1.0, p.border_strong)
        .shadow(2.0, 10.0, Color { r: 0.0, g: 0.0, b: 0.0, a: 0.18 })
        .child(grip)
        .child(hide)
}

/// The edges and corners that resize a section; only the bottom-right one is drawn.
fn resize_handles(id: &'static str, r: Rect, p: Palette) -> Vec<El> {
    let t = 7.0;
    let c = 14.0;
    let edges: [(&'static str, [f32; 4], Cursor); 8] = [
        ("n", [c, -t / 2.0, r.w - 2.0 * c, t], Cursor::ResizeNs),
        ("s", [c, r.h - t / 2.0, r.w - 2.0 * c, t], Cursor::ResizeNs),
        ("w", [-t / 2.0, c, t, r.h - 2.0 * c], Cursor::ResizeEw),
        ("e", [r.w - t / 2.0, c, t, r.h - 2.0 * c], Cursor::ResizeEw),
        ("nw", [-t / 2.0, -t / 2.0, c, c], Cursor::ResizeNwse),
        ("ne", [r.w - c + t / 2.0, -t / 2.0, c, c], Cursor::ResizeNesw),
        ("sw", [-t / 2.0, r.h - c + t / 2.0, c, c], Cursor::ResizeNesw),
        ("se", [r.w - 18.0, r.h - 18.0, 18.0, 18.0], Cursor::ResizeNwse),
    ];
    edges
        .into_iter()
        .map(|(edge, [x, y, w, h], cursor)| {
            let mut e = el()
                .key(format!("card-edge-{edge}-{id}"))
                .absolute(x, y)
                .size(w.max(1.0), h.max(1.0))
                .cursor(cursor)
                .on_drag(move |s: &mut AppState, d: &mut Drag, tx: &mut Tx| on_resize_drag(s, id, edge, d, tx));
            if edge == "se" {
                e = e.role("button").label(format!("Resize {}", dl::card_title(id))).help("Drag to resize").center().child(svg_icon(ICON_RESIZE, 14.0, 1.5, p.text_muted));
            }
            e
        })
        .collect()
}

/// Lays the sections out on the grid; while editing each gets its tools and resize edges.
fn dashboard(s: &AppState, sample: &Arc<MonitorSample>, priv_: &str, p: Palette, content_width: f32) -> El {
    let g = no_gpu(s);
    let width = if s.act.dash_rect[2] > 40.0 { dash_width(s) } else { (content_width - 32.0).max(1.0) };
    let placement = s.act.placement(g, width);
    let graphs = Graphs::new(s, activity_palette_key(p));
    let dragging = s.act.drag.as_ref().filter(|d| d.started).map(|d| d.id);
    let resizing = s.act.resize.as_ref().map(|r| r.id);
    let mut dash = el()
        .key("dash")
        .w_full()
        .h(placement.height)
        .on_layout(|s: &mut AppState, r| s.act.dash_rect = r);
    let mut floating: Option<El> = None;
    for &(id, r) in &placement.cards {
        if Some(id) == dragging {
            // The empty place where the section will land.
            dash = dash.child(
                el().key(format!("card-slot-{id}")).absolute(r.x, r.y).size(r.w, r.h).radius(9.0).border(1.5, p.border_strong).border_dash(5.0, 4.0).fill(with_alpha(p.accent, 0.05)),
            );
        }
        let content = card(s, id, sample, priv_, r, p, graphs);
        let mut cell = el().key(format!("card-{id}")).size(r.w, r.h).child(content);
        if s.layout_editing {
            // A layer over the content: the section moves when dragged anywhere on it.
            cell = cell.child(
                el().key(format!("card-move-{id}"))
                    .absolute(0.0, 0.0)
                    .size(r.w, r.h)
                    .radius(9.0)
                    .border(1.0, if Some(id) == resizing { p.accent } else { p.border_strong })
                    .fill(with_alpha(p.canvas, 0.08))
                    .cursor(Cursor::Grab)
                    .on_drag(move |s: &mut AppState, d: &mut Drag, tx: &mut Tx| on_move_drag(s, id, d, tx)),
            );
            cell = cell.child(row().key(format!("tools-layer-{id}")).absolute(0.0, 0.0).w(r.w).pt(7.0).pr(7.0).justify_end().child(card_tools(id, p)));
            if Some(id) != dragging {
                for h in resize_handles(id, r, p) {
                    cell = cell.child(h);
                }
            }
            if Some(id) == resizing {
                let sz = s.act.dash.size(id, g);
                let mut badge = col()
                    .key("size-badge")
                    .px(10.0)
                    .py(6.0)
                    .gap(2.0)
                    .radius(6.0)
                    .fill(p.surface_overlay)
                    .border(1.0, p.border_strong)
                    .child(text(format!("{} of 12 columns × {} rows", sz.w, sz.h)).font(fs_medium(12.0)).color(p.text));
                let edge = s.act.resize.as_ref().map(|z| z.edge).unwrap_or("se");
                if (edge.contains('s') || edge.contains('e')) && width >= NARROW_WIDTH {
                    let free = s.act.resize.as_ref().is_some_and(|z| z.free);
                    badge = badge.child(
                        text(if free { "Only this section" } else { "Hold Shift to resize only this one" }).font(fs(11.0)).color(p.text_faint),
                    );
                }
                cell = cell.child(row().absolute(0.0, 0.0).size(r.w, r.h).center().child(badge));
            }
        }
        if Some(id) == dragging {
            let d = s.act.drag.as_ref().unwrap();
            floating = Some(
                cell.absolute(d.pointer[0] - d.grab[0], d.pointer[1] - d.grab[1])
                    .shadow(10.0, 30.0, Color { r: 0.0, g: 0.0, b: 0.0, a: 0.28 })
                    .opacity(0.94),
            );
        } else {
            dash = dash.child(cell.absolute(r.x, r.y));
        }
    }
    if let Some(f) = floating {
        dash = dash.child(f);
    }
    dash
}

/// The bar above the sections while editing (Go: `#layoutBar`).
fn layout_bar(s: &AppState, p: Palette) -> El {
    let mut bar = row()
        .key("layout-bar")
        .w_full()
        .min_h(42.0)
        .pl(12.0)
        .pr(8.0)
        .py(7.0)
        .gap(10.0)
        .center_y()
        .flex_wrap()
        .radius(9.0)
        .fill(p.surface)
        .border(1.0, p.border)
        .child(text("Drag to move · drag edges to resize").font(fs(12.5)).color(p.text_muted).help("The others adjust to fit; hold Shift to resize only one"));
    let hidden: Vec<&'static str> = s.act.dash.order.iter().copied().filter(|id| s.act.dash.hidden.contains(id)).collect();
    if !hidden.is_empty() {
        let mut chips = row().key("layout-hidden").gap(6.0).center_y().flex_wrap().child(text("Hidden:").font(fs(12.0)).color(p.text_faint));
        for id in hidden {
            chips = chips.child(
                row()
                    .key(format!("reveal-{id}"))
                    .role("button")
                    .label(format!("Show {} again", dl::card_title(id)))
                    .help("Show this section again")
                    .focusable(true)
                    .h(24.0)
                    .pl(6.0)
                    .pr(9.0)
                    .gap(4.0)
                    .center_y()
                    .radius(6.0)
                    .border(1.0, p.border_strong)
                    .border_dash(3.0, 2.0)
                    .hover(p.hover)
                    .on_press(move |s: &mut AppState| reveal_card(s, id))
                    .child(icons::plus(13.0, p.text_muted))
                    .child(text(dl::card_title(id)).font(fs(12.0)).color(p.text)),
            );
        }
        bar = bar.child(chips);
    }
    let reset = row()
        .key("layout-reset")
        .role("button")
        .label("Reset")
        .focusable(true)
        .h(26.0)
        .px(9.0)
        .center_y()
        .radius(6.0)
        .hover(p.hover)
        .on_press(reset_layout)
        .child(text("Reset").font(fs_medium(12.0)).color(p.text));
    let done = row()
        .key("layout-done")
        .role("button")
        .label("Done")
        .focusable(true)
        .h(26.0)
        .px(9.0)
        .center_y()
        .radius(6.0)
        .fill(p.accent)
        .hover(p.accent_hover)
        .on_press(|s: &mut AppState| {
            cancel_layout_gesture(s);
            s.layout_editing = false;
        })
        .child(text("Done").font(fs_bold(12.0)).color(p.accent_fg));
    bar.child(el().key("layout-bar-space").grow(1.0)).child(reset).child(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn span_flips_past_the_opposite_edge() {
        // Growing the bottom edge of rows 3..9 to line 11.
        assert_eq!(span_axis(1, 3, 9, 11, 3, 24, i32::MAX), (3, 11));
        // Dragged above its top: it grows upward from the top edge instead.
        assert_eq!(span_axis(1, 3, 9, 1, 3, 24, i32::MAX), (1, 6));
        // Left edge dragged right shrinks to the smallest at most.
        assert_eq!(span_axis(-1, 0, 6, 5, 3, 12, 12), (3, 6));
        assert_eq!(span_axis(0, 2, 4, 9, 1, 12, 12), (2, 4));
    }

    #[test]
    fn core_layout_prefers_wide_graphs() {
        let (cols, rows, w, h) = core_layout(560.0, 8, 200.0).unwrap();
        assert_eq!(cols * rows >= 8, true);
        assert!(w / h > 1.0, "{cols}x{rows} {w}x{h}");
        assert!(core_layout(100.0, 64, 30.0).is_none());
    }

    #[test]
    fn fast_traces_smooth_noise_and_keep_completed_segments_when_scrolling() {
        use crate::backend::monitor::MonitorHistoryRing;
        use crate::ui::activity_state::push_ring;

        let base = 1_700_000_000_000;
        let mut ring = MonitorHistoryRing::default();
        let sample = |ms: i64, value: f32| MonitorSample {
            timestamp_ms: base + ms,
            cpu_pct: value,
            per_core: vec![value],
            ..Default::default()
        };
        for i in 0..=600 {
            let value = if (350..380).contains(&i) || i % 2 == 1 { 100.0 } else { 0.0 };
            push_ring(&mut ring, &sample(i * 100, value));
        }
        let before = spark_points(&ring.times, &ring.cpu, 600.0, |v| v);
        assert_eq!(ring.cpu, ring.per_core[0]);
        assert!(before.iter().filter(|p| (50.0..340.0).contains(&p[0])).all(|p| (45.0..55.0).contains(&p[1])));
        assert!(before.iter().any(|p| p[1] > 95.0), "a sustained load must remain visible");

        // A jittered tick moves the window by 137 ms. Changing the width at
        // the same time must not change the readings chosen for old segments.
        push_ring(&mut ring, &sample(60_137, 100.0));
        let after = spark_points(&ring.times, &ring.cpu, 300.0, |v| v);
        for &[x, y] in &before[1..before.len() - 1] {
            let expected = (x - 1.37) / 2.0;
            assert!(after.iter().any(|p| (p[0] - expected).abs() < 0.001 && p[1] == y), "{x}, {y}");
        }
        let (i, x, _) = hover_sample(&ring.times, ring.cpu.len(), 30_287, 300.0).unwrap();
        assert!(after.contains(&[x, ring.cpu[i]]), "the hover marker lies on the trace");

        push_ring(&mut ring, &sample(70_137, 0.0));
        assert_eq!(ring.cpu.back(), Some(&0.0), "do not smooth across long gaps");
    }

    #[test]
    fn activity_charts_always_span_one_minute_across_refresh_rates() {
        use crate::backend::monitor::MonitorHistoryRing;

        // 10 Hz (0.1 s) over 65 seconds retains the full 60-second window (not just 6 seconds).
        let mut fast = MonitorHistoryRing::default();
        let base = 1_700_000_000_000i64;
        for i in 0..650 {
            fast.push(&MonitorSample {
                timestamp_ms: base + i * 100,
                cpu_pct: (i % 100) as f32,
                per_core: vec![(i % 100) as f32; 4],
                ..Default::default()
            });
        }
        let span = fast.times.back().unwrap() - fast.times.front().unwrap();
        assert!((60_000..=60_200).contains(&span), "expected ~60s retained at 0.1s, got {span} ms");
        assert!(fast.cpu.len() >= 600 && fast.cpu.len() <= 605, "len={}", fast.cpu.len());
        let fast_pts = spark_points(&fast.times, &fast.cpu, 600.0, |v| v);
        assert!((fast_pts[0][0] - 0.0).abs() < 1e-3, "left edge should align at 0: {:?}", fast_pts[0]);
        assert!((fast_pts.last().unwrap()[0] - 600.0).abs() < 1e-3, "right edge should align at w");
        assert!(fast_pts.len() <= 240, "dense 10 Hz curve should decimate for 60 FPS: {}", fast_pts.len());

        // 6 seconds of 0.1 s samples occupy only the rightmost 10% of the 60-second chart,
        // matching 6 seconds of 1 s samples (update speed does not change chart travel speed).
        let mut six_sec_fast = MonitorHistoryRing::default();
        for i in 0..=60 {
            six_sec_fast.push(&MonitorSample {
                timestamp_ms: base + i * 100,
                cpu_pct: 50.0,
                ..Default::default()
            });
        }
        let mut six_sec_1s = MonitorHistoryRing::default();
        for i in 0..=6 {
            six_sec_1s.push(&MonitorSample {
                timestamp_ms: base + i * 1000,
                cpu_pct: 50.0,
                ..Default::default()
            });
        }
        let p_fast = spark_points(&six_sec_fast.times, &six_sec_fast.cpu, 600.0, |v| v);
        let p_1s = spark_points(&six_sec_1s.times, &six_sec_1s.cpu, 600.0, |v| v);
        assert!((p_fast[0][0] - 540.0).abs() < 0.5, "6s of 0.1s data should start at 90% width: {}", p_fast[0][0]);
        assert!((p_1s[0][0] - 540.0).abs() < 0.5, "6s of 1s data should start at 90% width: {}", p_1s[0][0]);

        // Hover at the midpoint always resolves ~30 seconds ago regardless of sampling rate.
        let (_, hx, age) = hover_sample(&fast.times, fast.cpu.len(), 30_000, 600.0).unwrap();
        assert!((hx - 300.0).abs() < 2.0, "hx={hx}");
        assert!((age - 30_000).abs() <= 100, "age={age}");
        // Hovering in the empty left area before the first recorded sample shows nothing.
        assert!(hover_sample(&six_sec_fast.times, six_sec_fast.cpu.len(), 30_000, 600.0).is_none());
    }

    #[test]
    #[ignore = "profiles Activity 10 Hz CPU frame cost"]
    fn profile_activity_fast_cpu_frames() {
        use crate::backend::monitor::{MonitorSample, MonitorStatus, ProcessSample};
        use rune::render::cpu_boot::{CpuPainter, Scene, Target};
        use rune::render::Kind;
        use std::time::Instant;

        let mut state = AppState::default();
        state.active_tab = crate::ui::state::ViewTab::Activity;
        state.machine_tab = MachineTab::Local;
        state.settings.activity_refresh_ms = 100;
        state.settings.sidebar_open = false;
        state.act.dash.hidden.insert("mem");
        state.act.dash.hidden.insert("gpu");
        state.act.dash.hidden.insert("net");
        state.local.monitor_running = true;
        let base = 1_700_000_000_000i64;
        let procs: Vec<ProcessSample> = (0..256)
            .map(|i| ProcessSample {
                pid: 100 + i,
                name: format!("proc_{i}.exe"),
                user: "khalil".into(),
                cpu_pct: (i % 20) as f32,
                mem_bytes: (10 + i as u64) << 20,
                start_time: 1000 + i as u64,
                own: true,
                cmd: format!(r"C:\Program Files\App{i}\proc_{i}.exe"),
                ..Default::default()
            })
            .collect();
        let make = |tick: i64| {
            let mut per_core = Vec::with_capacity(8);
            for core in 0..8 {
                let phase = tick as f32 * 0.08 + core as f32 * 0.6;
                per_core.push((35.0 + 30.0 * phase.sin()).clamp(0.0, 100.0));
            }
            let cpu = per_core.iter().sum::<f32>() / 8.0;
            Arc::new(MonitorSample {
                timestamp_ms: base + tick * 100,
                uptime_secs: 100_000 + (tick / 10) as u64,
                cpu_brand: "AMD Ryzen 5 3400G".into(),
                cpu_pct: cpu,
                cpu_user_pct: cpu * 0.6,
                cpu_kernel_pct: cpu * 0.4,
                per_core,
                mem_total: 16 << 30,
                mem_used: 13 << 30,
                mem_available: 3 << 30,
                gpus: vec![crate::backend::monitor::GpuSample::new(
                    "NVIDIA",
                    "NVIDIA Quadro K2200",
                    Some(15.0 + ((tick % 20) as f64)),
                    Some((974u64 << 20) as f64),
                    Some((4096u64 << 20) as f64),
                    Some(48.0),
                    Some(22.0),
                )],
                net_rx_bps: 44_000.0 + (tick % 10) as f64 * 1000.0,
                net_tx_bps: 900_000.0,
                interfaces: vec![crate::backend::monitor::NetIfaceSample {
                    name: "Ethernet".into(),
                    rx_bps: 44_000.0,
                    tx_bps: 900_000.0,
                    total_rx: 1 << 30,
                    total_tx: 2 << 30,
                }],
                total_process_count: procs.len(),
                processes: procs.clone(),
                processes_complete: true,
                ..Default::default()
            })
        };
        // Fill a full 60 seconds (600 samples at 10 Hz)
        for tick in 0..600 {
            let s = make(tick);
            crate::ui::activity_state::push_ring(&mut state.local.monitor_ring, &s);
            state.local.monitor_sample = Some(s);
            state.local.mon.display_revision = tick as u64 + 1;
            state.local.mon.last_seq = tick as u64 + 1;
        }

        let (w, h) = (1920u32, 1080u32);
        let mut rt = rune::Runtime::new(state, crate::ui::view, (w as f32, h as f32), rune::Env::new(true, 1.0));
        let mut painter = CpuPainter::new(6);
        let mut buf = vec![0u8; (w * h * 4) as usize];

        // Frame 1 + layout settle
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        painter.fill_masks(&mut rt.text.atlas);
        let scene = Scene::new(&rt.instances, &rt.text.atlas, &rt.images, (w, h), rt.clear_color())
            .srgb_blend(rt.srgb_blend());
        let first = painter.paint(&scene, &mut Target::new(&mut buf, w, h)).expect("cpu paint");
        eprintln!(
            "Frame 1: instances={}, dirty={}/{}, bin={:.2}ms hash={:.2}ms raster={:.2}ms total={:.2}ms",
            rt.instances.len(),
            first.dirty_tiles,
            first.tiles,
            first.report.bin_ns as f64 / 1e6,
            first.hash_ns as f64 / 1e6,
            first.report.raster_ns as f64 / 1e6,
            first.report.total_ns as f64 / 1e6,
        );

        let (mut rects, mut glyphs, mut segs, mut tris, mut imgs, mut other) = (0usize, 0, 0, 0, 0, 0);
        for inst in &rt.instances {
            match inst.kind() {
                Some(Kind::Rect) => rects += 1,
                Some(Kind::Glyph) => glyphs += 1,
                Some(Kind::Segment) => segs += 1,
                Some(Kind::Triangle) => tris += 1,
                Some(Kind::Image) => imgs += 1,
                _ => other += 1,
            }
        }
        eprintln!("Instance breakdown: Rect={rects} Glyph={glyphs} Segment={segs} Triangle={tris} Image={imgs} Other={other}");

        let iters = 20usize;
        let (mut sum_apply_ms, mut sum_frame_ms, mut sum_paint_ms, mut sum_bin_ms, mut sum_hash_ms, mut sum_raster_ms, mut sum_dirty) =
            (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0usize);
        for i in 0..iters {
            let tick = 600 + i as i64;
            let sample = make(tick);
            let t0 = Instant::now();
            rt.update(|state, _| {
                state.apply_monitor_status(
                    MachineTab::Local,
                    MonitorStatus {
                        running: true,
                        seq: tick as u64 + 1,
                        sample: Some(sample),
                        ..Default::default()
                    },
                );
            });
            sum_apply_ms += t0.elapsed().as_secs_f64() * 1000.0;

            let t1 = Instant::now();
            rt.frame(0.1);
            sum_frame_ms += t1.elapsed().as_secs_f64() * 1000.0;

            let t2 = Instant::now();
            painter.fill_masks(&mut rt.text.atlas);
            let scene = Scene::new(&rt.instances, &rt.text.atlas, &rt.images, (w, h), rt.clear_color())
                .srgb_blend(rt.srgb_blend());
            let painted = painter.paint(&scene, &mut Target::new(&mut buf, w, h)).expect("cpu paint");
            sum_paint_ms += t2.elapsed().as_secs_f64() * 1000.0;
            sum_bin_ms += painted.report.bin_ns as f64 / 1e6;
            sum_hash_ms += painted.hash_ns as f64 / 1e6;
            sum_raster_ms += painted.report.raster_ns as f64 / 1e6;
            sum_dirty += painted.dirty_tiles;
        }
        let n = iters as f64;
        eprintln!("=== Activity 10 Hz steady-state (1920x1080, avg over {iters} frames) ===");
        eprintln!("  apply_monitor_status: {:6.3} ms", sum_apply_ms / n);
        eprintln!("  rt.frame (view+lay):  {:6.3} ms", sum_frame_ms / n);
        eprintln!("  cpu paint wall:       {:6.3} ms (bin={:.3}ms hash={:.3}ms raster={:.3}ms dirty={:.0}/{})",
            sum_paint_ms / n, sum_bin_ms / n, sum_hash_ms / n, sum_raster_ms / n, sum_dirty as f64 / n, first.tiles);
        eprintln!("  est wall/tick:        {:6.3} ms (NOTE: raster runs across up to 6 CPU threads!)",
            (sum_apply_ms + sum_frame_ms + sum_paint_ms) / n);
    }
}
