//! Monitoring history and events for every computer, kept for 72 hours in a file per computer
//! beside the settings (a port of the Go app's `internal/history`).
//!
//! [`HistoryStore`] is the app's entry point. It is cheap to clone (clones share the same
//! data), every method takes `&self`, and it can be used from any thread. Each computer's file
//! is loaded the first time it is used ([`HistoryStore::open_machine`] loads it ahead of time).
//!
//! ```text
//! record(machine, &MonitorSample)              store one monitor sample
//! points(machine, Metric, TimeRange, n)        one metric over a range, averaged to n points
//! points_for(machine, range_secs)              all metrics over the last range_secs (chart)
//! processes_at(machine, time_ms)               busiest processes recorded near a time (hover)
//! events(machine, &EventQuery, page, size)     events, newest first: search, filters, paging
//! query(machine, &HistoryQuery)                the Go app's monitorHistory call, unchanged
//! machine_list() / machines()                  computers with recorded history
//! clear(machine)                               delete one computer's history
//! EventWatcher::poll(&store, &PopupPrefs)      the pop-up to show for newly recorded alerts
//! ```
//!
//! Machine keys are `"local"` for this computer and an SSH key such as `root@host:22` for a
//! server. Times in this API are Unix milliseconds; the file stores Unix seconds like Go.

// Parts of this API are wired into the UI in a later round.
#![allow(dead_code)]

use crate::backend::monitor::{MonitorSample, gpu_average};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};

pub use super::history_store::{
    Event as StoredEvent, HistProcess, HistorySample, MachineHistory, Point, Query as HistoryQuery,
    QueryResult as HistoryResult, event_group,
};
use super::history_store::{RETENTION_SECS, now_secs};

#[cfg(not(windows))]
use super::identity_other as identity;
#[cfg(windows)]
use super::identity_windows as identity;

/// The key of this computer's history.
pub const LOCAL: &str = "local";
/// Rows the Events list shows at first and adds per "Show more" (Go: `EVENT_PAGE`).
pub const EVENT_PAGE: usize = 200;

/// One chart sample. The first fields are what the History view has always used; the rest
/// were added for the full port.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HistoryPoint {
    pub timestamp_ms: i64,
    pub cpu_pct: f32,
    pub mem_pct: f32,
    /// GPU use, 0 without GPU data (see `gpu`).
    pub gpu_pct: f32,
    pub net_rx_bps: f64,
    pub net_tx_bps: f64,
    /// The busiest processes (name, CPU %, memory bytes). Only the last point returned by
    /// [`HistoryStore::points_for`] carries them, from the snapshot nearest to it.
    pub top_procs: Vec<(String, f32, u64)>,
    /// GPU use, None when no GPU reported it.
    #[serde(default)]
    pub gpu: Option<f32>,
    #[serde(default)]
    pub disk_read_bps: f64,
    #[serde(default)]
    pub disk_write_bps: f64,
    #[serde(default)]
    pub disk_active_pct: Option<f32>,
    #[serde(default)]
    pub cpu_temp_c: Option<f32>,
}

impl HistoryPoint {
    fn from_point(p: &Point) -> Self {
        Self {
            timestamp_ms: secs_to_ms(p.time),
            cpu_pct: p.cpu as f32,
            mem_pct: p.memory as f32,
            gpu_pct: p.gpu.unwrap_or(0.0) as f32,
            net_rx_bps: p.rx,
            net_tx_bps: p.tx,
            top_procs: Vec::new(),
            gpu: p.gpu.map(|v| v as f32),
            disk_read_bps: p.disk_read,
            disk_write_bps: p.disk_write,
            disk_active_pct: p.disk_active.map(|v| v as f32),
            cpu_temp_c: p.cpu_temp.map(|v| v as f32),
        }
    }
}

fn secs_to_ms(s: f64) -> i64 {
    (s * 1000.0).round() as i64
}
fn ms_to_secs(ms: i64) -> f64 {
    ms as f64 / 1000.0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EventSeverity {
    Info,
    Notice,
    Warning,
}

impl EventSeverity {
    /// The Go app's name: `info`, `notice` or `warning`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Notice => "notice",
            Self::Warning => "warning",
        }
    }
    pub fn parse(s: &str) -> Self {
        match s {
            "warning" => Self::Warning,
            "notice" => Self::Notice,
            _ => Self::Info,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EventKind {
    ResourceCpu,
    ResourceMemory,
    ResourceGpu,
    /// Any other event type (none are recorded today).
    ProcessEvent,
    ProcessStart,
    ProcessExit,
    /// A program ran for the first time in the recorded history.
    ProcessNew,
    /// A program started whose signature Windows could not verify.
    ProcessUnsigned,
}

impl EventKind {
    pub const ALL: [EventKind; 7] = [
        Self::ProcessStart,
        Self::ProcessExit,
        Self::ProcessNew,
        Self::ProcessUnsigned,
        Self::ResourceCpu,
        Self::ResourceMemory,
        Self::ResourceGpu,
    ];

    /// The Go app's event type (`process_start`, `resource_cpu`, ...).
    pub fn type_name(self) -> &'static str {
        match self {
            Self::ResourceCpu => "resource_cpu",
            Self::ResourceMemory => "resource_memory",
            Self::ResourceGpu => "resource_gpu",
            Self::ProcessEvent => "other",
            Self::ProcessStart => "process_start",
            Self::ProcessExit => "process_exit",
            Self::ProcessNew => "process_new",
            Self::ProcessUnsigned => "process_unsigned",
        }
    }
    pub fn from_type(t: &str) -> Self {
        match t {
            "resource_cpu" => Self::ResourceCpu,
            "resource_memory" => Self::ResourceMemory,
            "resource_gpu" => Self::ResourceGpu,
            "process_start" => Self::ProcessStart,
            "process_exit" => Self::ProcessExit,
            "process_new" => Self::ProcessNew,
            "process_unsigned" => Self::ProcessUnsigned,
            _ => Self::ProcessEvent,
        }
    }
    /// The label the Events list shows for the type (Go: `eventTypeLabel`).
    pub fn label(self) -> &'static str {
        match self {
            Self::ProcessStart => "Process start",
            Self::ProcessExit => "Process exit",
            Self::ProcessNew => "First run",
            Self::ProcessUnsigned => "Signature alert",
            Self::ResourceCpu => "CPU alert",
            Self::ResourceMemory => "Memory alert",
            Self::ResourceGpu => "GPU alert",
            Self::ProcessEvent => "Event",
        }
    }
    /// `alerts`, `processes` or `other`.
    pub fn group(self) -> &'static str {
        event_group(self.type_name())
    }
}

