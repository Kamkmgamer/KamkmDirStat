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

use crate::ui::state::AppState;
use rune::{Color, CaptureError, Cx, El, FramePixels, Pixels, Tx, el};
use std::cell::Cell;
use std::time::Duration;

/// How long the circle takes to cover the window, in seconds.
pub const DURATION: f64 = 0.46;
/// How long a change waits for its picture of the old look before it happens without one.
const CAPTURE_TIMEOUT: f64 = 0.5;
/// The ring on the circle's edge: its width in points and its starting opacity.
const RING_WIDTH: f32 = 2.0;
const RING_ALPHA: f32 = 0.7;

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
    old: Pixels,
    started: Option<f64>,
    /// Eased progress, 0 to 1.
    eased: f32,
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
    s.reveal.run = Some(Run {
        origin,
        radius: cover_radius(origin, size),
        old: Pixels::from_shared(shot.width, shot.height, shot.rgba),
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
    let old = el().absolute(0.0, 0.0).size(w, h).pixels(&run.old).cutout_circle([x, y], r, r);
    let outer = r + RING_WIDTH;
    let ring = el()
        .absolute(x - outer, y - outer)
        .size(outer * 2.0, outer * 2.0)
        .radius(outer)
        .border(RING_WIDTH, Color { r: 1.0, g: 1.0, b: 1.0, a: RING_ALPHA * (1.0 - e) });
    Some(el().key("theme-reveal").absolute(0.0, 0.0).size(w, h).child(old).child(ring))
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
}
