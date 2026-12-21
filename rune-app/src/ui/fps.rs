//! Optional presentation-rate overlay. Only actual compositor presentation timestamps count.
use crate::theme::Palette;
use crate::ui::fs_medium;
use crate::ui::state::AppState;
use rune::{El, row, text};
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use std::sync::atomic::{AtomicBool, Ordering};

static ENABLED: AtomicBool = AtomicBool::new(false);
static PRESENTED: Mutex<VecDeque<Instant>> = Mutex::new(VecDeque::new());
const WINDOW: Duration = Duration::from_secs(1);
const MAX_GAP: Duration = Duration::from_millis(500);

/// Called by Rune's `on_frame_presented` hook. Dropped frames are excluded.
pub fn record_presented(at: Option<Instant>) {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let Some(at) = at else { return };
    let Ok(mut times) = PRESENTED.lock() else {
        return;
    };
    if times.back().is_some_and(|last| at <= *last) {
        return;
    }
    times.push_back(at);
    while times.len() > 512
        || times
            .front()
            .is_some_and(|first| at.duration_since(*first) > WINDOW)
    {
        times.pop_front();
    }
}

#[derive(Default)]
pub struct Fps {
    value: Option<u32>,
}

/// Read the presentation stream on existing UI polls. Never requests a redraw.
/// Rune's frame clock `t` is measured in seconds; presentation times use `Instant`.
pub fn sample(s: &mut AppState, _t: f64) {
    ENABLED.store(s.settings.show_fps, Ordering::Relaxed);
    if !s.settings.show_fps {
        s.fps.value = None;
        return;
    }
    let Ok(times) = PRESENTED.lock() else { return };
    s.fps.value = rate(&times);
}

fn rate(times: &VecDeque<Instant>) -> Option<u32> {
    let mut iter = times.iter().rev();
    let &last = iter.next()?;
    let mut first = last;
    let mut count = 0u32;
    for &at in iter {
        if first.duration_since(at) > MAX_GAP {
            break;
        }
        count += 1;
        first = at;
    }
    let elapsed = last.duration_since(first).as_secs_f64();
    (count >= 2 && elapsed > 0.0).then(|| (count as f64 / elapsed).round() as u32)
}

pub fn overlay(s: &AppState, p: Palette) -> Option<El> {
    if !s.settings.show_fps {
        return None;
    }
    // The qualifier remains accurate if the window becomes idle and no further view is built.
    let label = s
        .fps
        .value
        .map(|v| format!("{v} FPS · last active"))
        .unwrap_or_else(|| "FPS unavailable".into());
    Some(
        row()
            .key("fps-overlay")
            .absolute(12.0, 50.0)
            .px(8.0)
            .py(4.0)
            .radius(5.0)
            .fill(p.surface_overlay)
            .border(1.0, p.border_strong)
            .child(text(label).font(fs_medium(11.0)).color(p.text)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_uses_presented_intervals_and_excludes_idle_gaps() {
        let start = Instant::now();
        let times = (0..=30)
            .map(|i| start + Duration::from_millis(i * 20))
            .collect();
        assert_eq!(rate(&times), Some(50));
        let times = [start, start + Duration::from_secs(2)]
            .into_iter()
            .collect();
        assert_eq!(rate(&times), None);
    }
}