/// An event as the UI shows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SystemEvent {
    pub timestamp_ms: i64,
    pub machine: String,
    pub kind: EventKind,
    pub severity: EventSeverity,
    pub title: String,
    /// The event's message (Go: `message`).
    pub detail: String,
    /// Unique per event; stays the same across restarts.
    #[serde(default)]
    pub id: String,
    /// The Go app's type name, kept for types this version does not know.
    #[serde(default)]
    pub type_name: String,
    /// The process a process event is about.
    #[serde(default)]
    pub process: Option<HistProcess>,
    /// For resource alerts: `cpu`, `memory` or `gpu`, the value and the threshold.
    #[serde(default)]
    pub metric: String,
    #[serde(default)]
    pub value: f64,
    #[serde(default)]
    pub threshold: f64,
}

impl SystemEvent {
    fn from_stored(machine: &str, e: &StoredEvent) -> Self {
        Self {
            timestamp_ms: secs_to_ms(e.time),
            machine: machine.to_string(),
            kind: EventKind::from_type(&e.kind),
            severity: EventSeverity::parse(&e.severity),
            title: e.title.clone(),
            detail: e.message.clone(),
            id: e.id.clone(),
            type_name: e.kind.clone(),
            process: e.process.clone(),
            metric: e.metric.clone(),
            value: e.value,
            threshold: e.threshold,
        }
    }

    /// Whether the list shows the message: a process start or exit message only repeats the
    /// title and PID.
    pub fn shows_message(&self) -> bool {
        !self.detail.is_empty() && !matches!(self.kind, EventKind::ProcessStart | EventKind::ProcessExit)
    }

    /// The meta line under an event: PID, user, publisher and, for alerts, the value and the
    /// threshold, as in "PID 42 · alice · Microsoft Windows" or "cpu 95% (threshold 90%)".
    pub fn details(&self) -> String {
        let mut parts = Vec::new();
        if let Some(p) = &self.process {
            parts.push(format!("PID {}", p.pid));
            if !p.user.is_empty() {
                parts.push(p.user.clone());
            }
            if !p.publisher.is_empty() {
                parts.push(p.publisher.clone());
            }
        }
        if !self.metric.is_empty() {
            parts.push(format!("{} {} (threshold {})", self.metric, pct0(self.value), pct0(self.threshold)));
        }
        parts.join(" · ")
    }

    /// Whether the event matches a search (Go: `filteredMonitorEvents`): the words are looked
    /// for in the title, message, type and the process's name, path, user, publisher and PID.
    pub fn matches_search(&self, query: &str) -> bool {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return true;
        }
        let mut hay = vec![self.title.clone(), self.detail.clone(), self.type_name.clone()];
        if let Some(p) = &self.process {
            hay.extend([p.name.clone(), p.cmd.clone(), p.user.clone(), p.publisher.clone(), p.pid.to_string()]);
        }
        hay.retain(|s| !s.is_empty());
        hay.join(" ").to_lowercase().contains(&q)
    }
}

fn pct0(v: f64) -> String {
    format!("{}%", v.round() as i64)
}

/// Which events to list (the Go app's "event type" choices).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EventTypeFilter {
    #[default]
    All,
    /// First runs, signature alerts and high-use alerts.
    Alerts,
    /// Process starts and exits.
    Processes,
    Kind(EventKind),
}

impl EventTypeFilter {
    pub fn accepts(self, e: &SystemEvent) -> bool {
        self.accepts_kind(&e.type_name)
    }

    pub fn accepts_kind(self, type_name: &str) -> bool {
        match self {
            Self::All => true,
            Self::Alerts => event_group(type_name) == "alerts",
            Self::Processes => event_group(type_name) == "processes",
            Self::Kind(k) => EventKind::from_type(type_name) == k,
        }
    }
}

fn stored_matches_search(e: &StoredEvent, needle: &str, scratch: &mut String) -> bool {
    if needle.is_empty() {
        return true;
    }
    scratch.clear();
    let mut push_part = |s: &str| {
        if s.is_empty() {
            return;
        }
        if !scratch.is_empty() {
            scratch.push(' ');
        }
        scratch.push_str(s);
    };
    push_part(&e.title);
    push_part(&e.message);
    push_part(&e.kind);
    if let Some(p) = &e.process {
        push_part(&p.name);
        push_part(&p.cmd);
        push_part(&p.user);
        push_part(&p.publisher);
        if !scratch.is_empty() {
            scratch.push(' ');
        }
        use std::fmt::Write;
        let _ = write!(scratch, "{}", p.pid);
    }
    if scratch.is_ascii() {
        scratch.make_ascii_lowercase();
        scratch.contains(needle)
    } else {
        scratch.to_lowercase().contains(needle)
    }
}

/// Filters for [`HistoryStore::events`].
#[derive(Debug, Clone, Default)]
pub struct EventQuery {
    /// Words to look for (see [`SystemEvent::matches_search`]); empty for all.
    pub search: String,
    pub kind: EventTypeFilter,
    pub severity: Option<EventSeverity>,
    /// Only events at or after / at or before these times (Unix ms).
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
}

/// One page of events, newest first.
#[derive(Debug, Clone, Default)]
pub struct EventPage {
    pub events: Vec<SystemEvent>,
    /// Events that match the filters.
    pub matching: usize,
    /// Events recorded for the computer.
    pub total: usize,
    pub page: usize,
    pub page_size: usize,
    /// Whether later pages hold more matching events.
    pub has_more: bool,
    /// Set when the history could not be saved, compacted or opened.
    pub storage_warning: String,
}

impl EventPage {
    /// The count line of the Events list: "12 events" or "3 of 12 events".
    pub fn count_label(&self) -> String {
        if self.matching == self.total {
            format!("{} events", self.total)
        } else {
            format!("{} of {} events", self.matching, self.total)
        }
    }
}

/// A chart series for [`HistoryStore::points`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Metric {
    /// Percent.
    Cpu,
    /// Percent.
    Memory,
    /// Percent; None where no GPU reported it.
    Gpu,
    /// Bytes per second.
    NetRx,
    NetTx,
    DiskRead,
    DiskWrite,
    /// Percent; None where not reported.
    DiskActive,
    /// Degrees Celsius; None where not reported.
    CpuTemp,
}

impl Metric {
    fn value(self, p: &Point) -> Option<f64> {
        match self {
            Self::Cpu => Some(p.cpu),
            Self::Memory => Some(p.memory),
            Self::Gpu => p.gpu,
            Self::NetRx => Some(p.rx),
            Self::NetTx => Some(p.tx),
            Self::DiskRead => Some(p.disk_read),
            Self::DiskWrite => Some(p.disk_write),
            Self::DiskActive => p.disk_active,
            Self::CpuTemp => p.cpu_temp,
        }
    }
}

/// One value of a metric at a time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MetricPoint {
    pub timestamp_ms: i64,
    pub value: Option<f64>,
}

/// A time range in Unix milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeRange {
    pub from_ms: i64,
    pub to_ms: i64,
}

impl TimeRange {
    /// The last `secs` seconds up to now.
    pub fn last(secs: i64) -> Self {
        let to_ms = chrono::Utc::now().timestamp_millis();
        Self { from_ms: to_ms - secs * 1000, to_ms }
    }
}

