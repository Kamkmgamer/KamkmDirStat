//! Look changes (theme, mode, a saved or imported theme) open as a circle from the press, as
//! `ui/transition.js` does in the web UI: the new look grows from the press point (the focused
//! control's centre for a keyboard change) over 460 ms until it covers the window, while the old
//! look stays outside it, and a thin white ring on the circle's edge fades as it grows.
//!
//! Rune can't draw the old look again once the state has changed (the treemaps are redrawn in the
//! new palette), so a change waits for a picture of the window as it is (`Tx::capture_frame`),
//! then happens, and that picture is laid over the new look with a growing round hole cut through
//! it (`El::cutout_circle`). With reduced motion, outside a real window, or when the picture
//! can't be had in time, the change happens at once.
//!
//! On Windows the window is drawn on the CPU, which redraws only the tiles whose drawing changed
//! since the frame before. One window-sized picture with a hole, or one round border the size of
//! the circle, changes every tile every frame (about 50 ms a frame at 1320 x 850 points). So the
//! picture is cut into squares, and only the squares on the circle's edge change from frame to
//! frame, and the ring is drawn as short straight lines, each in the few tiles it crosses.

use crate::settings::Renderer;
use crate::ui::state::AppState;
use rune::{Color, CaptureError, Cx, El, FramePixels, Pixels, Shape, Tx, canvas, el};
use std::cell::Cell;
use std::time::Duration;

/// How long the circle takes to cover the window, in seconds.
pub const DURATION: f64 = 0.46;
/// How long a change waits for its picture of the old look before it happens without one.
const CAPTURE_TIMEOUT: f64 = 0.5;
/// The ring on the circle's edge: its width in points and its starting opacity.
const RING_WIDTH: f32 = 2.0;
const RING_ALPHA: f32 = 0.7;
/// The side of the squares the old look is cut into, in points. A multiple of 4, so their edges
/// fall on whole pixels at 100, 125, 150, 175 and 200 % scale.
const SQUARE: f32 = 32.0;
/// The longest straight line in the ring, in points.
const RING_STEP: f32 = 6.0;

/// The reveal's state, kept in `AppState::reveal`.
#[derive(Default)]
pub struct Reveal {
    /// Whether changes reveal at all: set for a real window, whose renderer answers frame
    /// captures. Off for the tests' bare runtimes and headless snapshots.
    pub enabled: bool,
    /// The OS asks for reduced motion (read by the view, as handlers can't).
    reduced_motion: Cell<bool>,
    /// The window's size in points, as the view last saw it.
    window: Cell<(f32, f32)>,
    seq: u64,
    pending: Option<Pending>,
    run: Option<Run>,
}

/// A change waiting for its picture of the old look.
struct Pending {
    id: u64,
    origin: Option<[f32; 2]>,
    /// The frame clock when `poll` first saw it.
    asked_at: Option<f64>,
    change: Box<dyn FnOnce(&mut AppState)>,
}

/// A circle growing over the old look's picture.
struct Run {
    origin: [f32; 2],
    /// The radius that covers the whole window from `origin`.
    radius: f32,
    old: Old,
    started: Option<f64>,
    /// Eased progress, 0 to 1.
    eased: f32,
}

/// The picture of the old look: whole on the GPU (or when the screen's scale would put the
/// squares' edges between pixels), and cut into squares on the CPU renderer.
enum Old {
    Whole(Pixels),
    Squares(Vec<Square>),
}

/// A square of the old look: its top-left corner and size in points, and its pixels.
struct Square {
    at: [f32; 2],
    size: [f32; 2],
    pixels: Pixels,
}

