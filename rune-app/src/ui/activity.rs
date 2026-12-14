//! The Activity tab, as the original's `#activity` view (`ui/monitor.js` and `ui/layout.js`):
//! the machine's name, privilege and uptime, the notice bar, then the sections in a grid of 12
//! columns: four tiles with the last minute drawn as a line (CPU, memory, GPU, network), the
//! processor with a graph per logical processor (or a heat map past 32), memory with standby
//! or cache and the commit charge, each GPU, each network interface, and the processes.
//! In edit mode (the layout button) sections are dragged to move, resized from any edge or
//! corner, hidden and shown again; see `activity_layout` for how the others adjust.

use crate::backend::monitor::{MonitorSample, ProcessSample, SPARK_LEN};
use crate::format::{format_bytes, format_count, format_duration, format_rate};
use crate::theme::{Palette, with_alpha};
use crate::ui::activity_layout::{
    self as dl, DASH_GAP, DASH_MAX_ROWS, DASH_ROW, DashState, Engine, NARROW_WIDTH, Pos, Rect, Sizes, Sz,
};
use crate::ui::activity_state::{
    NoticeKind, can_end, can_free_cache, end_reason, gpu_average, on_windows, press_sort, privilege_info, privilege_of,
    sorted_processes,
};
use crate::ui::icons;
use crate::ui::state::{AppState, MachineTab, ProcSortCol};
use crate::ui::{fs, fs_bold, fs_medium, h_div};
use rune::{
    Color, Cursor, Drag, El, GrowthSpec, Key, LineCap, Phase, ScrollSpec, Shape, ShapeGradient, Tx, canvas, col, el, row,
    text, text_input,
};
use std::borrow::Cow;
use std::rc::Rc;