/// The processes recorded at one moment.
#[derive(Debug, Clone, Default)]
pub struct ProcessesAt {
    /// When the snapshot was taken (Unix ms); within 30 seconds of the time asked for.
    pub time_ms: i64,
    /// The busiest processes, by CPU and then memory, at most 30.
    pub processes: Vec<HistProcess>,
}

/// A computer with recorded history (Go: `Machine`).
#[derive(Debug, Clone, PartialEq)]
pub struct MachineInfo {
    pub key: String,
    pub local: bool,
    /// The newest sample (Unix ms) or, for a file not open, when it last changed; 0 if unknown.
    pub newest_ms: i64,
}

/// Which alerts pop up (the Go app's `alertFirstRun`, `alertUnsigned`, `alertResource`
/// settings). Events are recorded either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PopupPrefs {
    pub first_run: bool,
    pub unsigned: bool,
    pub resource: bool,
}

impl Default for PopupPrefs {
    fn default() -> Self {
        Self { first_run: true, unsigned: true, resource: true }
    }
}

impl PopupPrefs {
    pub fn from_settings(s: &crate::settings::Settings) -> Self {
        Self { first_run: s.alert_first_run, unsigned: s.alert_unsigned, resource: s.alert_resource }
    }

    /// Whether an event may pop up (Go: `alertAllowed`). Only alerts ever do.
    pub fn allows(&self, e: &SystemEvent) -> bool {
        match e.kind {
            EventKind::ProcessNew => self.first_run,
            EventKind::ProcessUnsigned => self.unsigned,
            _ if e.type_name.starts_with("resource_") => self.resource,
            _ => false,
        }
    }
}

/// A pop-up for new alerts: the newest alert's title, and its message with a count of the
/// others (Go: `announceMonitorEvents`).
#[derive(Debug, Clone, PartialEq)]
pub struct Popup {
    pub title: String,
    pub sub: String,
    pub event_id: String,
}

/// Picks out events recorded since the last poll and says which pop-up to show for them. The
/// first poll for a computer only learns what is already there, so old alerts do not pop up.
#[derive(Debug, Clone, Default)]
pub struct EventWatcher {
    machine: String,
    known: HashSet<String>,
    baseline: bool,
    events_gen: u64,
    clear_gen: u64,
    last_len: usize,
    last_id: Option<String>,
}

impl EventWatcher {
    pub fn new(machine: &str) -> Self {
        Self { machine: normalize_machine(machine), ..Default::default() }
    }

    pub fn machine(&self) -> &str {
        &self.machine
    }

    /// Follows another computer; its existing events become the new baseline.
    pub fn set_machine(&mut self, machine: &str) {
        let machine = normalize_machine(machine);
        if machine != self.machine {
            *self = Self::new(&machine);
        }
    }

    /// Forgets what was seen (after the history is cleared).
    pub fn reset(&mut self) {
        let m = self.machine.clone();
        *self = Self::new(&m);
    }

    /// The new events since the last poll, newest first, and the pop-up to show for them.
    pub fn poll(&mut self, store: &HistoryStore, prefs: &PopupPrefs) -> (Vec<SystemEvent>, Option<Popup>) {
        let machine = if self.machine.is_empty() { LOCAL.to_string() } else { self.machine.clone() };
        enum PollDelta {
            Unchanged,
            Incremental {
                fresh: Vec<SystemEvent>,
                events_gen: u64,
                clear_gen: u64,
                last_len: usize,
                last_id: Option<String>,
                compact_known: Option<HashSet<String>>,
            },
            Reset {
                fresh: Vec<SystemEvent>,
                known: HashSet<String>,
                events_gen: u64,
                clear_gen: u64,
                last_len: usize,
                last_id: Option<String>,
            },
        }
        let Ok(delta) = store.with_store(&machine, |h| {
            let cur_gen = h.events_gen();
            let cur_clear = h.clear_gen();
            let all = h.all_events();
            let cur_len = all.len();
            let cur_last = all.back().map(|e| e.id.as_str());
            if self.baseline
                && cur_gen == self.events_gen
                && cur_clear == self.clear_gen
                && cur_len == self.last_len
                && cur_last == self.last_id.as_deref()
            {
                return PollDelta::Unchanged;
            }
            let last_id = cur_last.map(str::to_owned);
            if !self.baseline || cur_clear != self.clear_gen {
                let known: HashSet<String> = all.iter().map(|e| e.id.clone()).collect();
                let fresh = if self.baseline {
                    all.iter()
                        .rev()
                        .filter(|e| !self.known.contains(&e.id))
                        .map(|e| SystemEvent::from_stored(&machine, e))
                        .collect()
                } else {
                    Vec::new()
                };
                return PollDelta::Reset {
                    fresh,
                    known,
                    events_gen: cur_gen,
                    clear_gen: cur_clear,
                    last_len: cur_len,
                    last_id,
                };
            }
            let mut fresh = Vec::new();
            for e in all.iter().rev() {
                if self.known.contains(&e.id) {
                    break;
                }
                fresh.push(SystemEvent::from_stored(&machine, e));
            }
            let compact_known = (self.known.len() + fresh.len() > 6000)
                .then(|| all.iter().map(|e| e.id.clone()).collect());
            PollDelta::Incremental {
                fresh,
                events_gen: cur_gen,
                clear_gen: cur_clear,
                last_len: cur_len,
                last_id,
                compact_known,
            }
        }) else {
            return (Vec::new(), None);
        };
        let fresh = match delta {
            PollDelta::Unchanged => return (Vec::new(), None),
            PollDelta::Reset { fresh, known, events_gen, clear_gen, last_len, last_id } => {
                self.known = known;
                self.baseline = true;
                self.events_gen = events_gen;
                self.clear_gen = clear_gen;
                self.last_len = last_len;
                self.last_id = last_id;
                fresh
            }
            PollDelta::Incremental { fresh, events_gen, clear_gen, last_len, last_id, compact_known } => {
                if let Some(known) = compact_known {
                    self.known = known;
                } else {
                    for e in &fresh {
                        self.known.insert(e.id.clone());
                    }
                }
                self.events_gen = events_gen;
                self.clear_gen = clear_gen;
                self.last_len = last_len;
                self.last_id = last_id;
                fresh
            }
        };
        let popup = popup_for(&fresh, prefs);
        (fresh, popup)
    }
}

/// The pop-up for new events, newest first, or None when no alert among them may pop up.
pub fn popup_for(fresh: &[SystemEvent], prefs: &PopupPrefs) -> Option<Popup> {
    let alerts: Vec<&SystemEvent> =
        fresh.iter().filter(|e| event_group(&e.type_name) == "alerts" && prefs.allows(e)).collect();
    let latest = alerts.first()?;
    let more = alerts.len() - 1;
    let mut sub = latest.detail.clone();
    if more > 0 {
        sub.push_str(&format!(" · {} new alerts are in the Events tab.", more + 1));
    }
    Some(Popup { title: latest.title.clone(), sub, event_id: latest.id.clone() })
}

