//! State and logic of the History and Events tabs, a port of the original's `ui/history.js`.
//!
//! Everything read from the [`HistoryStore`] is read on a background thread (a computer's file
//! may still be loading, and 72 hours of samples take a moment to average), tagged with a
//! request number so a late answer for an old range or computer is dropped. Without an app
//! handle (tests, screenshots) the work runs at once.

use crate::backend::history::{
    EventKind, EventPage as BackendEventPage, EventQuery, EventSeverity, EventTypeFilter,
    EventWatcher, HistProcess, HistoryQuery, HistoryStore, MachineInfo, Point, PopupPrefs,
    StoredEvent, SystemEvent, normalize_machine,
};
use crate::format::{format_bytes, format_count, format_rate};
use crate::ui::state::{AppState, ConfirmAction, HistoryMetric, MachineTab, ViewTab};
use rune::TextEdit;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// The smallest span the chart shows, so one fresh sample is not stretched into a sliver.
pub const HISTORY_MIN_SPAN_MS: i64 = 30_000;
/// Rows the Events list shows at first and adds per "Show more".
pub const EVENT_PAGE: usize = 200;
/// The hint in the Processes panel before anything is inspected.
pub const PROCESS_HINT: &str =
    "Point to a time on the chart.";

/// Loaded chart data: the points of the range, its alerts (newest first) and the range drawn.
#[derive(Debug, Clone, Default)]
pub struct HistoryData {
    pub from_ms: i64,
    pub to_ms: i64,
    pub points: Vec<Point>,
    pub has_gpu: bool,
    pub events: Vec<StoredEvent>,
    /// The oldest sample kept (Unix seconds), 0 when there are none.
    pub oldest: f64,
}

/// One page of events cached for the UI, sharing rows via `Arc` and a monotonic version so
/// virtualized rendering clones only the `Arc` pointer and hashes one integer.
#[derive(Debug, Clone, Default)]
pub struct EventPage {
    pub events: Arc<Vec<SystemEvent>>,
    pub version: u64,
    pub matching: usize,
    pub total: usize,
    pub page: usize,
    pub page_size: usize,
    pub has_more: bool,
    pub storage_warning: String,
}

impl EventPage {
    fn from_backend(page: BackendEventPage, version: u64) -> Self {
        Self {
            events: Arc::new(page.events),
            version,
            matching: page.matching,
            total: page.total,
            page: page.page,
            page_size: page.page_size,
            has_more: page.has_more,
            storage_warning: page.storage_warning,
        }
    }
}

/// What the Processes panel beside the chart shows.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum ProcessPanel {
    #[default]
    Hint,
    Loading,
    /// No snapshot within 30 seconds of the time.
    Missing,
    Snapshot {
        time_ms: i64,
        version: u64,
        processes: Arc<Vec<HistProcess>>,
    },
}

/// A drag across the chart to zoom: start and current time, and where it started.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChartDrag {
    pub start_ms: i64,
    pub current_ms: i64,
    pub start_x: f32,
    pub moved: bool,
}

/// A short message in the window's corner (the original's toast).
#[derive(Debug, Clone, PartialEq)]
pub struct Toast {
    pub id: u64,
    pub title: String,
    pub sub: String,
    pub error: bool,
}

struct ProcessLookupReq {
    seq: u64,
    machine: String,
    ms: i64,
    deadline: Instant,
}

struct ProcessLookupSlot {
    pending: Mutex<Option<ProcessLookupReq>>,
    closed: AtomicBool,
    wake: Condvar,
}

struct ProcessWorkerHandle(Arc<ProcessLookupSlot>);

impl Drop for ProcessWorkerHandle {
    fn drop(&mut self) {
        self.0.closed.store(true, Ordering::Release);
        self.0.wake.notify_all();
    }
}

pub struct HistoryUi {
    /// A zoomed or inspected range (Unix ms); None for the last `history_range_secs`.
    pub custom: Option<(i64, i64)>,
    pub data: Option<HistoryData>,
    pub loading: bool,
    /// Why the history could not be loaded.
    pub error: Option<String>,
    pub storage_warning: String,
    /// The inspected time (Unix ms), kept after the pointer leaves.
    pub cursor: Option<i64>,
    /// The cursor was clicked, so it stays where it is while the pointer moves.
    pub pinned: bool,
    /// The time under the pointer.
    pub hover: Option<i64>,
    /// Where the pointer is across the chart, for the tip.
    pub hover_x: f32,
    pub selected_event: Option<StoredEvent>,
    pub drag: Option<ChartDrag>,
    pub processes: ProcessPanel,
    /// The chart's laid-out size in points.
    pub chart_size: (f32, f32),
    /// Only changes when a query result or live sample replaces plotted values.
    pub(super) chart_revision: u64,
    request: u64,
    process_request: u64,
    processes_version: u64,
    process_worker: Option<ProcessWorkerHandle>,

    pub event_search: TextEdit,
    pub event_type: EventTypeFilter,
    pub event_limit: usize,
    pub events: Option<EventPage>,
    pub events_loading: bool,
    pub events_warning: String,
    events_request: u64,
    events_version: u64,
    pub watcher: Arc<Mutex<EventWatcher>>,
    pub machine_list: Vec<MachineInfo>,

    pub toast: Option<Toast>,
    toast_seq: u64,
    pub updates_started: bool,
}

impl Default for HistoryUi {
    fn default() -> Self {
        HistoryUi {
            custom: None,
            data: None,
            loading: false,
            error: None,
            storage_warning: String::new(),
            cursor: None,
            pinned: false,
            hover: None,
            hover_x: 0.0,
            selected_event: None,
            drag: None,
            processes: ProcessPanel::Hint,
            chart_size: (0.0, 0.0),
            chart_revision: 0,
            request: 0,
            process_request: 0,
            processes_version: 0,
            process_worker: None,
            event_search: TextEdit::default(),
            event_type: EventTypeFilter::All,
            event_limit: EVENT_PAGE,
            events: None,
            events_loading: false,
            events_warning: String::new(),
            events_request: 0,
            events_version: 0,
            watcher: Arc::new(Mutex::new(EventWatcher::new("local"))),
            machine_list: Vec::new(),
            toast: None,
            toast_seq: 0,
            updates_started: false,
        }
    }
}

/// Runs `work` on another thread and `apply` with its result on the UI thread, or both at once
/// without an app handle.
pub fn run_bg<T: Send + 'static>(
    s: &mut AppState,
    work: impl FnOnce() -> T + Send + 'static,
    apply: impl FnOnce(&mut AppState, T) + Send + 'static,
) {
    run_bg_if(s, work, move |state, result| {
        apply(state, result);
        true
    });
}

fn run_bg_if<T: Send + 'static>(
    s: &mut AppState,
    work: impl FnOnce() -> T + Send + 'static,
    apply: impl FnOnce(&mut AppState, T) -> bool + Send + 'static,
) {
    match s.handle.clone() {
        Some(h) => {
            let spawned = std::thread::Builder::new().name("history-read".into()).spawn(move || {
                let r = work();
                h.update_if(move |s, _| apply(s, r));
            });
            if spawned.is_err() {
                // The work is gone with the failed thread; nothing to apply.
            }
        }
        None => {
            let r = work();
            apply(s, r);
        }
    }
}