/// Cuts a `width` x `height` picture taken at `scale` into squares of `SQUARE` points (the last
/// in each row and column smaller), or `None` when a square's side isn't a whole number of
/// pixels.
fn squares(width: u32, height: u32, scale: f32, rgba: &[u8]) -> Option<Vec<Square>> {
    let side = SQUARE * scale;
    if !(side >= 1.0) || (side - side.round()).abs() > 1e-3 || rgba.len() != width as usize * height as usize * 4 {
        return None;
    }
    let squares = cut(width, height, side.round() as u32, rgba)
        .into_iter()
        .map(|([x0, y0, w, h], data)| {
            let pixels = Pixels::new();
            pixels.set(w, h, data);
            Square { at: [x0 as f32 / scale, y0 as f32 / scale], size: [w as f32 / scale, h as f32 / scale], pixels }
        })
        .collect();
    Some(squares)
}

/// A `width` x `height` RGBA picture cut into `side`-pixel squares, row by row: each square's
/// left, top, width and height in pixels, and its pixels.
fn cut(width: u32, height: u32, side: u32, rgba: &[u8]) -> Vec<([u32; 4], Vec<u8>)> {
    let mut out = Vec::with_capacity(width.div_ceil(side) as usize * height.div_ceil(side) as usize);
    for y0 in (0..height).step_by(side as usize) {
        let h = side.min(height - y0);
        for x0 in (0..width).step_by(side as usize) {
            let w = side.min(width - x0);
            let mut data = Vec::with_capacity(w as usize * h as usize * 4);
            for y in y0..y0 + h {
                let row = (y as usize * width as usize + x0 as usize) * 4;
                data.extend_from_slice(&rgba[row..row + w as usize * 4]);
            }
            out.push(([x0, y0, w, h], data));
        }
    }
    out
}

/// Where a box lies against a circle.
#[derive(Debug, PartialEq)]
enum Side {
    /// None of it inside the circle.
    Outside,
    /// Crossed by the circle's edge.
    Edge,
    /// All of it inside the circle.
    Inside,
}

/// Where the `size` box at `at` lies against the circle of radius `r` round `c`.
fn side(at: [f32; 2], size: [f32; 2], c: [f32; 2], r: f32) -> Side {
    let near = (c[0].clamp(at[0], at[0] + size[0]) - c[0]).hypot(c[1].clamp(at[1], at[1] + size[1]) - c[1]);
    if near >= r {
        return Side::Outside;
    }
    let far = (at[0] - c[0]).abs().max((at[0] + size[0] - c[0]).abs()).hypot((at[1] - c[1]).abs().max((at[1] + size[1] - c[1]).abs()));
    if far <= r { Side::Inside } else { Side::Edge }
}

impl Reveal {
    /// Whether a change is waiting for its picture.
    pub fn waiting(&self) -> bool {
        self.pending.is_some()
    }
}

/// CSS `cubic-bezier(x1, y1, x2, y2)` at time `t` (0 to 1).
pub fn cubic_bezier(x1: f64, y1: f64, x2: f64, y2: f64, t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    if t == 0.0 || t == 1.0 {
        return t;
    }
    // One axis of the curve through (0,0), (a,_), (b,_), (1,1) at parameter u, and its slope.
    let at = |a: f64, b: f64, u: f64| ((1.0 - 3.0 * b + 3.0 * a) * u + (3.0 * b - 6.0 * a)) * u * u + 3.0 * a * u;
    let slope = |a: f64, b: f64, u: f64| 3.0 * (1.0 - 3.0 * b + 3.0 * a) * u * u + 2.0 * (3.0 * b - 6.0 * a) * u + 3.0 * a;
    // Find u where x(u) = t: Newton first, bisection if the slope is too flat.
    let mut u = t;
    for _ in 0..8 {
        let dx = at(x1, x2, u) - t;
        if dx.abs() < 1e-7 {
            return at(y1, y2, u);
        }
        let d = slope(x1, x2, u);
        if d.abs() < 1e-6 {
            break;
        }
        u -= dx / d;
    }
    let (mut lo, mut hi) = (0.0, 1.0);
    u = t;
    for _ in 0..40 {
        let x = at(x1, x2, u);
        if (x - t).abs() < 1e-7 {
            break;
        }
        if x < t {
            lo = u;
        } else {
            hi = u;
        }
        u = (lo + hi) * 0.5;
    }
    at(y1, y2, u)
}