/// `"local"` for this computer (empty or any case of "local"), otherwise the key trimmed.
pub fn normalize_machine(machine: &str) -> String {
    let m = machine.trim();
    if m.is_empty() || m.eq_ignore_ascii_case(LOCAL) { LOCAL.to_string() } else { m.to_string() }
}

/// The Go app's key for a server: user, lower-case host and port (22 by default), so two
/// accounts on one server, or two servers behind one address, keep separate histories.
pub fn remote_key(user: &str, host: &str, port: &str) -> String {
    let port = port.trim();
    let port = if port.is_empty() { "22" } else { port };
    format!("{}@{}:{}", user.trim(), host.trim().to_lowercase(), port)
}

fn key_hash(machine: &str) -> String {
    let sum = Sha256::digest(machine.as_bytes());
    sum[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// This app's history file for a computer. The Go app's files (see [`go_history_file_name`])
/// use other names, so both apps can run without writing to the same file.
pub fn history_file_name(machine: &str) -> String {
    if machine == LOCAL {
        "monitor-history-rune.jsonl".into()
    } else {
        format!("monitor-history-rune-{}.jsonl", key_hash(machine))
    }
}

/// The Go app's file name for a computer's history. When this app has no file for a computer
/// yet, it starts from a copy of the Go app's.
pub fn go_history_file_name(machine: &str) -> String {
    if machine == LOCAL {
        "monitor-history.jsonl".into()
    } else {
        format!("monitor-history-{}.jsonl", key_hash(machine))
    }
}

/// The folder the history files are kept in: the settings folder.
pub fn history_dir() -> PathBuf {
    crate::settings::settings_dir()
}

/// Tests and headless screenshot runs keep history in memory only.
fn history_isolated() -> bool {
    cfg!(test) || std::env::var_os("KAMKM_THEME").is_some() || std::env::var_os("KAMKM_MODE").is_some()
}

#[derive(Default)]
struct Slot {
    history: Option<MachineHistory>,
    error: Option<String>,
    /// A background thread is loading the file.
    loading: bool,
    /// The store was closed; a loader that has not started yet does nothing.
    closed: bool,
}

struct PendingSample {
    point: Point,
    processes: Vec<HistProcess>,
    /// When `None`, `processes` serves as both the snapshot candidate list and the activity list
    /// without duplicating the `Vec<HistProcess>`.
    activity: Option<Vec<HistProcess>>,
    activity_complete: bool,
}

impl PendingSample {
    fn record_into(&self, h: &mut MachineHistory, pre_identified: Option<&HashMap<(i64, i64), HistProcess>>) {
        let activity = self.activity.as_deref().unwrap_or(&self.processes);
        h.record_parts(&self.point, &self.processes, activity, self.activity_complete, pre_identified);
    }
}

#[derive(Default)]
struct Inner {
    slots: HashMap<String, Arc<Mutex<Slot>>>,
    /// Samples that arrived while their computer's file was loading.
    pending: HashMap<String, Vec<PendingSample>>,
    /// Fallback executable paths of this computer's processes (when `p.cmd` was empty),
    /// keyed by `(pid, start_time)`.
    paths: HashMap<(u32, u64), String>,
}

/// Every computer's history. See the module documentation.
#[derive(Clone)]
pub struct HistoryStore {
    limits: Arc<Mutex<[u8; 3]>>,
    dir: Option<PathBuf>,
    inner: Arc<Mutex<Inner>>,
}

impl std::fmt::Debug for HistoryStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HistoryStore").field("dir", &self.dir).finish()
    }
}