// ---- Formatting, as history.js does it ----

pub fn machine_name(machine: &str) -> String {
    if machine.is_empty() || machine == "local" { "this computer".into() } else { machine.to_string() }
}

pub fn pct0(v: Option<f64>) -> String {
    match v {
        Some(v) if v.is_finite() => format!("{}%", v.round() as i64),
        _ => "–".into(),
    }
}

/// "5 minutes", "1 hour", "1.5 hours" (Go: `historySpanLabel`).
pub fn span_label(seconds: f64) -> String {
    if seconds < 3600.0 {
        let m = (seconds / 60.0).round() as i64;
        format!("{m} {}", if m == 1 { "minute" } else { "minutes" })
    } else {
        let h = (seconds / 360.0).round() / 10.0;
        if h == 1.0 { "1 hour".into() } else { format!("{} hours", trim_num(h)) }
    }
}

fn trim_num(v: f64) -> String {
    if v.fract() == 0.0 { format!("{}", v as i64) } else { format!("{v:.1}") }
}

pub fn local_time(ms: i64, fmt: &str) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|d| d.with_timezone(&chrono::Local).format(fmt).to_string())
        .unwrap_or_default()
}

/// The time of day, "3:04:05 PM".
pub fn time_label(ms: i64) -> String {
    local_time(ms, "%-I:%M:%S %p")
}

/// Date and time, "12/8/2026, 3:04:05 PM".
pub fn date_time_label(ms: i64) -> String {
    local_time(ms, "%-m/%-d/%Y, %-I:%M:%S %p")
}

pub fn secs_to_ms(t: f64) -> i64 {
    (t * 1000.0).round() as i64
}

/// The point nearest a time (Go: `nearestHistoryPoint`).
pub fn nearest_point(points: &[Point], ms: i64) -> Option<usize> {
    if points.is_empty() {
        return None;
    }
    let t = ms as f64 / 1000.0;
    let i = points.partition_point(|p| p.time < t);
    if i == 0 {
        return Some(0);
    }
    if i >= points.len() {
        return Some(points.len() - 1);
    }
    if (points[i - 1].time - t).abs() <= (points[i].time - t).abs() { Some(i - 1) } else { Some(i) }
}

/// The time between samples beyond which the line breaks: three times the usual spacing, at
/// least 15 seconds (Go: `historyGap`).
pub fn history_gap(points: &[Point]) -> f64 {
    if points.len() < 3 {
        return 15.0;
    }
    let mut deltas: Vec<f64> = points.windows(2).map(|w| w[1].time - w[0].time).filter(|d| *d > 0.0).collect();
    deltas.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median = deltas.get(deltas.len() / 2).copied().unwrap_or(1.0);
    (median * 3.0).max(15.0)
}

pub fn nice_max(value: f64) -> f64 {
    if !value.is_finite() || value <= 0.0 {
        return 1.0;
    }
    let power = 10f64.powf(value.log10().floor());
    let scaled = value / power;
    (if scaled <= 1.0 {
        1.0
    } else if scaled <= 2.0 {
        2.0
    } else if scaled <= 5.0 {
        5.0
    } else {
        10.0
    }) * power
}

/// A rate rounded up in binary units, so the scale reads 25, 50, 75 and 100 KiB/s.
pub fn rate_max(value: f64) -> f64 {
    let unit = 1024f64.powi(((value.max(1.0)).ln() / 1024f64.ln()).floor().max(0.0) as i32);
    let scaled = value / unit;
    (if scaled <= 1.0 {
        1.0
    } else if scaled <= 2.0 {
        2.0
    } else if scaled <= 4.0 {
        4.0
    } else if scaled <= 8.0 {
        8.0
    } else {
        nice_max(scaled)
    }) * unit
}

/// A metric's value at a point.
pub fn metric_value(m: HistoryMetric, p: &Point) -> Option<f64> {
    match m {
        HistoryMetric::Cpu => Some(p.cpu),
        HistoryMetric::Memory => Some(p.memory),
        HistoryMetric::Gpu => p.gpu.filter(|v| v.is_finite()),
        HistoryMetric::Network => Some(p.rx),
        HistoryMetric::Disk => disk_present(p).then_some(p.disk_read),
    }
}

/// The figure on a metric's tab.
pub fn metric_label(m: HistoryMetric, p: &Point) -> String {
    match m {
        HistoryMetric::Cpu => pct0(Some(p.cpu)),
        HistoryMetric::Memory => pct0(Some(p.memory)),
        HistoryMetric::Gpu => match metric_value(m, p) {
            Some(value) => pct0(Some(value)),
            None => "Unavailable".into(),
        },
        HistoryMetric::Disk => if disk_present(p) { format!("R {} W {}", format_rate(p.disk_read),format_rate(p.disk_write)) } else { "—".into() },
        HistoryMetric::Network => format!("↓{} ↑{}", format_rate(p.rx), format_rate(p.tx)),
    }
}

pub fn metric_key(m: HistoryMetric) -> &'static str {
    match m {
        HistoryMetric::Cpu => "cpu",
        HistoryMetric::Memory => "memory",
        HistoryMetric::Gpu => "gpu",
        HistoryMetric::Network => "network",
        HistoryMetric::Disk => "disk",
    }
}

pub fn metric_from_key(k: &str) -> HistoryMetric {
    match k {
        "memory" => HistoryMetric::Memory,
        "gpu" => HistoryMetric::Gpu,
        "network" => HistoryMetric::Network,
        "disk" => HistoryMetric::Disk,
        _ => HistoryMetric::Cpu,
    }
}

/// Each value averaged with its neighbours within `radius` seconds, nearer ones weighing more,
/// never across a gap in the recording (Go: `smoothHistory`).
pub fn smooth(points: &[Point], get: impl Fn(&Point) -> Option<f64>, radius: f64, gap: f64) -> Vec<Option<f64>> {
    let mut out = vec![None; points.len()];
    let mut start = 0;
    for i in 0..points.len() {
        if i > 0 && points[i].time - points[i - 1].time > gap {
            start = i;
        }
        let Some(v) = get(&points[i]).filter(|v| v.is_finite()) else { continue };
        if radius <= 0.0 {
            out[i] = Some(v);
            continue;
        }
        let (mut sum, mut weight) = (0.0, 0.0);
        let mut j = i as isize;
        while j >= start as isize {
            let d = points[i].time - points[j as usize].time;
            if d > radius {
                break;
            }
            let Some(u) = get(&points[j as usize]).filter(|u| u.is_finite()) else { break };
            let w = 1.0 - d / (radius + 1e-9);
            sum += u * w;
            weight += w;
            j -= 1;
        }
        let mut j = i + 1;
        while j < points.len() && points[j].time - points[j - 1].time <= gap {
            let d = points[j].time - points[i].time;
            if d > radius {
                break;
            }
            let Some(u) = get(&points[j]).filter(|u| u.is_finite()) else { break };
            let w = 1.0 - d / (radius + 1e-9);
            sum += u * w;
            weight += w;
            j += 1;
        }
        out[i] = Some(if weight > 0.0 { sum / weight } else { v });
    }
    out
}