/// The reveal's easing, `cubic-bezier(0.22, 1, 0.36, 1)`.
pub fn ease(t: f64) -> f64 {
    cubic_bezier(0.22, 1.0, 0.36, 1.0, t)
}

/// How far the animation has got `elapsed` seconds in, from 0 to 1 (not yet eased).
pub fn progress(elapsed: f64) -> f64 {
    if DURATION <= 0.0 { 1.0 } else { (elapsed / DURATION).clamp(0.0, 1.0) }
}

/// The radius of the circle round `origin` that covers a `size` window: the distance to its
/// farthest corner.
pub fn cover_radius(origin: [f32; 2], size: (f32, f32)) -> f32 {
    let dx = origin[0].max(size.0 - origin[0]);
    let dy = origin[1].max(size.1 - origin[1]);
    dx.hypot(dy)
}

/// Makes the look change `change` makes, opening it as a circle from the press (or the focused
/// control) when it can, or at once when it can't.
pub fn change(s: &mut AppState, tx: &mut Tx, change: impl FnOnce(&mut AppState) + 'static) {
    if !s.reveal.enabled || s.reveal.reduced_motion.get() {
        change(s);
        return;
    }
    // A change still waiting for its picture happens now; the new one's picture shows it.
    if let Some(p) = s.reveal.pending.take() {
        (p.change)(s);
    }
    s.reveal.seq += 1;
    let id = s.reveal.seq;
    let origin = tx.press_point().map(|p| [p.window_x, p.window_y]);
    if origin.is_none()
        && let Some(key) = tx.focused().map(str::to_owned)
    {
        // A keyboard change: the focused control's centre, read before the picture is taken.
        tx.read_layout(key, move |s: &mut AppState, rect, _| {
            if let (Some(p), Some([x, y, w, h])) = (s.reveal.pending.as_mut(), rect)
                && p.id == id
            {
                p.origin = Some([x + w / 2.0, y + h / 2.0]);
            }
        });
    }
    s.reveal.pending = Some(Pending { id, origin, asked_at: None, change: Box::new(change) });
    tx.capture_frame(move |s: &mut AppState, shot, tx| captured(s, id, shot, tx));
    tx.wake_after(Duration::from_secs_f64(CAPTURE_TIMEOUT));
}

/// The picture of the old look arrived: make the change and start the circle over the picture.
fn captured(s: &mut AppState, id: u64, shot: Result<FramePixels, CaptureError>, tx: &mut Tx) {
    if s.reveal.pending.as_ref().is_none_or(|p| p.id != id) {
        return;
    }
    let Some(p) = s.reveal.pending.take() else { return };
    (p.change)(s);
    let Ok(shot) = shot else { return };
    let size = s.reveal.window.get();
    if shot.width == 0 || shot.height == 0 || shot.rgba.len() != shot.width as usize * shot.height as usize * 4 || size.0 <= 0.0 || size.1 <= 0.0 {
        return;
    }
    let origin = p.origin.unwrap_or([size.0 / 2.0, size.1 / 2.0]);
    let old = if s.preferences.running_renderer == Renderer::Cpu {
        match squares(shot.width, shot.height, shot.scale, &shot.rgba) {
            Some(squares) => Old::Squares(squares),
            None => Old::Whole(Pixels::from_shared(shot.width, shot.height, shot.rgba)),
        }
    } else {
        Old::Whole(Pixels::from_shared(shot.width, shot.height, shot.rgba))
    };
    s.reveal.run = Some(Run {
        origin,
        radius: cover_radius(origin, size),
        old,
        started: None,
        eased: 0.0,
    });
    tx.wake_after(Duration::ZERO);
}