fn svg_icon(d: &str, size: f32, width: f32, color: Color) -> El {
    canvas(Shape::new().view_box(16.0, 16.0).stroke_svg(d, width, LineCap::Round, color)).size(size, size)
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

/// A line over the last minute, newest on the right, with a faint midline. One series gets a
/// shaded area under it.
#[allow(clippy::too_many_arguments)]
fn spark(series: &[(&[f32], Color)], max: f32, w: f32, h: f32, border: Color, hover: Option<usize>, faint: Color, surface: Color) -> El {
    let w = w.max(8.0);
    let h = h.max(8.0);
    let mut shape = Shape::new().view_box(w, h);
    let mid = (h * 0.5).round() + 0.5;
    let mut x = 0.0f32;
    while x < w {
        shape = shape.line([x, mid], [(x + 2.0).min(w), mid], 1.0, LineCap::Butt, border);
        x += 5.0;
    }
    let step = w / (SPARK_LEN - 1) as f32;
    let y = |v: f32| h - 1.5 - (v / max.max(1e-6)).clamp(0.0, 1.0) * (h - 6.0);
    let single = series.len() == 1;
    for (vals, color) in series {
        if vals.len() < 2 {
            continue;
        }
        let off = SPARK_LEN.saturating_sub(vals.len());
        let line: Vec<[f32; 2]> = vals.iter().enumerate().map(|(i, v)| [(off + i) as f32 * step, y(*v)]).collect();
        if single {
            let mut area = Vec::with_capacity(line.len() + 2);
            area.push([line[0][0], h]);
            area.extend(line.iter().copied());
            area.push([line[line.len() - 1][0], h]);
            shape = shape.fill_gradient(area, ShapeGradient::vertical(with_alpha(*color, 0.26), with_alpha(*color, 0.0)));
        }
        shape = shape.stroke(line, 1.5, *color);
    }
    if let Some(i) = hover {
        let hx = i as f32 * step;
        shape = shape.line([hx + 0.5, 0.0], [hx + 0.5, h], 1.0, LineCap::Butt, faint);
        for (vals, color) in series {
            let off = SPARK_LEN.saturating_sub(vals.len());
            if i >= off && i - off < vals.len() {
                let vy = y(vals[i - off]);
                shape = shape.rounded_rect([hx - 4.5, vy - 4.5, 9.0, 9.0], 4.5, surface).rounded_rect([hx - 3.5, vy - 3.5, 7.0, 7.0], 3.5, *color);
            }
        }
    }
    canvas(shape).size(w, h)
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

struct TileSpec<'a> {
    id: &'static str,
    icon: El,
    title: &'static str,
    big: El,
    sub: String,
    series: Vec<(&'a [f32], Color)>,
    max: f32,
    fmt: Box<dyn Fn(&[Option<f32>]) -> String + 'a>,
}

fn tile(s: &AppState, t: TileSpec, r: Rect, p: Palette) -> El {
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
    let hover = s.act.spark_hover.filter(|(k, _)| *k == id).map(|(_, i)| i);
    let chart = spark(&t.series, t.max, sw, sh, p.border, hover, p.text_faint, p.surface);
    let mut spark_box = el()
        .key(format!("spark-{id}"))
        .w(sw)
        .h(sh)
        .child(chart)
        .on_pointer_move_local(move |s: &mut AppState, e, _| {
            let step = e.w.max(1.0) / (SPARK_LEN - 1) as f32;
            let i = ((e.x / step).round() as i64).clamp(0, SPARK_LEN as i64 - 1) as usize;
            s.act.spark_hover = Some((id, i));
        })
        .on_hover_change(move |s: &mut AppState, inside, _| {
            if !inside && s.act.spark_hover.is_some_and(|(k, _)| k == id) {
                s.act.spark_hover = None;
            }
        });
    if let Some(i) = hover {
        let n = t.series.first().map(|(v, _)| v.len()).unwrap_or(0);
        let off = SPARK_LEN.saturating_sub(n);
        if i >= off {
            let vals: Vec<Option<f32>> = t
                .series
                .iter()
                .map(|(v, _)| {
                    let o = SPARK_LEN.saturating_sub(v.len());
                    (i >= o).then(|| v.get(i - o).copied()).flatten()
                })
                .collect();
            let ago = SPARK_LEN - 1 - i;
            let label = format!("{} · {}", (t.fmt)(&vals), if ago > 0 { format!("{ago} s ago") } else { "now".into() });
            let est = label.chars().count() as f32 * 6.2 + 16.0;
            let x = (i as f32 * sw / (SPARK_LEN - 1) as f32 - est / 2.0).clamp(2.0, (sw - est - 2.0).max(2.0));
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

fn cores_view(ring: &[std::collections::VecDeque<f32>], w: f32, h: f32, p: Palette) -> El {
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
                let vals: Vec<f32> = ring[i].iter().copied().collect();
                let now = vals.last().copied().unwrap_or(0.0);
                let top = if ch >= 52.0 { 22.0 } else { 18.0 };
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
                        .child(spark(&[(&vals, p.chart1)], 100.0, cw - 2.0, ch - top - 2.0, p.border, None, p.text_faint, p.surface)),
                );
                i += 1;
            }
            grid = grid.child(r);
        }
        return grid;
    }
    // A heat map: one thin row per core, the last minute across, brighter when busier.
    let (left, top, bottom) = (58.0, 30.0, 20.0);
    let rowh = ((h - top - bottom) / n as f32).clamp(0.5, 10.0);
    let (mx, mw, mh) = (left, w - left, n as f32 * rowh);
    let mut shape = Shape::new().view_box(w, top + mh + bottom);
    let cell = mw / SPARK_LEN as f32;
    for (i, q) in ring.iter().enumerate() {
        let off = SPARK_LEN.saturating_sub(q.len());
        for t in 0..SPARK_LEN {
            let c = if t < off { p.surface_raised } else { mix(p.surface_raised, p.chart1, heat_shade(q[t - off] / 100.0)) };
            shape = shape.rect([mx + t as f32 * cell, top + i as f32 * rowh, cell + 0.5, rowh + 0.25], c);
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
    let mut layer = el().key("core-heat").size(w, top + mh + bottom).child(canvas(shape).size(w, top + mh + bottom));
    let label = |t: String, x: f32, y: f32, c: Color| text(t).font(fs_medium(10.5)).color(c).absolute(x, y);
    layer = layer
        .child(label(format!("{n} logical processors"), 0.0, top / 2.0 - 9.0, p.text_muted))
        .child(label("0%".into(), kx - 22.0, top / 2.0 - 9.0, p.text_faint))
        .child(label("100%".into(), kx + 86.0, top / 2.0 - 9.0, p.text_faint))
        .child(label("1 min ago".into(), mx, top + mh + 3.0, p.text_faint))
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

fn proc_row(p: &ProcessSample, priv_: &str, pal: Palette) -> El {
    let ok = can_end(p, priv_);
    let pid = p.pid;
    let name = if p.cmd.is_empty() { p.name.clone() } else { p.cmd.clone() };
    let mut name_col = col().grow(1.0).min_w(0.0).gap(1.0).child(text(p.name.clone()).font(fs(12.5)).color(pal.text).truncate());
    if !p.cmd.is_empty() {
        name_col = name_col.child(text(p.cmd.clone()).font(fs(10.5)).color(pal.text_faint).truncate());
    }
    let (pe, pf) = (p.clone(), p.clone());
    let mut end = small_btn(format!("end-{pid}"), "End", ok, false, pal).help(end_reason(p, priv_, false));
    let mut kill = small_btn(format!("kill-{pid}"), "Force end", ok, true, pal).help(end_reason(p, priv_, true));
    if ok {
        end = end.on_press(move |s: &mut AppState| s.ask_end_process(&pe, false));
        kill = kill.on_press(move |s: &mut AppState| s.ask_end_process(&pf, true));
    }
    row()
        .key(format!("proc-{pid}"))
        .w_full()
        .h(40.0)
        .px(14.0)
        .gap(10.0)
        .center_y()
        .hover(pal.hover)
        .help(name)
        .child(name_col)
        .child(text(format!("{pid}")).font(fs(12.0)).color(pal.text_muted).w(COL_PID))
        .child(text(if p.user.is_empty() { "–".into() } else { p.user.clone() }).font(fs(12.0)).color(pal.text_muted).w(COL_USER).truncate())
        .child(text(format!("{:.1}%", p.cpu_pct)).font(fs(12.0)).color(pal.text).w(COL_CPU))
        .child(text(format_bytes(p.mem_bytes)).font(fs(12.0)).color(pal.text).w(COL_MEM))
        .child(row().w(COL_ACT).gap(6.0).center_y().child(end).child(kill))
}

fn processes(s: &AppState, sample: &MonitorSample, priv_: &str, p: Palette) -> El {
    let list: Vec<ProcessSample> = sorted_processes(sample, &s.proc_filter_edit.text, s.proc_sort, s.proc_sort_desc).into_iter().cloned().collect();
    let filter_box = row()
        .w(230.0)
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
        );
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
        .child(el().w(COL_ACT));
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
        let keys = rows.clone();
        let privs = priv_.to_string();
        let version: u64 = rows.iter().fold(rows.len() as u64, |h, r| h.wrapping_mul(31).wrapping_add(r.pid as u64 ^ r.start_time));
        col().key(PROC_SCROLL).scroll(ScrollSpec::default()).w_full().grow(1.0).min_h(0.0).child(
            col()
                .key("proc-rows")
                .w_full()
                .growth(GrowthSpec::default())
                // The rows reorder on every sample and on every sort: anchoring would follow the row
                // that was on top down the list, away from the busiest processes.
                .no_scroll_anchor()
                .virtual_rows_version(version)
                .virtual_rows(
                    rows.len(),
                    41.0,
                    move |_: &AppState, i| Cow::Owned(format!("p{}:{}", keys[i].pid, keys[i].start_time)),
                    move |s: &AppState, i| {
                        let pal = s.current_palette();
                        col().w_full().child(proc_row(&rows[i], &privs, pal)).child(h_div(pal.border))
                    },
                ),
        )
    };
    let count = format!("Top {} of {}", format_count(sample.processes.len()), format_count(sample.total_process_count.max(sample.processes.len())));
    panel(
        icons::list(15.0, p.text_faint),
        "Processes",
        Some(count),
        Some(filter_box),
        col().w_full().child(head).child(h_div(p.border)).child(body),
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
            if !m.load_avg.is_empty() {
                parts.push(format!("load {}", m.load_avg.iter().map(|v| format!("{v:.2}")).collect::<Vec<_>>().join(" ")));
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

    let mut actions = row().gap(2.0).center_y();
    let elevated_known = hello.map(|h| h.privilege != "none").unwrap_or(s.is_elevated);
    if cfg!(windows) && local && !elevated_known && (hello.is_none() || on_windows(hello)) {
        actions = actions.child(
            icon_btn("btn-act-elevate", "Restart as administrator", icons::shield(15.0, p.text_muted), p)
                .help("Restart as administrator to end any process and free the cache. Current results are not kept.")
                .on_press(|s: &mut AppState| s.restart_elevated()),
        );
    }
    if ws.monitor_sample.is_some() && !s.layout_editing {
        actions = actions.child(
            icon_btn("btn-layout", "Customize layout", icons::layout(15.0, p.text_muted), p)
                .help("Customize: move, resize or hide sections")
                .on_press(|s: &mut AppState| s.layout_editing = true),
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

    let mut heading = col().grow(1.0).min_w(0.0).gap(2.0).child(text(title).font(fs_bold(16.0)).color(p.text).truncate()).child(
        text(sub).key("act-sub").font(fs(12.0)).color(p.text_muted).truncate(),
    );
    if hello.is_some() || local {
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
        heading = heading.child(text(label).help(detail).key("act-privilege").font(fs(11.5)).color(p.text_muted).truncate());
    }
    let head = row().w_full().px(16.0).pt(14.0).pb(6.0).gap(10.0).center_y().child(heading).child(actions);

    let mut content = col().w_full().px(16.0).py(10.0).gap(12.0);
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

/// Builds one section's content for its rectangle.
fn card(s: &AppState, id: &'static str, sample: &MonitorSample, priv_: &str, r: Rect, p: Palette) -> El {
    let ws = s.active_ws();
    let ring = &ws.monitor_ring;
    let hello = ws.mon.hello.as_ref();
    let win = on_windows(hello);
    let mem_pct = if sample.mem_total > 0 { 100.0 * sample.mem_used as f32 / sample.mem_total as f32 } else { 0.0 };
    let cpu: Vec<f32> = ring.cpu.iter().copied().collect();
    let mem: Vec<f32> = ring.mem.iter().copied().collect();
    let gpu: Vec<f32> = ring.gpu.iter().copied().collect();
    let rx: Vec<f32> = ring.net_rx.iter().copied().collect();
    let tx: Vec<f32> = ring.net_tx.iter().copied().collect();
    match id {
        "tile-cpu" => {
            let load = sample.load_avg.first().map(|l| format!(" · load {l:.2}")).unwrap_or_default();
            let unit = if win || hello.is_none() && cfg!(windows) { "logical processors" } else { "cores" };
            tile(
                s,
                TileSpec {
                    id,
                    icon: icons::cpu(15.0, p.text_faint),
                    title: "CPU",
                    big: text(pct0(sample.cpu_pct)).font(fs_bold(18.0)).color(p.text),
                    sub: format!("{} {unit}{load}", sample.per_core.len()),
                    series: vec![(&cpu, p.chart1)],
                    max: 100.0,
                    fmt: Box::new(|v| pct0_opt(v[0])),
                },
                r,
                p,
            )
        }
        "tile-mem" => tile(
            s,
            TileSpec {
                id,
                icon: icons::mem(15.0, p.text_faint),
                title: "Memory",
                big: text(pct0(mem_pct)).font(fs_bold(18.0)).color(p.text),
                sub: format!("{} of {} in use", format_bytes(sample.mem_used), format_bytes(sample.mem_total)),
                series: vec![(&mem, p.chart1)],
                max: 100.0,
                fmt: Box::new(|v| pct0_opt(v[0])),
            },
            r,
            p,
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
                s,
                TileSpec {
                    id,
                    icon: icons::gpu(15.0, p.text_faint),
                    title: "GPU",
                    big: text(if gpus.is_empty() { "None".into() } else { pct0_opt(g) }).font(fs_bold(18.0)).color(p.text),
                    sub,
                    series: vec![(&gpu, p.chart1)],
                    max: 100.0,
                    fmt: Box::new(move |v| if any_util { pct0_opt(v[0]) } else { "No data".into() }),
                },
                r,
                p,
            )
        }
        "tile-net" => {
            let net_max = rx.iter().chain(tx.iter()).copied().fold(1024.0f32, f32::max);
            let big = row()
                .min_w(0.0)
                .gap(8.0)
                .center_y()
                .child(row().gap(2.0).center_y().help("Download (in)").child(text("↓").font(fs_bold(13.0)).color(p.chart1)).child(text(format_rate(sample.net_rx_bps)).font(fs_bold(12.5)).color(p.text)))
                .child(row().gap(2.0).center_y().help("Upload (out)").child(text("↑").font(fs_bold(13.0)).color(p.chart2)).child(text(format_rate(sample.net_tx_bps)).font(fs_bold(12.5)).color(p.text)));
            tile(
                s,
                TileSpec {
                    id,
                    icon: icons::net(15.0, p.text_faint),
                    title: "Network",
                    big,
                    sub: format!("{} interfaces", sample.interfaces.len()),
                    series: vec![(&rx, p.chart1), (&tx, p.chart2)],
                    max: net_max,
                    fmt: Box::new(|v| {
                        format!("In {} · Out {}", format_rate(v[0].unwrap_or(0.0) as f64), format_rate(v.get(1).copied().flatten().unwrap_or(0.0) as f64))
                    }),
                },
                r,
                p,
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
            let body = col().w_full().padding(14.0).gap(14.0).child(kv_row(kvs)).child(cores_view(&ring.per_core, cw, ch, p));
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
            panel(icons::net(15.0, p.text_faint), "Network interfaces", None, None, body.scroll(ScrollSpec::default()), p)
        }
        _ => processes(s, sample, priv_, p),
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
fn dashboard(s: &AppState, sample: &MonitorSample, priv_: &str, p: Palette, content_width: f32) -> El {
    let g = no_gpu(s);
    let width = if s.act.dash_rect[2] > 40.0 { dash_width(s) } else { (content_width - 32.0).max(1.0) };
    let ids = visible_cards(s);
    let (rects, height) = dl::place(&s.act.dash, &ids, g, width);
    let dragging = s.act.drag.as_ref().filter(|d| d.started).map(|d| d.id);
    let resizing = s.act.resize.as_ref().map(|r| r.id);
    let mut dash = el()
        .key("dash")
        .w_full()
        .h(height)
        .on_layout(|s: &mut AppState, r| s.act.dash_rect = r);
    let mut floating: Option<El> = None;
    for id in &ids {
        let id = *id;
        let Some(r) = rects.get(id).copied() else { continue };
        if Some(id) == dragging {
            // The empty place where the section will land.
            dash = dash.child(
                el().key(format!("card-slot-{id}")).absolute(r.x, r.y).size(r.w, r.h).radius(9.0).border(1.5, p.border_strong).border_dash(5.0, 4.0).fill(with_alpha(p.accent, 0.05)),
            );
        }
        let content = card(s, id, sample, priv_, r, p);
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
}