/// A curve through the points by monotone cubic interpolation, which never swings beyond the
/// samples, flattened into a polyline (Go: `traceSmooth`).
pub fn trace_smooth(pts: &[[f32; 2]]) -> Vec<[f32; 2]> {
    let n = pts.len();
    if n < 3 {
        return pts.to_vec();
    }
    let mut slope = Vec::with_capacity(n - 1);
    for i in 0..n - 1 {
        let dx = pts[i + 1][0] - pts[i][0];
        slope.push(if dx > 0.0 { (pts[i + 1][1] - pts[i][1]) / dx } else { 0.0 });
    }
    let mut tangent = vec![0.0f32; n];
    tangent[0] = slope[0];
    tangent[n - 1] = slope[n - 2];
    for i in 1..n - 1 {
        tangent[i] = if slope[i - 1] * slope[i] <= 0.0 { 0.0 } else { (slope[i - 1] + slope[i]) / 2.0 };
    }
    for i in 0..n - 1 {
        if slope[i] == 0.0 {
            tangent[i] = 0.0;
            tangent[i + 1] = 0.0;
            continue;
        }
        let a = tangent[i] / slope[i];
        let b = tangent[i + 1] / slope[i];
        let s = a * a + b * b;
        if s > 9.0 {
            let t = 3.0 / s.sqrt();
            tangent[i] = t * a * slope[i];
            tangent[i + 1] = t * b * slope[i];
        }
    }
    let mut out = Vec::with_capacity(n * 4);
    out.push(pts[0]);
    for i in 0..n - 1 {
        let (p0, p1) = (pts[i], pts[i + 1]);
        let dx = (p1[0] - p0[0]) / 3.0;
        let c1 = [p0[0] + dx, p0[1] + dx * tangent[i]];
        let c2 = [p1[0] - dx, p1[1] - dx * tangent[i + 1]];
        // More steps for wider segments; a pixel or two apart is plenty.
        let steps = ((p1[0] - p0[0]).abs() / 3.0).clamp(1.0, 8.0) as usize;
        for k in 1..=steps {
            let t = k as f32 / steps as f32;
            let u = 1.0 - t;
            let x = u * u * u * p0[0] + 3.0 * u * u * t * c1[0] + 3.0 * u * t * t * c2[0] + t * t * t * p1[0];
            let y = u * u * u * p0[1] + 3.0 * u * u * t * c1[1] + 3.0 * u * t * t * c2[1] + t * t * t * p1[1];
            out.push([x, y]);
        }
    }
    out
}

/// Time labels at round steps for the visible span and width (Go: `historyTicks`).
pub fn history_ticks(from_ms: i64, to_ms: i64, width: f32) -> Vec<(i64, String)> {
    use chrono::{Local, TimeZone};
    let (from, to) = (from_ms as f64 / 1000.0, to_ms as f64 / 1000.0);
    let span = to - from;
    let count = ((width / 120.0).floor() as i64 + 1).clamp(2, 8) as f64;
    let steps = [5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 900.0, 1800.0, 3600.0, 7200.0, 10800.0, 21600.0, 43200.0, 86400.0];
    let step = steps
        .iter()
        .copied()
        .find(|s| span / s <= count - 1.0)
        .unwrap_or_else(|| (span / (count - 1.0) / 86400.0).ceil() * 86400.0)
        .max(1.0);
    let offset = -(Local::now().offset().local_minus_utc() as f64);
    let mut out = Vec::new();
    let mut t = ((from - offset) / step).ceil() * step + offset;
    while t <= to && out.len() < 64 {
        if let Some(d) = Local.timestamp_opt(t as i64, 0).single() {
            let label = if span <= 900.0 {
                d.format("%-I:%M:%S %p").to_string()
            } else if span <= 86400.0 {
                d.format("%-I:%M %p").to_string()
            } else {
                d.format("%a %-I:%M %p").to_string()
            };
            out.push(((t * 1000.0) as i64, label));
        }
        t += step;
    }
    out
}

/// Where the chart draws inside its box (Go: `historyChartLayout`): left, right, top, bottom.
pub fn chart_layout(w: f32, h: f32, scale_width: f32) -> (f32, f32, f32, f32) {
    let left = 14.0;
    let right = (w - scale_width - 18.0).max(left + 1.0);
    let top = 22.0;
    let bottom = (h - 27.0).max(top + 4.0);
    (left, right, top, bottom)
}

/// The readout for a time: the values nearest it and the alerts beside it.
pub fn readout_text(data: &HistoryData, ms: i64, alerts: &[SystemEvent]) -> String {
    let when = date_time_label(ms);
    let Some(i) = nearest_point(&data.points, ms) else {
        return format!("{when} · No resource sample");
    };
    let p = &data.points[i];
    let mut s = format!("{when} · CPU {} · Memory {}", pct0(Some(p.cpu)), pct0(Some(p.memory)));
    if data.has_gpu {
        let gpu = metric_value(HistoryMetric::Gpu, p).map_or_else(|| "unavailable".into(), |v| pct0(Some(v)));
        s.push_str(&format!(" · GPU {gpu}"));
    }
    s.push_str(&format!(" · In {} · Out {}", format_rate(p.rx), format_rate(p.tx)));
    if disk_present(p) {
        s.push_str(&format!(" · Read {} · Write {}", format_rate(p.disk_read), format_rate(p.disk_write)));
        if let Some(v) = p.disk_active {
            s.push_str(&format!(" · {v:.0}% active"));
        }
    }
    for e in alerts {
        s.push_str(" · ");
        s.push_str(&e.title);
    }
    s
}

/// The alerts within a 150th of the range of a time, at most three (Go: `historyEventsNear`).
pub fn alerts_near_in(data: &HistoryData, ms: i64) -> Vec<&StoredEvent> {
    let tolerance = ((data.to_ms - data.from_ms) / 150).max(1000);
    data.events.iter().filter(|e| (secs_to_ms(e.time) - ms).abs() <= tolerance).take(3).collect()
}

/// The line under the chart (Go: `historyCoverage`).
pub fn coverage_text(data: &HistoryData, custom: bool, range_secs: i64) -> String {
    let (Some(first), Some(last)) = (data.points.first(), data.points.last()) else {
        return if data.oldest > 0.0 { "No samples in this range".into() } else { "No samples loaded".into() };
    };
    let requested = if custom { "Custom range".to_string() } else { format!("Last {}", span_label(range_secs as f64)) };
    let shown = (data.to_ms - data.from_ms) as f64 / 1000.0;
    let fitted = if !custom && shown < range_secs as f64 - 60.0 { format!(" (recorded {})", span_label(shown)) } else { String::new() };
    format!(
        "{requested}{fitted} · {} samples · {}–{}",
        format_count(data.points.len()),
        time_label(secs_to_ms(first.time)),
        time_label(secs_to_ms(last.time))
    )
}