/// Steps the reveal from the app's poll at frame clock `t`; true when the view must redraw.
pub fn poll(s: &mut AppState, t: f64, tx: &mut Tx) -> bool {
    let mut changed = false;
    if let Some(p) = s.reveal.pending.as_mut() {
        let asked = *p.asked_at.get_or_insert(t);
        if t - asked >= CAPTURE_TIMEOUT {
            // No picture in time (a hidden window, a renderer that can't copy): change at once.
            let p = s.reveal.pending.take().expect("pending");
            (p.change)(s);
            changed = true;
        } else {
            tx.wake_after(Duration::from_secs_f64(CAPTURE_TIMEOUT - (t - asked)));
        }
    }
    if let Some(run) = s.reveal.run.as_mut() {
        let started = *run.started.get_or_insert(t);
        let k = progress(t - started);
        if k >= 1.0 {
            s.reveal.run = None;
        } else {
            run.eased = ease(k) as f32;
            tx.wake_after(Duration::ZERO);
        }
        changed = true;
    }
    changed
}

/// Notes what handlers need from the view's context; call at the top of the view.
pub fn observe(s: &AppState, cx: &Cx<AppState>) {
    s.reveal.reduced_motion.set(cx.system_reduced_motion());
    s.reveal.window.set(cx.window_size());
}

/// The old look with the circle cut out of it, and the ring on its edge, laid over the window.
pub fn overlay(s: &AppState) -> Option<El> {
    let run = s.reveal.run.as_ref()?;
    let (w, h) = s.reveal.window.get();
    let e = run.eased.clamp(0.0, 1.0);
    let r = run.radius * e;
    let [x, y] = run.origin;
    let mut root = el().key("theme-reveal").absolute(0.0, 0.0).size(w, h);
    match &run.old {
        Old::Whole(px) => root = root.child(el().absolute(0.0, 0.0).size(w, h).pixels(px).cutout_circle([x, y], r, r)),
        Old::Squares(squares) => {
            for sq in squares {
                let piece = || el().absolute(sq.at[0], sq.at[1]).size(sq.size[0], sq.size[1]).pixels(&sq.pixels);
                match side(sq.at, sq.size, [x, y], r) {
                    Side::Outside => root = root.child(piece()),
                    Side::Edge => root = root.child(piece().cutout_circle([x - sq.at[0], y - sq.at[1]], r, r)),
                    Side::Inside => {}
                }
            }
        }
    }
    let ring = Color { r: 1.0, g: 1.0, b: 1.0, a: RING_ALPHA * (1.0 - e) };
    let mut shape = Shape::new().view_box(w, h);
    let mut drawn = false;
    for line in ring_lines([x, y], r + RING_WIDTH / 2.0, (w, h)) {
        shape = shape.stroke(line, RING_WIDTH, ring);
        drawn = true;
    }
    if drawn && ring.a > 0.0 {
        root = root.child(canvas(shape).absolute(0.0, 0.0).size(w, h));
    }
    Some(root)
}