impl Default for HistoryStore {
    /// The app's history: saved in the settings folder, except in tests and screenshot runs,
    /// which keep it in memory. Nothing is read until a computer's history is first used.
    fn default() -> Self {
        if history_isolated() { Self::memory() } else { Self::with_dir(history_dir()) }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl HistoryStore {
    /// History kept in memory and never saved.
    pub fn memory() -> Self {
        Self { limits: Arc::new(Mutex::new([90, 90, 95])), dir: None, inner: Arc::default() }
    }

    /// History saved in `dir`, a file per computer.
    pub fn with_dir(dir: impl Into<PathBuf>) -> Self {
        Self { limits: Arc::new(Mutex::new([90, 90, 95])), dir: Some(dir.into()), inner: Arc::default() }
    }

    /// Like [`HistoryStore::default`], and starts loading this computer's history on a
    /// background thread so the first sample does not wait for it.
    pub fn for_app() -> Self {
        let store = Self::default();
        if store.dir.is_some() {
            let s = store.clone();
            let _ = std::thread::Builder::new().name("history-load".into()).spawn(move || {
                let _ = s.open_machine(LOCAL);
            });
        }
        store
    }

    /// The folder the files are kept in; None for a history in memory.
    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    fn slot(&self, machine: &str) -> Arc<Mutex<Slot>> {
        lock(&self.inner).slots.entry(machine.to_string()).or_default().clone()
    }

    fn load_slot(&self, machine: &str, slot: &mut Slot) {
        if slot.history.is_some() || slot.error.is_some() {
            return;
        }
        let local = machine == LOCAL;
        match &self.dir {
            None => slot.history = Some(MachineHistory::memory(machine)),
            Some(dir) => {
                let path = dir.join(history_file_name(machine));
                seed_from_go_file(dir, machine, &path);
                match MachineHistory::open_machine(&path, machine, local, now_secs()) {
                    Ok(h) => slot.history = Some(h),
                    Err(e) => slot.error = Some(format!("Monitoring history is unavailable: {e}")),
                }
            }
        }
    }

    /// Runs `f` on a computer's history, loading it first if needed.
    pub fn with_store<R>(&self, machine: &str, f: impl FnOnce(&mut MachineHistory) -> R) -> Result<R, String> {
        let machine = normalize_machine(machine);
        let slot = self.slot(&machine);
        let mut guard = lock(&slot);
        self.load_slot(&machine, &mut guard);
        self.run_loaded(&machine, &mut guard, f)
    }

    pub fn set_limits(&self, limits: [u8; 3]) {
        *lock(&self.limits) = limits.map(|v| v.clamp(20, 100));
    }

    fn run_loaded<R>(&self, machine: &str, slot: &mut Slot, f: impl FnOnce(&mut MachineHistory) -> R) -> Result<R, String> {
        if let Some(e) = &slot.error {
            return Err(e.clone());
        }
        let h = slot.history.as_mut().ok_or("Monitoring history is unavailable")?;
        h.limits = *lock(&self.limits);
        let pending = lock(&self.inner).pending.remove(machine).unwrap_or_default();
        for s in &pending {
            s.record_into(h, None);
        }
        Ok(f(h))
    }

    /// Loads a computer's history now (from any thread) so later calls do not wait for it.
    pub fn open_machine(&self, machine: &str) -> Result<(), String> {
        self.with_store(machine, |_| ())
    }

    /// Stores one monitor sample for a computer: the chart values, a process snapshot every
    /// ten seconds, process events and high-use alerts. Never blocks on a file that is still
    /// loading: the sample is kept and recorded once the file is ready.
    pub fn record(&self, machine: &str, sample: &MonitorSample) {
        let machine = normalize_machine(machine);
        let pending = self.pending_from_monitor(&machine, sample);
        self.record_pending(&machine, pending);
    }

    /// Stores a sample that is already in the history's own terms, for monitors that report
    /// more than [`MonitorSample`] holds (disk, temperature, the full process list).
    pub fn record_sample(&self, machine: &str, sample: HistorySample) {
        let machine = normalize_machine(machine);
        let pending = PendingSample {
            point: sample.point,
            processes: sample.processes,
            activity: Some(sample.activity),
            activity_complete: sample.activity_complete,
        };
        self.record_pending(&machine, pending);
    }

    fn record_pending(&self, machine: &str, sample: PendingSample) {
        let slot = self.slot(machine);
        let mut guard = match slot.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => {
                lock(&self.inner).pending.entry(machine.to_string()).or_default().push(sample);
                return;
            }
        };
        if guard.history.is_none() && guard.error.is_none() && self.dir.is_some() {
            // Load the file on another thread; the sample is recorded once it is ready.
            lock(&self.inner).pending.entry(machine.to_string()).or_default().push(sample);
            if guard.loading {
                return;
            }
            guard.loading = true;
            drop(guard);
            let (store, slot2, m) = (self.clone(), slot.clone(), machine.to_string());
            let spawned = std::thread::Builder::new().name("history-load".into()).spawn(move || {
                let mut g = lock(&slot2);
                if !g.closed {
                    store.load_slot(&m, &mut g);
                    let _ = store.run_loaded(&m, &mut g, |_| ());
                }
                g.loading = false;
            });
            if spawned.is_err() {
                let mut g = lock(&slot);
                g.loading = false;
                self.load_slot(machine, &mut g);
                let _ = self.run_loaded(machine, &mut g, |_| ());
            }
            return;
        }
        self.load_slot(machine, &mut guard);
        // Run slow Authenticode/signature checks for newly started processes outside the
        // Slot mutex so UI queries never block on disk/crypto verification.
        let pre_identified = if let Some(h) = guard.history.as_ref() {
            let activity = sample.activity.as_deref().unwrap_or(&sample.processes);
            let unseen = h.unseen_activity(sample.point.time, activity, sample.activity_complete);
            if !unseen.is_empty() {
                let identify = h.identify_fn();
                drop(guard);
                let mut map = HashMap::with_capacity(unseen.len());
                for p in unseen {
                    let key = (p.pid, p.start);
                    map.insert(key, identify(p));
                }
                guard = lock(&slot);
                Some(map)
            } else {
                None
            }
        } else {
            None
        };
        let _ = self.run_loaded(machine, &mut guard, |h| sample.record_into(h, pre_identified.as_ref()));
    }

    pub(crate) fn live_point(s: &MonitorSample) -> Point {
        let memory = if s.mem_total > 0 { 100.0 * s.mem_used as f64 / s.mem_total as f64 } else { 0.0 };
        Point {
            time: ms_to_secs(s.timestamp_ms),
            cpu: s.cpu_pct as f64,
            memory,
            gpu: gpu_average(s).map(f64::from),
            rx: s.net_rx_bps,
            tx: s.net_tx_bps,
            disk_read: s.disk.map_or(0.0, |d| d.read),
            disk_write: s.disk.map_or(0.0, |d| d.write),
            disk_active: s.disk.and_then(|d| d.active),
            cpu_temp: s.disk.and_then(|d| d.temp_c),
            ..Default::default()
        }
    }

    fn pending_from_monitor(&self, machine: &str, s: &MonitorSample) -> PendingSample {
        let point = Self::live_point(s);
        // Only fall back to process_image_path for this computer's processes whose `cmd` is empty.
        let resolve = machine == LOCAL && self.dir.is_some();
        let need_fallback = resolve && s.processes.iter().any(|p| p.cmd.is_empty());
        let mut inner = if need_fallback { Some(lock(&self.inner)) } else { None };
        let mut seen = if need_fallback { HashSet::with_capacity(s.processes.len()) } else { HashSet::new() };
        let processes: Vec<HistProcess> = s
            .processes
            .iter()
            .map(|p| {
                let mut hp = HistProcess {
                    pid: p.pid as i64,
                    start: p.start_time as i64,
                    name: p.name.clone(),
                    user: p.user.clone(),
                    cmd: p.cmd.clone(),
                    cpu: p.cpu_pct as f64,
                    rss: p.mem_bytes as i64,
                    memory: if s.mem_total > 0 { 100.0 * p.mem_bytes as f64 / s.mem_total as f64 } else { 0.0 },
                    ..Default::default()
                };
                if hp.cmd.is_empty()
                    && let Some(inner) = inner.as_mut()
                {
                    let key = (p.pid, p.start_time);
                    let path = inner
                        .paths
                        .entry(key)
                        .or_insert_with(|| identity::process_image_path(p.pid).unwrap_or_default());
                    hp.cmd = path.clone();
                    seen.insert(key);
                }
                hp
            })
            .collect();
        if let Some(inner) = inner.as_mut() {
            // Forget processes that have gone, but not on every sample.
            if inner.paths.len() > 4 * seen.len().max(64) {
                inner.paths.retain(|k, _| seen.contains(k));
            }
        }
        let complete = s.total_process_count > 0 && processes.len() >= s.total_process_count;
        PendingSample { point, processes, activity: None, activity_complete: complete }
    }

    /// The Go app's `monitorHistory` call: points, events and a snapshot for a range.
    pub fn query(&self, machine: &str, q: &HistoryQuery) -> Result<HistoryResult, String> {
        self.with_store(machine, |h| h.query(q, now_secs()))
    }

    /// One metric between two times, averaged into at most `max_points` points (600 if 0,
    /// at most 2000). Ranges reach back at most 72 hours.
    pub fn points(&self, machine: &str, metric: Metric, range: TimeRange, max_points: usize) -> Vec<MetricPoint> {
        let q = HistoryQuery {
            from: ms_to_secs(range.from_ms),
            to: ms_to_secs(range.to_ms),
            points: max_points,
            event_limit: 1,
            event_type: "none".into(),
            ..Default::default()
        };
        self.query(machine, &q)
            .map(|r| {
                r.points
                    .iter()
                    .map(|p| MetricPoint { timestamp_ms: secs_to_ms(p.time), value: metric.value(p) })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Every metric over the last `range_secs` seconds, at most 1000 points, for the History
    /// chart. The last point carries the busiest processes from the snapshot nearest to it.
    pub fn points_for(&self, machine: &str, range_secs: i64) -> Vec<HistoryPoint> {
        let now = now_secs();
        let q = HistoryQuery {
            from: now - range_secs as f64,
            to: now,
            points: 1000,
            event_limit: 1,
            event_type: "none".into(),
            ..Default::default()
        };
        self.with_store(machine, |h| {
            let r = h.query(&q, now);
            let mut out: Vec<HistoryPoint> = r.points.iter().map(HistoryPoint::from_point).collect();
            if let (Some(last), Some(p)) = (out.last_mut(), r.points.last())
                && let Some(snap) = h.snapshot_near(p.time)
            {
                last.top_procs =
                    snap.processes.iter().take(5).map(|p| (p.name.clone(), p.cpu as f32, p.rss.max(0) as u64)).collect();
            }
            out
        })
        .unwrap_or_default()
    }

    /// The busiest processes recorded nearest `time_ms`, if a snapshot was taken within 30
    /// seconds of it (snapshots are taken every 10 seconds while monitoring runs).
    pub fn processes_at(&self, machine: &str, time_ms: i64) -> Option<ProcessesAt> {
        self.with_store(machine, |h| h.snapshot_near(ms_to_secs(time_ms)))
            .ok()
            .flatten()
            .map(|s| ProcessesAt { time_ms: secs_to_ms(s.time), processes: s.processes })
    }

    /// Alerts within `tolerance_ms` of a time, at most three, newest first: what the chart
    /// shows beside a hovered sample (Go: `historyEventsNear`).
    pub fn alerts_near(&self, machine: &str, time_ms: i64, tolerance_ms: i64) -> Vec<SystemEvent> {
        let q = EventQuery {
            kind: EventTypeFilter::Alerts,
            from_ms: Some(time_ms - tolerance_ms),
            to_ms: Some(time_ms + tolerance_ms),
            ..Default::default()
        };
        self.events(machine, &q, 0, 3).events
    }

    /// One page of a computer's events, newest first, that match the filters. Page 0 holds the
    /// newest `page_size` matches (200 if 0).
    pub fn events(&self, machine: &str, q: &EventQuery, page: usize, page_size: usize) -> EventPage {
        let machine = normalize_machine(machine);
        let page_size = if page_size == 0 { EVENT_PAGE } else { page_size };
        let skip = page.saturating_mul(page_size);
        let needle = q.search.trim().to_lowercase();
        let sev = q.severity.map(EventSeverity::as_str);
        let result = self.with_store(&machine, |h| {
            let all = h.all_events();
            let mut out = EventPage {
                page,
                page_size,
                total: all.len(),
                storage_warning: h.storage_warning().to_string(),
                ..Default::default()
            };
            // Events are appended in chronological order; narrow by binary search when time
            // bounds are set (with 2 ms float-rounding slack, followed by exact ms check).
            let lo = q
                .from_ms
                .map(|f| {
                    let lo_sec = ms_to_secs(f) - 0.002;
                    all.partition_point(|e| e.time < lo_sec)
                })
                .unwrap_or(0);
            let hi = q
                .to_ms
                .map(|to| {
                    let hi_sec = ms_to_secs(to) + 0.002;
                    all.partition_point(|e| e.time <= hi_sec).max(lo)
                })
                .unwrap_or(all.len());
            let mut scratch = String::with_capacity(if needle.is_empty() { 0 } else { 256 });
            for e in all.range(lo..hi).rev() {
                let t = secs_to_ms(e.time);
                if q.from_ms.is_some_and(|f| t < f) || q.to_ms.is_some_and(|to| t > to) {
                    continue;
                }
                if sev.is_some_and(|s| s != e.severity.as_str()) {
                    continue;
                }
                if !q.kind.accepts_kind(&e.kind) || !stored_matches_search(e, &needle, &mut scratch) {
                    continue;
                }
                if out.matching >= skip && out.events.len() < page_size {
                    out.events.push(SystemEvent::from_stored(&machine, e));
                }
                out.matching += 1;
            }
            out.has_more = out.matching > skip + out.events.len();
            out
        });
        result.unwrap_or_else(|e| EventPage { page, page_size, storage_warning: e, ..Default::default() })
    }

    /// The warning to show when a computer's history could not be opened, saved or compacted.
    pub fn storage_warning(&self, machine: &str) -> Option<String> {
        match self.with_store(machine, |h| h.storage_warning().to_string()) {
            Ok(w) if w.is_empty() => None,
            Ok(w) => Some(w),
            Err(e) => Some(e),
        }
    }

    /// This computer and every server with a history, newest first after this computer
    /// (Go: `Machines`). Files that are not open are dated by their last change.
    pub fn machine_list(&self) -> Vec<MachineInfo> {
        let mut found: HashMap<String, i64> = HashMap::from([(LOCAL.to_string(), 0)]);
        if let Some(dir) = &self.dir
            && let Ok(entries) = fs::read_dir(dir)
        {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.starts_with("monitor-history-rune-") || !name.ends_with(".jsonl") {
                    continue;
                }
                let path = entry.path();
                let Some(machine) = read_history_machine(&path) else { continue };
                if machine == LOCAL || history_file_name(&machine) != name {
                    continue;
                }
                let modified = entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                found.insert(machine, modified);
            }
        }
        let slots: Vec<(String, Arc<Mutex<Slot>>)> =
            lock(&self.inner).slots.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        for (key, slot) in slots {
            // A slot that is loading is skipped rather than waited for.
            let Ok(guard) = slot.try_lock() else {
                found.entry(key).or_insert(0);
                continue;
            };
            match guard.history.as_ref().map(|h| h.newest()) {
                Some(n) if n > 0.0 => {
                    found.insert(key, secs_to_ms(n));
                }
                _ => {
                    found.entry(key).or_insert(0);
                }
            }
        }
        let mut out: Vec<MachineInfo> = found
            .into_iter()
            .map(|(key, newest_ms)| MachineInfo { local: key == LOCAL, key, newest_ms })
            .collect();
        out.sort_by(|a, b| {
            b.local.cmp(&a.local).then(b.newest_ms.cmp(&a.newest_ms)).then_with(|| a.key.cmp(&b.key))
        });
        out
    }

    /// The keys of [`HistoryStore::machine_list`]: `"local"` first.
    pub fn machines(&self) -> Vec<String> {
        self.machine_list().into_iter().map(|m| m.key).collect()
    }

    /// Deletes everything recorded for a computer. Other computers keep their history.
    pub fn clear(&self, machine: &str) -> Result<(), String> {
        let machine = normalize_machine(machine);
        lock(&self.inner).pending.remove(&machine);
        self.with_store(&machine, |h| h.clear())?
    }

    /// [`HistoryStore::clear`] for callers that show the result through
    /// [`HistoryStore::storage_warning`].
    pub fn clear_machine(&self, machine: &str) {
        if let Err(e) = self.clear(machine) {
            let _ = self.with_store(machine, |h| h.storage_warning = format!("History could not be cleared: {e}"));
        }
    }

    /// Closes every file (Go: `Close`). Later use opens them again.
    pub fn close(&self) {
        let slots: Vec<_> = lock(&self.inner).slots.drain().collect();
        for (machine, slot) in slots {
            let mut g = lock(&slot);
            // Samples still waiting for their file are saved first.
            let waiting = lock(&self.inner).pending.contains_key(&machine);
            if waiting && !g.closed {
                self.load_slot(&machine, &mut g);
                let _ = self.run_loaded(&machine, &mut g, |_| ());
            }
            if let Some(h) = g.history.as_mut() {
                h.close();
            }
            g.closed = true;
        }
        lock(&self.inner).pending.clear();
    }
}

/// Starts this app's file for a computer from the Go app's, when only the Go app has one.
fn seed_from_go_file(dir: &Path, machine: &str, path: &Path) {
    if path.exists() {
        return;
    }
    let go = dir.join(go_history_file_name(machine));
    if go.is_file() {
        let tmp = path.with_extension("jsonl.seed");
        if fs::copy(&go, &tmp).is_ok() {
            if fs::rename(&tmp, path).is_err() {
                let _ = fs::remove_file(&tmp);
            }
        } else {
            let _ = fs::remove_file(&tmp);
        }
    }
}

/// The computer a history file belongs to, from its first line.
fn read_history_machine(path: &Path) -> Option<String> {
    use std::io::{BufRead, BufReader, Read};
    let f = fs::File::open(path).ok()?;
    let mut line = String::new();
    BufReader::new(f.take(64 << 10)).read_line(&mut line).ok()?;
    #[derive(Deserialize)]
    struct Meta {
        kind: String,
        #[serde(default)]
        machine: String,
    }
    let m: Meta = serde_json::from_str(line.trim_end()).ok()?;
    (m.kind == "meta" && !m.machine.is_empty()).then_some(m.machine)
}

/// Exposed for the retention check in tests and the UI's range limits.
pub const RETENTION_MS: i64 = (RETENTION_SECS * 1000.0) as i64;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::history_store::tests::TempDir;
    use crate::backend::monitor::{GpuSample, ProcessSample};

    fn monitor_sample(at_ms: i64, cpu: f32) -> MonitorSample {
        MonitorSample {
            timestamp_ms: at_ms,
            cpu_pct: cpu,
            mem_total: 1000,
            mem_used: 400,
            net_rx_bps: 10.0,
            net_tx_bps: 2.0,
            ..Default::default()
        }
    }

    fn now_ms() -> i64 {
        chrono::Utc::now().timestamp_millis()
    }

    #[test]
    fn point_from_monitor_sample() {
        let store = HistoryStore::memory();
        let mut s = monitor_sample(now_ms() - 1000, 20.0);
        s.gpus = vec![
            GpuSample::new("NVIDIA", "Adapter A", Some(40.0), None, None, None, None),
            GpuSample::new("AMD", "Adapter B", Some(60.0), None, None, None, None),
            GpuSample::new("Intel", "Adapter C", None, Some(1024.0), None, None, None),
        ];
        store.record(LOCAL, &s);
        let pts = store.points_for(LOCAL, 60);
        assert_eq!(pts.len(), 1);
        let p = &pts[0];
        assert_eq!((p.cpu_pct, p.mem_pct, p.net_rx_bps, p.net_tx_bps), (20.0, 40.0, 10.0, 2.0));
        assert_eq!(p.gpu, Some(50.0), "GPU use averages the adapters reporting utilization");
        s.timestamp_ms += 500;
        s.gpus[0].util = Some(0.0);
        s.gpus[1].util = None;
        store.record(LOCAL, &s);
        s.timestamp_ms += 500;
        s.gpus[0].util = None;
        store.record(LOCAL, &s);
        let gpu = store.points(LOCAL, Metric::Gpu, TimeRange::last(60), 0);
        assert_eq!(gpu.iter().map(|p| p.value).collect::<Vec<_>>(), [Some(50.0), Some(0.0), None]);
    }

    /// Go's TestHistoryPerMachine: each computer keeps its own history and file, a server's
    /// processes are not checked locally, and the server is listed again after reopening.
    #[test]
    fn per_machine_history() {
        let tmp = TempDir::new("permachine");
        let dir = tmp.path().join("KamkmDirStat");
        let store = HistoryStore::with_dir(&dir);
        let server = remote_key("root", "Host-01", "");
        assert_eq!(server, "root@host-01:22");
        let now = now_ms();
        store.record(LOCAL, &monitor_sample(now - 2000, 20.0));
        store.record(&server, &monitor_sample(now - 1000, 77.0));

        let local = store.query(LOCAL, &HistoryQuery { from: ms_to_secs(now - 60_000), to: ms_to_secs(now + 1000), ..Default::default() }).unwrap();
        assert_eq!((local.points.len(), local.points[0].cpu, local.machine.as_str()), (1, 20.0, LOCAL));
        let got = store.query(&server, &HistoryQuery { from: ms_to_secs(now - 60_000), to: ms_to_secs(now + 1000), ..Default::default() }).unwrap();
        assert_eq!((got.points.len(), got.points[0].cpu, got.machine.as_str()), (1, 77.0, server.as_str()));
        assert!(dir.join(history_file_name(&server)).is_file(), "server history file");
        assert!(dir.join(history_file_name(LOCAL)).is_file(), "local history file");

        store.close();
        let machines = store.machine_list();
        assert_eq!(machines.len(), 2, "{machines:?}");
        assert!(machines[0].local && machines[1].key == server && machines[1].newest_ms > 0, "{machines:?}");
        let again = HistoryStore::with_dir(&dir);
        assert_eq!(again.points_for(&server, 60)[0].cpu_pct, 77.0, "server history after reopening");
        again.clear(&server).unwrap();
        assert!(again.points_for(&server, 60).is_empty(), "server history was not cleared");
        assert_eq!(again.points_for(LOCAL, 60).len(), 1, "clearing a server cleared this computer's history");
        again.close();
        assert_eq!(again.machine_list().len(), 2, "a cleared server should stay listed");
    }

    #[test]
    fn history_survives_restart_and_fills_long_ranges() {
        let tmp = TempDir::new("restart");
        let store = HistoryStore::with_dir(tmp.path());
        let now = now_ms();
        // Samples from 50 hours ago and now, in time order as a monitor sends them.
        for i in 0..5 {
            store.record(LOCAL, &monitor_sample(now - 50 * 3600 * 1000 + i * 1000, 30.0));
        }
        for i in 0..5 {
            store.record(LOCAL, &monitor_sample(now - 5000 + i * 1000, 60.0));
        }
        store.close();
        drop(store);
        let reopened = HistoryStore::with_dir(tmp.path());
        assert_eq!(reopened.points_for(LOCAL, 3 * 3600).len(), 5);
        let all = reopened.points_for(LOCAL, 72 * 3600);
        assert!(all.len() >= 2 && all[0].cpu_pct == 30.0, "{all:?}");
        let cpu = reopened.points(LOCAL, Metric::Cpu, TimeRange::last(72 * 3600), 10);
        assert!(!cpu.is_empty() && cpu.len() <= 10);
    }

    #[test]
    fn seeds_from_the_go_file() {
        let tmp = TempDir::new("seed");
        let t = now_secs() - 30.0;
        let go_line = format!("{{\"kind\":\"meta\",\"machine\":\"local\"}}\n{{\"kind\":\"point\",\"point\":{{\"time\":{t},\"cpu\":33,\"memory\":1,\"rx\":0,\"tx\":0}}}}\n");
        fs::write(tmp.path().join("monitor-history.jsonl"), &go_line).unwrap();
        let store = HistoryStore::with_dir(tmp.path());
        assert_eq!(store.points_for(LOCAL, 60)[0].cpu_pct, 33.0);
        assert_eq!(fs::read_to_string(tmp.path().join("monitor-history.jsonl")).unwrap(), go_line, "the Go file is left alone");
    }

    fn proc_sample(pid: u32, start: u64, name: &str) -> ProcessSample {
        ProcessSample { pid, name: name.into(), start_time: start, cpu_pct: 1.0, mem_bytes: 100, ..Default::default() }
    }

    #[test]
    fn events_search_filter_and_paging() {
        let store = HistoryStore::memory();
        let now = now_ms();
        let base = now / 1000 - 100;
        let mut s = monitor_sample(base * 1000, 10.0);
        s.processes = vec![proc_sample(1, 1, "idle")];
        s.total_process_count = 1;
        store.record(LOCAL, &s);
        for i in 1..=250u64 {
            let mut s = monitor_sample(base * 1000 + i as i64 * 100, 10.0);
            s.processes = vec![proc_sample(1, 1, "idle"), proc_sample(1000 + i as u32, base as u64, &format!("tool{i}.exe"))];
            s.total_process_count = 2;
            store.record(LOCAL, &s);
        }
        // 250 starts, 250 first runs, 249 exits.
        let all = store.events(LOCAL, &EventQuery::default(), 0, 0);
        assert_eq!(all.total, 749);
        assert_eq!(all.matching, 749);
        assert_eq!(all.events.len(), EVENT_PAGE);
        assert!(all.has_more);
        assert!(all.events[0].timestamp_ms >= all.events[199].timestamp_ms, "newest first");
        let last = store.events(LOCAL, &EventQuery::default(), 3, 0);
        assert_eq!(last.events.len(), 149);
        assert!(!last.has_more);
        let alerts = store.events(LOCAL, &EventQuery { kind: EventTypeFilter::Alerts, ..Default::default() }, 0, 1000);
        assert_eq!(alerts.matching, 250);
        assert!(alerts.events.iter().all(|e| e.kind == EventKind::ProcessNew && e.severity == EventSeverity::Notice));
        let found = store.events(LOCAL, &EventQuery { search: "TOOL17.exe".into(), ..Default::default() }, 0, 0);
        assert_eq!(found.matching, 3, "{:?}", found.events.iter().map(|e| &e.title).collect::<Vec<_>>());
        let by_pid = store.events(LOCAL, &EventQuery { search: "1017".into(), kind: EventTypeFilter::Kind(EventKind::ProcessStart), ..Default::default() }, 0, 0);
        assert_eq!(by_pid.matching, 1);
        assert_eq!(by_pid.events[0].title, "tool17.exe started");
        assert_eq!(by_pid.events[0].details(), "PID 1017");
        assert!(!by_pid.events[0].shows_message());
        let warn = store.events(LOCAL, &EventQuery { severity: Some(EventSeverity::Warning), ..Default::default() }, 0, 0);
        assert_eq!(warn.matching, 0);
        assert_eq!(warn.count_label(), "0 of 749 events");
    }

    #[test]
    fn processes_at_and_top_procs() {
        let store = HistoryStore::memory();
        let now = now_ms();
        let mut s = monitor_sample(now - 5000, 10.0);
        s.processes = (0..40).map(|i| ProcessSample { pid: i, name: format!("p{i}"), cpu_pct: i as f32, mem_bytes: 1, start_time: 1, ..Default::default() }).collect();
        store.record(LOCAL, &s);
        let at = store.processes_at(LOCAL, now).unwrap();
        assert_eq!(at.time_ms, now - 5000);
        assert_eq!(at.processes.len(), 30);
        assert_eq!(at.processes[0].name, "p39");
        assert!(store.processes_at(LOCAL, now + 40_000).is_none());
        let pts = store.points_for(LOCAL, 60);
        assert_eq!(pts.last().unwrap().top_procs.len(), 5);
        assert_eq!(pts.last().unwrap().top_procs[0].0, "p39");
    }

    #[test]
    fn resource_alert_pops_up_once_per_incident() {
        let store = HistoryStore::memory();
        let mut watcher = EventWatcher::new(LOCAL);
        let prefs = PopupPrefs::default();
        let base = now_ms() - 120_000;
        store.record(LOCAL, &monitor_sample(base, 10.0));
        assert_eq!(watcher.poll(&store, &prefs), (Vec::new(), None), "the first poll only sets the baseline");
        for i in 1..=31 {
            store.record(LOCAL, &monitor_sample(base + i * 1000, 97.0));
        }
        let (fresh, popup) = watcher.poll(&store, &prefs);
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].kind, EventKind::ResourceCpu);
        assert_eq!(fresh[0].details(), "cpu 97% (threshold 90%)");
        let popup = popup.unwrap();
        assert_eq!(popup.title, "CPU use is high");
        assert_eq!(popup.sub, "CPU use stayed at or above 90% for 30 seconds (now 97%).");
        assert_eq!(watcher.poll(&store, &prefs).0.len(), 0);
        let off = PopupPrefs { resource: false, ..Default::default() };
        assert!(popup_for(&fresh, &off).is_none(), "pop-ups can be turned off; events are kept");
        let two = vec![fresh[0].clone(), fresh[0].clone()];
        assert!(popup_for(&two, &prefs).unwrap().sub.ends_with(" · 2 new alerts are in the Events tab."));
        let near = store.alerts_near(LOCAL, base + 31_000, 1000);
        assert_eq!(near.len(), 1);
    }

    #[test]
    fn samples_wait_while_a_file_loads() {
        let store = HistoryStore::memory();
        let slot = store.slot(LOCAL);
        let guard = slot.lock().unwrap();
        store.record(LOCAL, &monitor_sample(now_ms(), 12.0));
        drop(guard);
        assert_eq!(store.points_for(LOCAL, 60).len(), 1, "the waiting sample was recorded");
    }

    #[test]
    fn machine_keys() {
        assert_eq!(normalize_machine(" LOCAL "), LOCAL);
        assert_eq!(normalize_machine(""), LOCAL);
        assert_eq!(normalize_machine(" root@h:22 "), "root@h:22");
        assert_eq!(history_file_name(LOCAL), "monitor-history-rune.jsonl");
        assert_eq!(go_history_file_name(LOCAL), "monitor-history.jsonl");
        let name = go_history_file_name("root@host-01:22");
        assert!(name.starts_with("monitor-history-") && name.len() == "monitor-history-".len() + 16 + 6, "{name}");
    }
}