/// Live ranges start at the first sample or event in the window, so a recording that began
/// minutes ago fills the chart (Go: `fitHistoryDomain`).
pub fn fit_domain(mut data: HistoryData, custom: bool) -> HistoryData {
    if custom {
        return data;
    }
    let mut starts: Vec<i64> = Vec::new();
    if let Some(p) = data.points.first() {
        starts.push(secs_to_ms(p.time));
    }
    for e in &data.events {
        let t = secs_to_ms(e.time);
        if t >= data.from_ms && t <= data.to_ms {
            starts.push(t);
        }
    }
    if let Some(min) = starts.into_iter().min() {
        data.from_ms = data.from_ms.max(min.min(data.to_ms - HISTORY_MIN_SPAN_MS));
    }
    data
}

/// The label of an event type choice.
pub fn event_type_label(f: EventTypeFilter) -> &'static str {
    match f {
        EventTypeFilter::All => "All event types",
        EventTypeFilter::Alerts => "All alerts",
        EventTypeFilter::Processes => "Process starts and exits",
        EventTypeFilter::Kind(EventKind::ProcessNew) => "First-run alerts",
        EventTypeFilter::Kind(EventKind::ProcessUnsigned) => "Signature alerts",
        EventTypeFilter::Kind(EventKind::ResourceCpu) => "CPU alerts",
        EventTypeFilter::Kind(EventKind::ResourceMemory) => "Memory alerts",
        EventTypeFilter::Kind(EventKind::ResourceGpu) => "GPU alerts",
        EventTypeFilter::Kind(k) => k.label(),
    }
}

pub const EVENT_TYPES: [(&str, EventTypeFilter); 8] = [
    ("all", EventTypeFilter::All),
    ("alerts", EventTypeFilter::Alerts),
    ("processes", EventTypeFilter::Processes),
    ("process_new", EventTypeFilter::Kind(EventKind::ProcessNew)),
    ("process_unsigned", EventTypeFilter::Kind(EventKind::ProcessUnsigned)),
    ("resource_cpu", EventTypeFilter::Kind(EventKind::ResourceCpu)),
    ("resource_memory", EventTypeFilter::Kind(EventKind::ResourceMemory)),
    ("resource_gpu", EventTypeFilter::Kind(EventKind::ResourceGpu)),
];

pub fn severity_label(s: Option<EventSeverity>) -> &'static str {
    match s {
        None => "Any severity",
        Some(EventSeverity::Warning) => "Warning",
        Some(EventSeverity::Notice) => "Notice",
        Some(EventSeverity::Info) => "Info",
    }
}

/// When an event happened, as the list shows it: the time alone today, else the date too.
pub fn event_when(ms: i64) -> String {
    let today = chrono::Local::now().date_naive();
    match chrono::DateTime::from_timestamp_millis(ms).map(|d| d.with_timezone(&chrono::Local)) {
        Some(d) if d.date_naive() == today => d.format("%-I:%M:%S %p").to_string(),
        Some(d) => d.format("%b %-d, %-I:%M %p").to_string(),
        None => String::new(),
    }
}

/// The meta line of a process in the Processes panel.
pub fn process_meta(p: &HistProcess) -> String {
    let mut parts = vec![format!("PID {}", p.pid)];
    if !p.user.is_empty() {
        parts.push(p.user.clone());
    }
    parts.push(format_bytes(p.rss.max(0) as u64));
    parts.push(format!("{} of memory", pct0(Some(p.memory))));
    if !p.publisher.is_empty() {
        parts.push(p.publisher.clone());
    }
    if p.signed == Some(false) {
        parts.push("Unverified signature".into());
    }
    parts.join(" · ")
}

impl AppState {
    /// The computer whose history and events are shown.
    pub fn shown_history_machine(&self) -> String {
        match &self.history_machine {
            Some(m) => m.clone(),
            None => match self.machine_tab {
                MachineTab::Local => "local".to_string(),
                MachineTab::Remote => {
                    let m = self.remote.mon.machine.clone();
                    if m.is_empty() { self.ssh.machine_key() } else { m }
                }
            },
        }
    }

    /// The history keys of the machines being monitored now.
    pub fn monitored_machines(&self) -> Vec<String> {
        let mut out = Vec::new();
        for ws in [&self.local, &self.remote] {
            if ws.monitor_running {
                let m = if ws.mon.machine.is_empty() { "local".to_string() } else { ws.mon.machine.clone() };
                out.push(normalize_machine(&m));
            }
        }
        for server in &self.server.parked {
            if server.machine.monitor_status().running {
                let key = normalize_machine(&server.machine.status().machine);
                if !out.contains(&key) {
                    out.push(key);
                }
            }
        }
        out
    }

    /// Shows another computer's history and events (Go: `selectHistoryMachine`).
    pub fn select_history_machine(&mut self, key: &str) {
        self.set_history_source(Some(normalize_machine(key)));
    }

    /// None follows the machine switcher. An explicit picker selection stays pinned.
    pub(super) fn set_history_source(&mut self, source: Option<String>) {
        if self.history_machine == source {
            return;
        }
        self.history_machine = source;
        self.refresh_history_source();
    }

    pub(super) fn refresh_history_source(&mut self) {
        let key = self.shown_history_machine();
        if self.history_metric == HistoryMetric::Gpu {
            self.history_metric = HistoryMetric::Cpu;
        }
        let h = &mut self.hist;
        h.request += 1;
        h.process_request += 1;
        h.events_request += 1;
        h.data = None;
        h.cursor = None;
        h.pinned = false;
        h.hover = None;
        h.selected_event = None;
        h.custom = None;
        h.events = None;
        h.processes = ProcessPanel::Hint;
        h.storage_warning.clear();
        h.events_warning.clear();
        if let Ok(mut w) = h.watcher.lock() {
            w.set_machine(&key);
        }
        self.history_refreshed_ms = chrono::Utc::now().timestamp_millis();
        self.load_events();
        if self.active_tab == ViewTab::History {
            self.load_history();
        }
    }

    /// The range the chart asks for, in Unix ms.
    pub fn history_range(&self) -> (i64, i64) {
        if let Some(c) = self.hist.custom {
            return c;
        }
        let to = chrono::Utc::now().timestamp_millis();
        (to - self.history_range_secs * 1000, to)
    }