/// The circle of radius `r` round `c` as runs of points no more than `RING_STEP` apart, only
/// where it crosses a `size` window: each run is a part of the circle inside the window, from
/// the point before it enters to the point after it leaves.
fn ring_lines(c: [f32; 2], r: f32, size: (f32, f32)) -> Vec<Vec<[f32; 2]>> {
    if !(r >= 1.0) {
        return Vec::new();
    }
    let n = ((std::f32::consts::TAU * r / RING_STEP).ceil() as usize).max(16);
    let at = |i: usize| {
        let a = i as f32 * std::f32::consts::TAU / n as f32;
        [c[0] + r * a.cos(), c[1] + r * a.sin()]
    };
    let margin = RING_WIDTH;
    let shows = |p: [f32; 2]| p[0] >= -margin && p[1] >= -margin && p[0] <= size.0 + margin && p[1] <= size.1 + margin;
    let mut runs: Vec<Vec<[f32; 2]>> = Vec::new();
    let mut run: Vec<[f32; 2]> = Vec::new();
    for i in 1..=n {
        let (a, b) = (at(i - 1), at(i));
        if shows(a) || shows(b) {
            if run.is_empty() {
                run.push(a);
            }
            run.push(b);
        } else if !run.is_empty() {
            runs.push(std::mem::take(&mut run));
        }
    }
    if !run.is_empty() {
        // The circle closes where it began: join the last run to the first.
        match runs.first_mut() {
            Some(first) if first[0] == at(0) => {
                run.extend_from_slice(&first[1..]);
                *first = run;
            }
            _ => runs.push(run),
        }
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_circle_covers_the_window_from_any_point() {
        let size = (1320.0, 850.0);
        let corners = [[0.0, 0.0], [size.0, 0.0], [0.0, size.1], [size.0, size.1]];
        for origin in [[0.0, 0.0], [660.0, 425.0], [1300.0, 30.0], [200.0, 800.0]] {
            let r = cover_radius(origin, size);
            for c in corners {
                let d = (c[0] - origin[0]).hypot(c[1] - origin[1]);
                assert!(d <= r + 1e-3, "corner {c:?} lies outside the circle from {origin:?}");
            }
            assert!(corners.iter().any(|c| ((c[0] - origin[0]).hypot(c[1] - origin[1]) - r).abs() < 1e-3), "the radius reaches the farthest corner");
        }
        assert_eq!(cover_radius([660.0, 425.0], size), 660.0_f32.hypot(425.0));
    }

    #[test]
    fn the_easing_matches_the_css_curve() {
        assert_eq!(ease(0.0), 0.0);
        assert_eq!(ease(1.0), 1.0);
        // cubic-bezier(0.22, 1, 0.36, 1) rushes out and settles: past 3/4 a quarter of the way in.
        assert!(ease(0.25) > 0.75, "{}", ease(0.25));
        let mut last = 0.0;
        for i in 1..=100 {
            let v = ease(i as f64 / 100.0);
            assert!(v >= last - 1e-9 && v <= 1.0 + 1e-9, "eases forward without overshoot");
            last = v;
        }
        // Linear control points give back the time.
        for t in [0.1, 0.5, 0.9] {
            assert!((cubic_bezier(1.0 / 3.0, 1.0 / 3.0, 2.0 / 3.0, 2.0 / 3.0, t) - t).abs() < 1e-6);
        }
        // The standard `ease` curve at its midpoint, as browsers compute it.
        assert!((cubic_bezier(0.25, 0.1, 0.25, 1.0, 0.5) - 0.8024).abs() < 1e-3);
    }

    #[test]
    fn progress_runs_over_460_ms() {
        assert_eq!(progress(0.0), 0.0);
        assert!((progress(0.23) - 0.5).abs() < 1e-9);
        assert_eq!(progress(0.46), 1.0);
        assert_eq!(progress(2.0), 1.0);
        assert_eq!(progress(-1.0), 0.0);
    }

    #[test]
    fn the_picture_is_cut_into_squares_that_keep_its_pixels() {
        // 150 % scale: squares of 48 pixels, 32 points; the last column and row are smaller.
        let (w, h) = (100u32, 60u32);
        let rgba: Vec<u8> = (0..w * h).flat_map(|i| [(i % 251) as u8, (i / 251) as u8, 7, 255]).collect();
        let sq = squares(w, h, 1.5, &rgba).expect("whole pixels at 150 %");
        assert_eq!(sq.len(), 3 * 2);
        assert_eq!(sq[0].at, [0.0, 0.0]);
        assert_eq!(sq[0].size, [32.0, 32.0]);
        assert_eq!(sq[2].at, [64.0, 0.0]);
        assert!((sq[2].size[0] - 4.0 / 1.5).abs() < 1e-4 && sq[2].size[1] == 32.0);
        assert_eq!(sq[5].at, [64.0, 32.0]);
        let total: f32 = sq.iter().map(|s| s.size[0] * s.size[1] * 1.5 * 1.5).sum();
        assert!((total - (w * h) as f32).abs() < 1e-2, "the squares cover the picture once");
        // Each square holds the picture's pixels where it lies.
        for ([x0, y0, sw, sh], data) in cut(w, h, 48, &rgba) {
            assert_eq!(data.len(), (sw * sh * 4) as usize);
            for y in 0..sh {
                for x in 0..sw {
                    let i = (((y0 + y) * w + x0 + x) * 4) as usize;
                    let j = ((y * sw + x) * 4) as usize;
                    assert_eq!(data[j..j + 4], rgba[i..i + 4], "pixel {x},{y} of the square at {x0},{y0}");
                }
            }
        }
        // A scale that puts the squares' edges between pixels keeps the picture whole.
        assert!(squares(w, h, 1.1, &rgba).is_none());
        assert!(squares(w, h, 1.0, &rgba[4..]).is_none(), "a short buffer is refused");
    }

    #[test]
    fn squares_are_sorted_against_the_circle() {
        let c = [100.0, 100.0];
        assert_eq!(side([0.0, 0.0], [32.0, 32.0], c, 10.0), Side::Outside);
        assert_eq!(side([90.0, 90.0], [32.0, 32.0], c, 0.0), Side::Outside, "a circle of no size covers nothing");
        assert_eq!(side([90.0, 90.0], [32.0, 32.0], c, 5.0), Side::Edge, "the circle's centre inside the square");
        assert_eq!(side([96.0, 96.0], [8.0, 8.0], c, 6.0), Side::Inside);
        assert_eq!(side([120.0, 96.0], [8.0, 8.0], c, 21.0), Side::Edge);
        assert_eq!(side([120.0, 96.0], [8.0, 8.0], c, 20.0), Side::Outside, "touching the edge only");
    }

    #[test]
    fn the_ring_is_short_lines_where_it_shows() {
        let size = (200.0, 100.0);
        // Wholly inside the window: one closed run.
        let runs = ring_lines([100.0, 50.0], 30.0, size);
        assert_eq!(runs.len(), 1);
        let run = &runs[0];
        assert!((run[0][0] - run[run.len() - 1][0]).abs() < 1e-3 && (run[0][1] - run[run.len() - 1][1]).abs() < 1e-3, "it closes");
        for w in run.windows(2) {
            assert!((w[1][0] - w[0][0]).hypot(w[1][1] - w[0][1]) <= RING_STEP + 1e-3);
        }
        // From a corner, most of a large circle is outside the window and left out; what shows is
        // one arc, whose ends lie just outside the window.
        let r = cover_radius([0.0, 0.0], size) * 0.8;
        let runs = ring_lines([0.0, 0.0], r, size);
        assert_eq!(runs.len(), 1, "{runs:?}");
        let points: usize = runs.iter().map(Vec::len).sum();
        assert!(points < ((std::f32::consts::TAU * r / RING_STEP) as usize) / 3, "{points} points");
        for p in &runs[0][1..runs[0].len() - 1] {
            assert!(p[0] >= -RING_WIDTH && p[1] >= -RING_WIDTH && p[0] <= 200.0 + RING_WIDTH && p[1] <= 100.0 + RING_WIDTH, "{p:?}");
        }
        // Past the window's farthest corner, nothing shows.
        assert!(ring_lines([0.0, 0.0], 400.0, size).is_empty());
        assert!(ring_lines([0.0, 0.0], 0.0, size).is_empty());
    }

    fn shot(w: u32, h: u32) -> Result<FramePixels, CaptureError> {
        Ok(FramePixels { width: w, height: h, scale: 1.0, rgba: vec![0u8; (w * h * 4) as usize].into() })
    }

    #[test]
    fn a_change_waits_for_its_picture_then_grows_and_ends() {
        let mut s = AppState::default();
        s.reveal.enabled = true;
        s.reveal.window.set((200.0, 100.0));
        let mut tx = Tx::default();
        change(&mut s, &mut tx, |s| s.settings.theme = "ocean".into());
        assert!(s.reveal.waiting() && s.settings.theme != "ocean", "the old look stays until its picture is taken");
        let id = s.reveal.seq;
        captured(&mut s, id, shot(200, 100), &mut tx);
        assert_eq!(s.settings.theme, "ocean");
        assert!(s.reveal.run.is_some());
        let run = s.reveal.run.as_ref().unwrap();
        assert_eq!(run.origin, [100.0, 50.0], "no press and no focus: the window's centre");
        assert!(overlay(&s).is_some());
        assert!(poll(&mut s, 10.0, &mut tx));
        assert!(poll(&mut s, 10.2, &mut tx));
        let e = s.reveal.run.as_ref().unwrap().eased;
        assert!(e > 0.5 && e < 1.0, "{e}");
        assert!(poll(&mut s, 10.0 + DURATION, &mut tx));
        assert!(!s.reveal.run.is_some() && overlay(&s).is_none(), "the circle ends covering the window");
    }

    #[test]
    fn a_change_happens_at_once_when_it_cannot_reveal() {
        let mut tx = Tx::default();
        // Outside a real window.
        let mut s = AppState::default();
        change(&mut s, &mut tx, |s| s.settings.theme = "ocean".into());
        assert_eq!(s.settings.theme, "ocean");
        // Reduced motion.
        let mut s = AppState::default();
        s.reveal.enabled = true;
        s.reveal.reduced_motion.set(true);
        change(&mut s, &mut tx, |s| s.settings.theme = "ember".into());
        assert_eq!(s.settings.theme, "ember");
        assert!(!s.reveal.waiting() && !s.reveal.run.is_some());
        // A failed capture.
        let mut s = AppState::default();
        s.reveal.enabled = true;
        change(&mut s, &mut tx, |s| s.settings.theme = "grove".into());
        let id = s.reveal.seq;
        captured(&mut s, id, Err(CaptureError::UnsupportedSurface), &mut tx);
        assert_eq!(s.settings.theme, "grove");
        assert!(!s.reveal.run.is_some());
        // No picture in time.
        let mut s = AppState::default();
        s.reveal.enabled = true;
        change(&mut s, &mut tx, |s| s.settings.theme = "iris".into());
        assert!(!poll(&mut s, 1.0, &mut tx));
        assert!(poll(&mut s, 1.0 + CAPTURE_TIMEOUT, &mut tx));
        assert_eq!(s.settings.theme, "iris");
        // A second change while the first waits: the first happens, only the second reveals.
        let mut s = AppState::default();
        s.reveal.enabled = true;
        s.reveal.window.set((200.0, 100.0));
        change(&mut s, &mut tx, |s| s.settings.theme = "ocean".into());
        let first = s.reveal.seq;
        change(&mut s, &mut tx, |s| s.settings.theme = "mono".into());
        assert_eq!(s.settings.theme, "ocean");
        captured(&mut s, first, shot(200, 100), &mut tx);
        assert!(!s.reveal.run.is_some(), "a stale picture is dropped");
        let id = s.reveal.seq;
        captured(&mut s, id, shot(200, 100), &mut tx);
        assert_eq!(s.settings.theme, "mono");
        assert!(s.reveal.run.is_some());
    }

    #[test]
    fn gpu_renderer_keeps_whole_frame_while_cpu_splits_into_squares() {
        let mut tx = Tx::default();
        for renderer in [Renderer::Gpu, Renderer::Auto] {
            let mut s = AppState::default();
            s.preferences.running_renderer = renderer;
            s.reveal.enabled = true;
            s.reveal.window.set((200.0, 100.0));
            change(&mut s, &mut tx, |s| s.settings.theme = "ocean".into());
            let id = s.reveal.seq;
            captured(&mut s, id, shot(200, 100), &mut tx);
            assert!(matches!(s.reveal.run.as_ref().map(|r| &r.old), Some(Old::Whole(_))));
        }
        let mut s = AppState::default();
        s.preferences.running_renderer = Renderer::Cpu;
        s.reveal.enabled = true;
        s.reveal.window.set((200.0, 100.0));
        change(&mut s, &mut tx, |s| s.settings.theme = "ocean".into());
        let id = s.reveal.seq;
        captured(&mut s, id, shot(200, 100), &mut tx);
        assert!(matches!(s.reveal.run.as_ref().map(|r| &r.old), Some(Old::Squares(sq)) if !sq.is_empty()));
    }
}