    /// Reloads the chart (Go: `loadResourceHistory`).
    pub fn load_history(&mut self) {
        self.hist.request += 1;
        let seq = self.hist.request;
        let (from, to) = self.history_range();
        let custom = self.hist.custom.is_some();
        let machine = self.shown_history_machine();
        let store = self.history.clone();
        let width = self.hist.chart_size.0;
        self.hist.loading = true;
        self.history_refreshed_ms = chrono::Utc::now().timestamp_millis();
        run_bg(
            self,
            move || {
                let q = HistoryQuery {
                    from: from as f64 / 1000.0,
                    to: to as f64 / 1000.0,
                    points: if width > 0.0 { width.clamp(200.0, 1600.0) as usize } else { 900 },
                    event_type: "alerts".into(),
                    event_limit: 1000,
                    ..Default::default()
                };
                store.query(&machine, &q)
            },
            move |s, result| {
                if seq != s.hist.request {
                    return;
                }
                let h = &mut s.hist;
                h.loading = false;
                match result {
                    Ok(r) => {
                        let has_gpu = r.points.iter().any(|p| metric_value(HistoryMetric::Gpu, p).is_some());
                        if !has_gpu && s.history_metric == HistoryMetric::Gpu {
                            s.history_metric = HistoryMetric::Cpu;
                        }
                        let data = fit_domain(
                            HistoryData { from_ms: from, to_ms: to, points: r.points, has_gpu, events: r.events, oldest: r.oldest },
                            custom,
                        );
                        if h.cursor.is_some_and(|c| c < data.from_ms || c > data.to_ms) {
                            h.cursor = None;
                            h.pinned = false;
                        }
                        if h.selected_event.as_ref().is_some_and(|e| {
                            let t = secs_to_ms(e.time);
                            t < data.from_ms || t > data.to_ms
                        }) {
                            h.selected_event = None;
                        }
                        if data.points.is_empty() {
                            h.processes = ProcessPanel::Hint;
                        }
                        h.storage_warning = r.storage_warning;
                        h.error = None;
                        h.chart_revision = h.chart_revision.wrapping_add(1);
                        h.data = Some(data);
                        if let Some(c) = h.cursor {
                            s.load_history_processes(c, false);
                        }
                    }
                    Err(e) => {
                        h.error = Some(e.clone());
                        h.storage_warning = e;
                    }
                }
            },
        );
    }

    /// Looks up the process snapshot nearest a time, after a short pause so moving the
    /// pointer across the chart does not read every snapshot on the way.
    pub fn load_history_processes(&mut self, ms: i64, debounce: bool) {
        self.hist.process_request += 1;
        let seq = self.hist.process_request;
        let machine = self.shown_history_machine();
        if !matches!(self.hist.processes, ProcessPanel::Snapshot { .. }) {
            self.hist.processes = ProcessPanel::Loading;
        }
        let apply_result = |s: &mut AppState, seq: u64, found: Option<crate::backend::history::ProcessesAt>| {
            if seq != s.hist.process_request {
                return;
            }
            s.hist.processes = match found {
                Some(p) => {
                    let mut processes = p.processes;
                    processes.sort_by(|a, b| {
                        b.cpu
                            .partial_cmp(&a.cpu)
                            .unwrap_or(std::cmp::Ordering::Equal)
                            .then(b.rss.cmp(&a.rss))
                            .then_with(|| a.name.cmp(&b.name))
                    });
                    s.hist.processes_version = s.hist.processes_version.wrapping_add(1);
                    let version = s.hist.processes_version;
                    ProcessPanel::Snapshot {
                        time_ms: p.time_ms,
                        version,
                        processes: Arc::new(processes),
                    }
                }
                None => ProcessPanel::Missing,
            };
        };
        let Some(handle) = self.handle.clone() else {
            let found = self.history.processes_at(&machine, ms);
            apply_result(self, seq, found);
            return;
        };
        // Coalesce high-frequency hover updates onto a single background worker thread so
        // scrubbing the chart spawns 0 extra threads and performs 1 disk read after pause.
        let slot = if let Some(w) = &self.hist.process_worker {
            w.0.clone()
        } else {
            let slot = Arc::new(ProcessLookupSlot {
                pending: Mutex::new(None),
                closed: AtomicBool::new(false),
                wake: Condvar::new(),
            });
            let worker_slot = slot.clone();
            let store = self.history.clone();
            let _ = std::thread::Builder::new()
                .name("history-proc-worker".into())
                .spawn(move || {
                    loop {
                        let req = {
                            let mut guard = worker_slot
                                .pending
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            loop {
                                if worker_slot.closed.load(Ordering::Acquire) {
                                    return;
                                }
                                let Some(ref cur) = *guard else {
                                    guard = worker_slot
                                        .wake
                                        .wait(guard)
                                        .unwrap_or_else(|e| e.into_inner());
                                    continue;
                                };
                                let now = Instant::now();
                                if now >= cur.deadline {
                                    break guard.take().unwrap();
                                }
                                let wait = cur.deadline - now;
                                let (g, _) = worker_slot
                                    .wake
                                    .wait_timeout(guard, wait)
                                    .unwrap_or_else(|e| e.into_inner());
                                guard = g;
                            }
                        };
                        let found = store.processes_at(&req.machine, req.ms);
                        let req_seq = req.seq;
                        handle.update(move |s, _| {
                            apply_result(s, req_seq, found);
                        });
                    }
                });
            self.hist.process_worker = Some(ProcessWorkerHandle(slot.clone()));
            slot
        };
        let deadline = if debounce {
            Instant::now() + Duration::from_millis(180)
        } else {
            Instant::now()
        };
        *slot.pending.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(ProcessLookupReq { seq, machine, ms, deadline });
        slot.wake.notify_one();
    }

    /// Inspects a time on the chart: the readout, the cursor and the processes then. True when
    /// that shows another sample, so the process list should start again at its top.
    pub fn inspect_history_time(&mut self, ms: i64) -> bool {
        let Some(d) = &self.hist.data else { return false };
        let ms = ms.clamp(d.from_ms, d.to_ms);
        let before = self.hist.cursor.and_then(|c| nearest_point(&d.points, c));
        let now = nearest_point(&d.points, ms);
        self.hist.cursor = Some(ms);
        self.hist.selected_event = None;
        let other = before != now;
        if other || !matches!(self.hist.processes, ProcessPanel::Snapshot { .. }) {
            self.load_history_processes(ms, true);
        }
        other
    }

    /// A click on the chart: pins the cursor to that time, so moving the pointer no longer
    /// changes it. A click within `near` ms of the pinned time lets it follow the pointer again.
    pub fn click_history_time(&mut self, ms: i64, near: i64) -> bool {
        let same = self.hist.pinned && self.hist.cursor.is_some_and(|c| (c - ms).abs() <= near);
        self.hist.pinned = !same;
        self.inspect_history_time(ms)
    }

    /// Lets the cursor follow the pointer again.
    pub fn unpin_history(&mut self) {
        self.hist.pinned = false;
    }

    /// Zooms to a range (Unix ms), as a drag across the chart does.
    pub fn zoom_history(&mut self, from: i64, to: i64) {
        self.hist.custom = Some((from.min(to), from.max(to)));
        self.hist.cursor = None;
        self.hist.pinned = false;
        self.hist.selected_event = None;
        self.hist.processes = ProcessPanel::Hint;
        self.load_history();
    }

    /// One of the range buttons.
    pub fn set_history_range(&mut self, secs: i64) {
        self.history_range_secs = secs;
        self.hist.custom = None;
        self.hist.cursor = None;
        self.hist.pinned = false;
        self.hist.selected_event = None;
        self.hist.hover = None;
        self.hist.processes = ProcessPanel::Hint;
        self.load_history();
    }

    pub fn set_history_metric(&mut self, m: HistoryMetric) {
        if m == HistoryMetric::Gpu && !self.hist.data.as_ref().is_some_and(|d| d.has_gpu) {
            return;
        }
        self.history_metric = m;
        self.settings.history_metric = metric_key(m).to_string();
        self.save_prefs();
    }

    /// The arrow keys on the chart step through the samples; Home and End go to the ends.
    pub fn step_history(&mut self, key: &rune::Key) -> bool {
        let Some(d) = &self.hist.data else { return false };
        if d.points.is_empty() {
            return false;
        }
        let n = d.points.len();
        let base = self
            .hist
            .cursor
            .or_else(|| self.hist.selected_event.as_ref().map(|e| secs_to_ms(e.time)))
            .unwrap_or_else(|| secs_to_ms(d.points[n - 1].time));
        let current = nearest_point(&d.points, base).unwrap_or(n - 1);
        let index = match key {
            rune::Key::Home => 0,
            rune::Key::End => n - 1,
            rune::Key::Left => current.saturating_sub(1),
            rune::Key::Right => (current + 1).min(n - 1),
            _ => return false,
        };
        let t = secs_to_ms(d.points[index].time);
        self.hist.hover = None;
        self.inspect_history_time(t);
        true
    }

    /// Asks before clearing the shown computer's history.
    pub fn ask_clear_history(&mut self) {
        let machine = self.shown_history_machine();
        self.confirm = Some(ConfirmAction::ClearHistory { label: machine_name(&machine), machine });
    }

    /// Clears a computer's history after confirmation (Go: the Clear button's handler).
    pub fn clear_history_now(&mut self, machine: &str, label: &str) {
        match self.history.clear(machine) {
            Ok(()) => {
                if normalize_machine(machine) == "local" {
                    self.workflow = Default::default();
                }
                if normalize_machine(machine) == self.shown_history_machine() {
                    let h = &mut self.hist;
                    h.request += 1;
                    h.process_request += 1;
                    h.events_request += 1;
                    h.data = None;
                    h.cursor = None;
                    h.pinned = false;
                    h.hover = None;
                    h.selected_event = None;
                    h.custom = None;
                    h.events = None;
                    h.processes = ProcessPanel::Hint;
                    if let Ok(mut w) = h.watcher.lock() {
                        w.reset();
                    }
                    self.history_range_secs = 3600;
                }
                self.history_refreshed_ms = chrono::Utc::now().timestamp_millis();
                self.show_toast(format!("Monitoring history of {label} cleared."), String::new(), false);
                self.load_history();
                self.load_events();
            }
            Err(e) => {
                self.hist.storage_warning = e.clone();
                self.show_toast(e, String::new(), true);
            }
        }
    }

    // ---- Events ----

    /// Reloads the Events list with the current filters (Go: `loadMonitorEvents`).
    pub fn load_events(&mut self) {
        self.hist.events_request += 1;
        let seq = self.hist.events_request;
        let machine = self.shown_history_machine();
        let store = self.history.clone();
        let q = EventQuery {
            search: self.hist.event_search.text.clone(),
            kind: self.hist.event_type,
            severity: self.event_filter_severity,
            ..Default::default()
        };
        let limit = self.hist.event_limit;
        if self.hist.events.is_none() {
            self.hist.events_loading = true;
        }
        run_bg(
            self,
            move || store.events(&machine, &q, 0, limit),
            move |s, page| {
                if seq != s.hist.events_request {
                    return;
                }
                s.hist.events_loading = false;
                s.hist.events_warning = page.storage_warning.clone();
                s.hist.events_version = s.hist.events_version.wrapping_add(1);
                let version = s.hist.events_version;
                s.hist.events = Some(EventPage::from_backend(page, version));
            },
        );
    }

    /// Changing the filters starts again from the first page of rows.
    pub fn refilter_events(&mut self) {
        self.hist.event_limit = EVENT_PAGE;
        self.load_events();
    }

    pub fn show_more_events(&mut self) {
        self.hist.event_limit += EVENT_PAGE;
        self.load_events();
    }

    /// Opens the History tab at an event, half an hour either side (Go: `inspectMonitorEvent`).
    pub fn inspect_event(&mut self, e: &SystemEvent) {
        let t = e.timestamp_ms;
        self.hist.selected_event = Some(StoredEvent {
            id: e.id.clone(),
            time: t as f64 / 1000.0,
            kind: e.type_name.clone(),
            severity: e.severity.as_str().into(),
            title: e.title.clone(),
            message: e.detail.clone(),
            ..Default::default()
        });
        self.hist.cursor = Some(t);
        self.hist.hover = None;
        self.hist.custom = Some((t - 1_800_000, t + 1_800_000));
        self.workflow.visible = false;
        self.active_tab = ViewTab::History;
        self.load_history();
        self.load_history_processes(t, false);
    }

    /// The machine list for the pickers, read in the background.
    pub fn load_machine_list(&mut self) {
        let store = self.history.clone();
        run_bg(self, move || store.machine_list(), |s, list| s.hist.machine_list = list);
    }

    /// The machines the pickers offer: this computer, the shown one, the monitored ones and
    /// those with recorded history.
    pub fn picker_machines(&self) -> Vec<String> {
        let mut keys: Vec<String> = vec!["local".into(), self.shown_history_machine()];
        keys.extend(self.monitored_machines());
        keys.extend(self.hist.machine_list.iter().map(|m| m.key.clone()));
        let mut out: Vec<String> = Vec::new();
        for k in keys {
            let k = normalize_machine(&k);
            if !out.contains(&k) {
                out.push(k);
            }
        }
        out
    }

    pub fn picker_label(&self, key: &str) -> String {
        let name = if key == "local" { "This computer".to_string() } else { key.to_string() };
        if self.monitored_machines().iter().any(|m| m == key) { format!("{name} · monitoring") } else { name }
    }

    /// A current monitoring explanation belongs only to the computer whose history is shown.
    pub(super) fn live_gpu_note(&self, machine: &str) -> Option<&str> {
        [&self.local, &self.remote].into_iter()
            .filter(|ws| ws.monitor_running && ws.mon.machine == machine)
            .filter_map(|ws| ws.monitor_sample.as_deref())
            .find(|sample| !sample.gpu_note.trim().is_empty() && crate::backend::monitor::gpu_average(sample).is_none())
            .map(|sample| sample.gpu_note.as_str())
    }

    /// Looks for new alerts to pop up (Go: `announceMonitorEvents`).
    pub fn poll_event_popups(&mut self) {
        let store = self.history.clone();
        let watcher = self.hist.watcher.clone();
        let prefs = PopupPrefs::from_settings(&self.settings);
        run_bg_if(
            self,
            move || watcher.lock().map(|mut w| w.poll(&store, &prefs).1).unwrap_or(None),
            |s, popup| {
                let Some(p) = popup else { return false };
                s.show_toast(p.title, p.sub, false);
                true
            },
        );
    }

    pub(super) fn live_history(&self) -> bool {
        self.active_tab == ViewTab::History && !self.shell.hidden && !self.appearance_open
            && !self.workflow.visible && self.hist.custom.is_none() && self.hist.drag.is_none()
    }

    /// Update the right edge directly from the live monitor. Do not reload the
    /// database, process snapshots and alert list ten times per second.
    pub(super) fn history_sample(&mut self, which: MachineTab) -> bool {
        if !self.live_history() || self.settings.history_refresh_ms >= 1000 || self.hist.loading {
            return false;
        }
        let ws = self.ws(which);
        if self.shown_history_machine() != ws.mon.machine {
            return false;
        }
        let Some(sample) = ws.monitor_sample.as_ref() else { return false };
        let point = HistoryStore::live_point(sample);
        let at = sample.timestamp_ms;
        let Some(data) = self.hist.data.as_mut() else { return false };
        if data.points.last().is_some_and(|p| p.time >= point.time) { return false; }
        data.to_ms = data.to_ms.max(at);
        data.has_gpu |= metric_value(HistoryMetric::Gpu, &point).is_some();
        self.hist.chart_revision = self.hist.chart_revision.wrapping_add(1);
        data.points.push(point);
        true
    }

    fn history_tick(&mut self, elapsed_ms: u64) -> bool {
        if self.live_history() && !self.hist.loading && elapsed_ms >= self.settings.history_refresh_ms.max(1000) {
            self.load_history();
            return true;
        }
        false
    }

    pub(super) fn poll_history(&mut self, tx: &mut rune::Tx) -> bool {
        if !self.hist.updates_started || !self.live_history() || self.hist.loading {
            return false;
        }
        let elapsed = (chrono::Utc::now().timestamp_millis() - self.history_refreshed_ms).max(0) as u64;
        if self.history_tick(elapsed) { return true; }
        tx.wake_after(Duration::from_millis(self.settings.history_refresh_ms.max(1000) - elapsed));
        false
    }

    /// Starts the history timer once.
    pub fn start_history_updates(&mut self) {
        if self.hist.updates_started {
            return;
        }
        self.hist.updates_started = true;
        self.load_machine_list();
        self.poll_event_popups();
        let Some(handle) = self.handle.clone() else { return };
        let _ = std::thread::Builder::new().name("history-tick".into()).spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(5));
                handle.update_if(|s, _| {
                    s.poll_event_popups();
                    let showing = s.active_tab == ViewTab::Events && !s.appearance_open && !s.shell.hidden;
                    if showing { s.load_events(); }
                    showing
                });
            }
        });
    }

    /// What a tab needs when it opens (Go: `setTab`).
    pub fn on_tab_shown(&mut self, tab: ViewTab) {
        match tab {
            ViewTab::History => {
                self.load_machine_list();
                self.load_history();
            }
            ViewTab::Events => {
                self.load_machine_list();
                self.load_events();
            }
            _ => {}
        }
    }

    /// Switches tabs as the tab bar and Ctrl+1–4 do.
    /// The views read what they need when they open (`on_tab_shown`, from their `on_mount`).
    pub fn set_tab(&mut self, tab: ViewTab) {
        self.active_tab = tab;
    }

    /// Shows a toast for 3.5 seconds (9 for errors).
    pub fn show_toast(&mut self, title: String, sub: String, error: bool) {
        self.hist.toast_seq += 1;
        let id = self.hist.toast_seq;
        self.hist.toast = Some(Toast { id, title, sub, error });
        let Some(handle) = self.handle.clone() else { return };
        let _ = std::thread::Builder::new().name("toast".into()).spawn(move || {
            std::thread::sleep(Duration::from_millis(if error { 9000 } else { 3500 }));
            handle.update(move |s, _| {
                if s.hist.toast.as_ref().is_some_and(|t| t.id == id) {
                    s.hist.toast = None;
                }
            });
        });
    }

    pub fn set_popup_pref(&mut self, which: &str, on: bool) {
        match which {
            "first_run" => self.settings.alert_first_run = on,
            "unsigned" => self.settings.alert_unsigned = on,
            _ => self.settings.alert_resource = on,
        }
        self.save_prefs();
    }
}

/// Stores recorded alerts for the Events list of tests and scenes.
pub fn demo_store_events(store: &HistoryStore, machine: &str, now_ms: i64) {
    use crate::backend::monitor::{MonitorSample, ProcessSample};
    // A minute of high CPU makes the store raise a CPU alert; a new process records a start.
    for i in 0..90 {
        let t = now_ms - (90 - i) * 1000;
        let mut procs = vec![ProcessSample { pid: 4120, name: "rustc.exe".into(), user: "Lenovo".into(), cpu_pct: 92.0, start_time: 1, ..Default::default() }];
        if i > 40 {
            procs.push(ProcessSample { pid: 5150, name: "setup.exe".into(), user: "Lenovo".into(), cpu_pct: 2.0, start_time: 7, ..Default::default() });
        }
        let s = MonitorSample {
            timestamp_ms: t,
            cpu_pct: 97.0,
            mem_total: 16 << 30,
            mem_used: 9 << 30,
            total_process_count: procs.len(),
            processes: procs,
            ..Default::default()
        };
        store.record(machine, &s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pt(t: f64, cpu: f64) -> Point {
        Point { time: t, cpu, ..Default::default() }
    }

    #[test]
    fn history_refresh_respects_live_interval_and_zoom() {
        let mut state = AppState::default();
        state.active_tab = ViewTab::History;
        state.settings.history_refresh_ms = 10_000;
        assert!(!state.history_tick(5000));
        assert!(state.history_tick(10_000));
        state.hist.custom = Some((0, 60_000));
        assert!(!state.history_tick(20_000));
        state.hist.custom = None;
        state.settings.history_refresh_ms = 100;
        assert!(!state.history_tick(100));
        assert!(state.history_tick(1000));
        state.local.mon.machine = "local".into();
        state.local.monitor_sample = Some(Arc::new(crate::backend::monitor::MonitorSample {
            timestamp_ms: chrono::Utc::now().timestamp_millis() + 100, ..Default::default()
        }));
        assert!(state.history_sample(MachineTab::Local));
        assert!(!state.history_sample(MachineTab::Local));
    }

    #[test]
    fn nearest_point_and_gap() {
        let pts = vec![pt(10.0, 1.0), pt(11.0, 2.0), pt(12.0, 3.0), pt(40.0, 4.0)];
        assert_eq!(nearest_point(&pts, 0), Some(0));
        assert_eq!(nearest_point(&pts, 11_400), Some(1));
        assert_eq!(nearest_point(&pts, 11_500), Some(1), "ties go to the earlier sample");
        assert_eq!(nearest_point(&pts, 99_000), Some(3));
        assert_eq!(history_gap(&pts), 15.0);
    }

    #[test]
    fn smoothing_never_crosses_a_gap() {
        let pts = vec![pt(0.0, 0.0), pt(1.0, 100.0), pt(100.0, 0.0)];
        let s = smooth(&pts, |p| Some(p.cpu), 5.0, 15.0);
        assert!(s[0].unwrap() > 0.0 && s[1].unwrap() < 100.0);
        assert_eq!(s[2], Some(0.0));
    }

    #[test]
    fn gpu_smoothing_leaves_gaps_between_known_readings() {
        let mut pts = vec![pt(10.0, 0.0), pt(11.0, 0.0), pt(12.0, 0.0)];
        pts[0].gpu = Some(0.0);
        pts[2].gpu = Some(80.0);
        assert_eq!(smooth(&pts, |p| p.gpu, 5.0, 15.0), [Some(0.0), None, Some(80.0)]);
    }

    #[test]
    fn monotone_curve_stays_within_the_samples() {
        let pts = [[0.0, 0.0], [10.0, 100.0], [20.0, 100.0], [30.0, 0.0]];
        let curve = trace_smooth(&pts);
        assert!(curve.iter().all(|p| p[1] >= -0.001 && p[1] <= 100.001));
        assert_eq!(curve.first(), Some(&[0.0, 0.0]));
        assert_eq!(*curve.last().unwrap(), [30.0, 0.0]);
    }

    #[test]
    fn scales_round_up() {
        assert_eq!(nice_max(37.0), 50.0);
        assert_eq!(rate_max(3000.0), 4096.0);
        assert_eq!(rate_max(100.0), 100.0);
        assert_eq!(rate_max(5000.0), 8192.0);
        assert_eq!(span_label(300.0), "5 minutes");
        assert_eq!(span_label(3600.0), "1 hour");
        assert_eq!(span_label(5400.0), "1.5 hours");
        assert_eq!(span_label(259200.0), "72 hours");
    }

    #[test]
    fn domain_starts_at_the_first_sample() {
        let d = HistoryData { from_ms: 0, to_ms: 3_600_000, points: vec![pt(3000.0, 1.0)], ..Default::default() };
        let f = fit_domain(d.clone(), false);
        assert_eq!(f.from_ms, 3_000_000);
        assert_eq!(fit_domain(d, true).from_ms, 0);
        let d = HistoryData { from_ms: 0, to_ms: 3_600_000, points: vec![pt(3599.0, 1.0)], ..Default::default() };
        assert_eq!(fit_domain(d, false).from_ms, 3_600_000 - HISTORY_MIN_SPAN_MS);
    }

    #[test]
    fn coverage_says_what_is_shown() {
        let mut d = HistoryData { from_ms: 0, to_ms: 600_000, ..Default::default() };
        assert_eq!(coverage_text(&d, false, 3600), "No samples loaded");
        d.oldest = 5.0;
        assert_eq!(coverage_text(&d, false, 3600), "No samples in this range");
        d.points = vec![pt(1.0, 1.0), pt(2.0, 1.0)];
        let c = coverage_text(&d, false, 3600);
        assert!(c.starts_with("Last 1 hour (recorded 10 minutes) · 2 samples · "), "{c}");
        assert!(coverage_text(&d, true, 3600).starts_with("Custom range · 2 samples"));
    }

    #[test]
    fn events_load_filter_page_and_inspect() {
        let mut s = AppState::default();
        let now = chrono::Utc::now().timestamp_millis();
        demo_store_events(&s.history, "local", now);
        s.load_events();
        let page = s.hist.events.clone().unwrap();
        assert!(page.total >= 2, "{page:?}");
        assert!(page.events.iter().any(|e| e.kind == EventKind::ResourceCpu));
        s.hist.event_type = EventTypeFilter::Alerts;
        s.refilter_events();
        let alerts = s.hist.events.clone().unwrap();
        assert!(alerts.matching < alerts.total);
        assert!(alerts.events.iter().all(|e| e.kind.group() == "alerts"));
        s.hist.event_type = EventTypeFilter::All;
        s.hist.event_search = TextEdit::new("setup");
        s.refilter_events();
        assert!(s.hist.events.as_ref().unwrap().events.iter().all(|e| e.matches_search("setup")));

        let e = alerts.events[0].clone();
        s.inspect_event(&e);
        assert_eq!(s.active_tab, ViewTab::History);
        assert_eq!(s.hist.custom, Some((e.timestamp_ms - 1_800_000, e.timestamp_ms + 1_800_000)));
        assert!(s.hist.data.as_ref().is_some_and(|d| !d.points.is_empty()));
        assert!(matches!(s.hist.processes, ProcessPanel::Snapshot { .. }));
    }

    #[test]
    fn popups_wait_for_the_baseline_and_follow_the_preferences() {
        let mut s = AppState::default();
        let now = chrono::Utc::now().timestamp_millis();
        s.poll_event_popups();
        assert!(s.hist.toast.is_none());
        demo_store_events(&s.history, "local", now);
        s.poll_event_popups();
        // The newest alert pops up and the sub line counts the others (Go: `announceMonitorEvents`).
        let t = s.hist.toast.clone().expect("a pop-up for the new alerts");
        assert_eq!(t.title, "New executable: setup.exe", "{t:?}");
        assert!(t.sub.ends_with(" · 2 new alerts are in the Events tab."), "{t:?}");

        // With high-use pop-ups off, a newer alert is recorded but does not pop up.
        s.hist.toast = None;
        s.settings.alert_resource = false;
        demo_store_events(&s.history, "local", now + 600_000);
        s.poll_event_popups();
        assert!(s.hist.toast.is_none());
    }

    #[test]
    fn history_zoom_hover_and_keys() {
        let mut s = AppState::default();
        let now = chrono::Utc::now().timestamp_millis();
        demo_store_events(&s.history, "local", now);
        s.load_history();
        let d = s.hist.data.clone().unwrap();
        assert!(d.points.len() > 10);
        assert!(!d.events.is_empty(), "alerts come with the chart");
        assert!(s.step_history(&rune::Key::End));
        let last = s.hist.cursor.unwrap();
        assert!(s.step_history(&rune::Key::Left));
        assert!(s.hist.cursor.unwrap() < last);
        assert!(!alerts_near_in(&d, secs_to_ms(d.events[0].time)).is_empty());
        let txt = readout_text(&d, last, &[]);
        assert!(txt.contains("CPU 97%"), "{txt}");
        s.zoom_history(now - 60_000, now - 30_000);
        assert_eq!(s.hist.custom, Some((now - 60_000, now - 30_000)));
        s.set_history_range(900);
        assert!(s.hist.custom.is_none());
    }

    #[test]
    fn a_click_pins_the_time_until_clicked_again_or_the_range_changes() {
        let mut s = AppState::default();
        let now = chrono::Utc::now().timestamp_millis();
        demo_store_events(&s.history, "local", now);
        s.load_history();
        let d = s.hist.data.clone().unwrap();
        let (a, b) = (secs_to_ms(d.points[3].time), secs_to_ms(d.points[d.points.len() - 4].time));
        assert!(!s.hist.pinned, "hovering alone pins nothing");
        s.click_history_time(a, 1000);
        assert!(s.hist.pinned);
        assert_eq!(s.hist.cursor, Some(a));
        // A click elsewhere moves the pin; one on the pinned time lets go.
        s.click_history_time(b, 1000);
        assert!(s.hist.pinned);
        assert_eq!(s.hist.cursor, Some(b));
        s.click_history_time(b + 500, 1000);
        assert!(!s.hist.pinned);
        s.click_history_time(a, 1000);
        let esc = rune::KeyEvent { key: rune::Key::Escape, mods: rune::Mods::default() };
        assert!(crate::ui::shortcuts::history(&mut s, &esc));
        assert!(!s.hist.pinned);
        s.click_history_time(a, 1000);
        s.set_history_range(900);
        assert!(!s.hist.pinned);
    }
}

pub(super) fn disk_present(p: &Point) -> bool {
    p.disk_active.is_some() || p.disk_read > 0.0 || p.disk_write > 0.0
}
