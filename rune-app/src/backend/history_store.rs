//! One computer's monitoring history: a port of the Go app's `internal/history` store.
//!
//! Samples, process snapshots and events are appended to a JSON-lines file (one record per
//! line, in exactly the Go app's format) and kept for 72 hours. The last six hours keep every
//! sample; older samples are averaged into ten-second buckets. The file is rewritten from
//! memory when it is opened and about once an hour, which drops expired and coarsened records.
//! Lines that cannot be read are skipped, so a damaged or truncated file loses only those lines.
//!
//! [`MachineHistory`] is single-threaded; [`crate::backend::history::HistoryStore`] owns one per
//! computer behind a lock and is what the app uses.

// Parts of this API are wired into the UI in a later round.
#![allow(dead_code)]

use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(not(windows))]
use super::identity_other as identity;
#[cfg(windows)]
use super::identity_windows as identity;

/// How long history is kept (Go: `monitorHistoryRetention`).
pub const RETENTION_SECS: f64 = 72.0 * 3600.0;
/// Process snapshots are taken at most this often (Go: `historySnapshotInterval`).
pub const SNAPSHOT_INTERVAL_SECS: f64 = 10.0;
/// The newest events kept per computer (Go: `maxHistoryEvents`).
pub const MAX_EVENTS: usize = 5000;
/// The event list may grow this far past [`MAX_EVENTS`] before the oldest are dropped, so a
/// busy computer does not move the whole list on every new event.
pub const EVENT_SLACK: usize = 500;
/// Samples newer than this keep full detail.
pub const DETAIL_WINDOW_SECS: f64 = 6.0 * 3600.0;
/// Older samples are averaged into buckets of this many seconds.
pub const COARSE_STEP_SECS: f64 = 10.0;
/// The file is rewritten (compacted) this often while recording.
pub const COMPACT_INTERVAL_SECS: f64 = 3600.0;
/// A snapshot is shown for a time only if it was taken this close to it.
pub const SNAPSHOT_TOLERANCE_SECS: f64 = 30.0;
/// Processes kept in each snapshot, the busiest first.
pub const SNAPSHOT_PROCESSES: usize = 30;

fn is_zero_f64(v: &f64) -> bool {
    *v == 0.0
}
fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

/// One resource sample, as stored on disk (Go: `Point`). Times are Unix seconds.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Point {
    pub time: f64,
    /// Total CPU use, percent.
    pub cpu: f64,
    /// Memory in use, percent of the total.
    pub memory: f64,
    /// Average use of the GPUs that report it, percent; absent without GPU data.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu: Option<f64>,
    /// Network bytes received per second, all interfaces.
    pub rx: f64,
    /// Network bytes sent per second, all interfaces.
    pub tx: f64,
    #[serde(rename = "diskRead", skip_serializing_if = "is_zero_f64")]
    pub disk_read: f64,
    #[serde(rename = "diskWrite", skip_serializing_if = "is_zero_f64")]
    pub disk_write: f64,
    #[serde(rename = "diskActive", skip_serializing_if = "Option::is_none")]
    pub disk_active: Option<f64>,
    #[serde(rename = "cpuTemp", skip_serializing_if = "Option::is_none")]
    pub cpu_temp: Option<f64>,
}

/// A process as recorded in snapshots and events (Go: `Process`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HistProcess {
    pub pid: i64,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub ppid: i64,
    /// When the process started. Together with the PID it tells a process from a later one
    /// that reuses its PID. For processes from this app's samples it is Unix seconds.
    pub start: i64,
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub user: String,
    /// The executable's path (or command line), when known.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub cmd: String,
    /// CPU use, percent of the whole computer.
    pub cpu: f64,
    /// Memory in use, bytes.
    pub rss: i64,
    /// Memory in use, percent of the total.
    #[serde(rename = "mem")]
    pub memory: f64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub publisher: String,
    /// Some(false) means the executable was examined and its signature could not be verified;
    /// None means it was not or could not be examined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elevated: Option<bool>,
}

impl HistProcess {
    /// The PID and start time, which identify one run of a program.
    pub fn identity(&self) -> String {
        format!("{}:{}", self.pid, self.start)
    }
    /// What "the same program" means for first-run alerts: the path, or the name without one.
    pub fn executable(&self) -> String {
        executable_key(&self.name, &self.cmd)
    }
}

/// Go's `executableKey`: the cleaned, lower-cased path, or the lower-cased name.
pub fn executable_key(name: &str, cmd: &str) -> String {
    let mut out = String::new();
    executable_key_into(name, cmd, &mut out);
    out
}

/// Writes [`executable_key`] into a reused `scratch` buffer without intermediate allocations.
pub(crate) fn executable_key_into(name: &str, cmd: &str, scratch: &mut String) {
    if !cmd.is_empty() {
        clean_path_into(cmd, scratch);
    } else {
        scratch.clear();
        scratch.push_str(name);
    }
    if scratch.is_ascii() {
        scratch.make_ascii_lowercase();
    } else {
        *scratch = scratch.to_lowercase();
    }
}

/// A lexical clean like Go's `filepath.Clean`: separators are made uniform, repeated
/// separators and `.` parts are dropped and `..` parts go back a level.
fn clean_path_into(p: &str, out: &mut String) {
    out.clear();
    let sep = if cfg!(windows) { '\\' } else { '/' };
    // Keep a Windows drive or UNC prefix as it is.
    let rest = if cfg!(windows) {
        let bytes = p.as_bytes();
        if bytes.len() >= 2 && (bytes[0] == b'\\' || bytes[0] == b'/') && (bytes[1] == b'\\' || bytes[1] == b'/') {
            out.push_str("\\\\");
            &p[2..]
        } else if bytes.len() >= 2 && bytes[1] == b':' {
            out.push_str(&p[..2]);
            &p[2..]
        } else {
            p
        }
    } else {
        p
    };
    let rooted = if cfg!(windows) {
        rest.starts_with('\\') || rest.starts_with('/')
    } else {
        rest.starts_with('/')
    };
    let mut parts: Vec<&str> = Vec::new();
    let is_sep = |c: char| c == '/' || (cfg!(windows) && c == '\\');
    for part in rest.split(is_sep) {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|l| *l != "..") {
                    parts.pop();
                } else if !rooted {
                    parts.push("..");
                }
            }
            _ => parts.push(part),
        }
    }
    if rooted {
        out.push(sep);
    }
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            out.push(sep);
        }
        out.push_str(part);
    }
    if out.is_empty() {
        out.push('.');
    }
}

#[cfg(test)]
fn clean_path(p: &str) -> String {
    let mut out = String::new();
    clean_path_into(p, &mut out);
    out
}

/// The busiest processes at one moment (Go: `Snapshot`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Snapshot {
    pub time: f64,
    pub processes: Vec<HistProcess>,
}

/// An event as stored on disk (Go: `Event`). `kind` is Go's `type`: `process_start`,
/// `process_exit`, `process_new`, `process_unsigned`, `resource_cpu`, `resource_memory`,
/// `resource_gpu`. `severity` is `info`, `notice` or `warning`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Event {
    pub id: String,
    pub time: f64,
    #[serde(rename = "type")]
    pub kind: String,
    pub severity: String,
    pub title: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process: Option<HistProcess>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub metric: String,
    #[serde(skip_serializing_if = "is_zero_f64")]
    pub value: f64,
    #[serde(skip_serializing_if = "is_zero_f64")]
    pub threshold: f64,
}

/// One line of the history file (Go: `historyRecord`).
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Record<'a> {
    kind: Cow<'a, str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    machine: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    point: Option<Point>,
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshot: Option<Snapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    event: Option<Event>,
}

/// Borrowing view of one history line for zero-clone serialization.
#[derive(Serialize)]
struct RecordRef<'a> {
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    machine: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    point: Option<&'a Point>,
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshot: Option<SnapshotRefSer<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    event: Option<&'a Event>,
}

#[derive(Serialize)]
struct SnapshotRefSer<'a> {
    time: f64,
    processes: &'a [HistProcess],
}

/// A history line read while loading. A snapshot's processes only need their executables.
#[derive(Deserialize, Default)]
#[serde(default)]
struct LoadRecord<'a> {
    #[serde(borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    machine: Option<Cow<'a, str>>,
    point: Option<Point>,
    #[serde(borrow)]
    snapshot: Option<LoadSnapshot<'a>>,
    event: Option<Event>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct LoadSnapshot<'a> {
    time: f64,
    #[serde(borrow)]
    processes: Vec<LoadProcess<'a>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct LoadProcess<'a> {
    #[serde(borrow)]
    name: Cow<'a, str>,
    #[serde(borrow)]
    cmd: Cow<'a, str>,
}

/// A [`Point`] as kept in memory: f32 values and NaN for a missing optional value, so three
/// days of samples fit in one compact vector.
#[derive(Debug, Clone, Copy)]
struct StoredPoint {
    time: f64,
    cpu: f32,
    memory: f32,
    gpu: f32,
    rx: f32,
    tx: f32,
    disk_read: f32,
    disk_write: f32,
    disk_active: f32,
    cpu_temp: f32,
}

fn opt32(v: Option<f64>) -> f32 {
    v.map(|v| v as f32).unwrap_or(f32::NAN)
}
fn opt64(v: f32) -> Option<f64> {
    if v.is_nan() { None } else { Some(v as f64) }
}

impl StoredPoint {
    fn from_point(p: &Point) -> Self {
        Self {
            time: p.time,
            cpu: p.cpu as f32,
            memory: p.memory as f32,
            gpu: opt32(p.gpu),
            rx: p.rx as f32,
            tx: p.tx as f32,
            disk_read: p.disk_read as f32,
            disk_write: p.disk_write as f32,
            disk_active: opt32(p.disk_active),
            cpu_temp: opt32(p.cpu_temp),
        }
    }
    fn point(&self) -> Point {
        Point {
            time: self.time,
            cpu: self.cpu as f64,
            memory: self.memory as f64,
            gpu: opt64(self.gpu),
            rx: self.rx as f64,
            tx: self.tx as f64,
            disk_read: self.disk_read as f64,
            disk_write: self.disk_write as f64,
            disk_active: opt64(self.disk_active),
            cpu_temp: opt64(self.cpu_temp),
        }
    }
}

/// Averages points; optional values are averaged over the points that report them.
#[derive(Default)]
struct PointSum {
    n: usize,
    time: f64,
    cpu: f64,
    memory: f64,
    rx: f64,
    tx: f64,
    read: f64,
    write: f64,
    gpu: f64,
    active: f64,
    temp: f64,
    gpu_n: usize,
    active_n: usize,
    temp_n: usize,
}

impl PointSum {
    fn add(&mut self, p: &StoredPoint) {
        self.n += 1;
        self.time += p.time;
        self.cpu += p.cpu as f64;
        self.memory += p.memory as f64;
        self.rx += p.rx as f64;
        self.tx += p.tx as f64;
        self.read += p.disk_read as f64;
        self.write += p.disk_write as f64;
        if !p.gpu.is_nan() {
            self.gpu += p.gpu as f64;
            self.gpu_n += 1;
        }
        if !p.disk_active.is_nan() {
            self.active += p.disk_active as f64;
            self.active_n += 1;
        }
        if !p.cpu_temp.is_nan() {
            self.temp += p.cpu_temp as f64;
            self.temp_n += 1;
        }
    }
    fn mean(&self) -> StoredPoint {
        let n = self.n as f64;
        let avg = |sum: f64, count: usize| if count == 0 { f32::NAN } else { (sum / count as f64) as f32 };
        StoredPoint {
            time: self.time / n,
            cpu: (self.cpu / n) as f32,
            memory: (self.memory / n) as f32,
            gpu: avg(self.gpu, self.gpu_n),
            rx: (self.rx / n) as f32,
            tx: (self.tx / n) as f32,
            disk_read: (self.read / n) as f32,
            disk_write: (self.write / n) as f32,
            disk_active: avg(self.active, self.active_n),
            cpu_temp: avg(self.temp, self.temp_n),
        }
    }
}

/// Where a snapshot is. Snapshots make up most of a history file, so a stored history keeps
/// only their place in the file and reads one back when it is shown. A history without a
/// file keeps them in memory.
#[derive(Debug, Clone)]
enum SnapLoc {
    File { off: u64, size: u32 },
    Memory(Box<Vec<HistProcess>>),
}

#[derive(Debug, Clone)]
struct SnapshotRef {
    time: f64,
    loc: SnapLoc,
}

#[derive(Debug, Default, Clone, Copy)]
struct ResourceState {
    since: f64,
    active: bool,
}

/// What one sample brings to the history (Go: `sampleData`, already reduced to a point).
#[derive(Debug, Clone, Default)]
pub struct HistorySample {
    /// The resource values; `point.time` is the sample's time in Unix seconds.
    pub point: Point,
    /// The processes to choose a snapshot from (the busiest 30 are kept).
    pub processes: Vec<HistProcess>,
    /// The processes running, for start and exit events. Empty means no process data.
    pub activity: Vec<HistProcess>,
    /// Whether `activity` lists every process. When it holds only some (such as the busiest
    /// hundred), a process that is new to the list counts as started only if its start time
    /// (Unix seconds) is after the previous sample, and one that leaves the list counts as
    /// exited only if [`HistorySample::alive`] says it is gone.
    pub activity_complete: bool,
}

/// Checks whether a process that left an incomplete list still runs: Some(true) if it does,
/// Some(false) if it has exited, None if that cannot be told.
pub type AliveCheck = fn(&HistProcess) -> Option<bool>;
/// Adds the publisher and signature to a newly started process.
pub type IdentifyFn = fn(HistProcess) -> HistProcess;

fn keep_identity(p: HistProcess) -> HistProcess {
    p
}
fn unknown_alive(_: &HistProcess) -> Option<bool> {
    None
}

/// Query for [`MachineHistory::query`] (Go: `Query`). Times are Unix seconds; zero means
/// unset.
#[derive(Debug, Clone, Default)]
pub struct Query {
    pub from: f64,
    pub to: f64,
    /// The most points to return; the range is averaged into this many slices. Default 600,
    /// at most 2000.
    pub points: usize,
    /// When set, the snapshot nearest this time (within 30 seconds) is returned too.
    pub process_time: f64,
    /// An event type (`process_start`, ...) or group (`alerts`, `processes`); empty for all.
    pub event_type: String,
    /// The most events to return, newest first. Default 1000, at most 5000.
    pub event_limit: usize,
}

/// What [`MachineHistory::query`] returns (Go: `History`).
#[derive(Debug, Clone, Default)]
pub struct QueryResult {
    pub from: f64,
    pub to: f64,
    pub machine: String,
    /// The oldest and newest sample kept, 0 when there are none.
    pub oldest: f64,
    pub newest: f64,
    pub points: Vec<Point>,
    /// Newest first.
    pub events: Vec<Event>,
    pub processes: Vec<HistProcess>,
    pub process_time: f64,
    /// Set when the history could not be saved or compacted.
    pub storage_warning: String,
}

/// One computer's history. See the module documentation.
pub struct MachineHistory {
    path: Option<PathBuf>,
    pub(crate) machine: String,
    file: Option<File>,
    size: u64,
    points: VecDeque<StoredPoint>,
    snapshots: VecDeque<SnapshotRef>,
    pub(crate) events: VecDeque<Event>,
    known: Option<HashMap<(i64, i64), (u64, HistProcess)>>,
    activity_gen: u64,
    executables: HashSet<String>,
    last_activity: f64,
    last_snapshot: f64,
    pub(crate) limits: [u8; 3],
    resources: HashMap<&'static str, ResourceState>,
    next_event_id: u64,
    events_gen: u64,
    clear_gen: u64,
    pub(crate) storage_warning: String,
    identify: IdentifyFn,
    alive: AliveCheck,
    last_compact: f64,
}

impl std::fmt::Debug for MachineHistory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MachineHistory")
            .field("path", &self.path)
            .field("machine", &self.machine)
            .field("points", &self.points.len())
            .field("snapshots", &self.snapshots.len())
            .field("events", &self.events.len())
            .finish()
    }
}

impl Default for MachineHistory {
    /// A history kept in memory only.
    fn default() -> Self {
        Self::memory("")
    }
}

pub fn now_secs() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn io_text(e: &std::io::Error) -> String {
    e.to_string()
}

impl MachineHistory {
    /// A history that is kept in memory and never saved. Process identity is not checked.
    pub fn memory(machine: &str) -> Self {
        Self {
            path: None,
            machine: machine.to_string(),
            file: None,
            size: 0,
            points: VecDeque::new(),
            snapshots: VecDeque::new(),
            events: VecDeque::new(),
            known: None,
            activity_gen: 0,
            executables: HashSet::new(),
            last_activity: 0.0,
            last_snapshot: 0.0,
            limits: [90, 90, 95],
            resources: HashMap::new(),
            next_event_id: (now_secs() * 1e9) as u64,
            events_gen: 0,
            clear_gen: 0,
            storage_warning: String::new(),
            identify: keep_identity,
            alive: unknown_alive,
            last_compact: 0.0,
        }
    }

    fn open_with_machine(path: &Path, expected_machine: Option<&str>, now: f64) -> Result<Self, String> {
        let mut h = Self::memory("");
        h.path = Some(path.to_path_buf());
        h.next_event_id = (now * 1e9) as u64;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| io_text(&e))?;
        }
        h.load(now)?;
        if let Some(m) = expected_machine
            && h.machine != m
        {
            h.machine = m.to_string();
        }
        h.rewrite()?;
        h.open_append()?;
        Ok(h)
    }

    /// Opens (or creates) the history file at `path`, loads what is younger than 72 hours
    /// and rewrites the file without the rest (Go: `openHistoryStore`).
    pub fn open(path: &Path, now: f64) -> Result<Self, String> {
        Self::open_with_machine(path, None, now)
    }

    /// Opens a computer's history (Go: `openMachineHistory`). `local` histories check the
    /// signatures of new programs against the files on this computer.
    pub fn open_machine(path: &Path, machine: &str, local: bool, now: f64) -> Result<Self, String> {
        let mut h = Self::open_with_machine(path, Some(machine), now)?;
        if local {
            h.identify = identity::identify_process;
            h.alive = identity::process_alive;
        }
        Ok(h)
    }

    /// Replaces the identity check (tests use this).
    pub fn set_identify(&mut self, f: IdentifyFn) {
        self.identify = f;
    }

    pub(crate) fn identify_fn(&self) -> IdentifyFn {
        self.identify
    }

    /// Replaces the check for whether a process that left an incomplete list still runs.
    pub fn set_alive_check(&mut self, f: AliveCheck) {
        self.alive = f;
    }

    pub fn machine(&self) -> &str {
        &self.machine
    }

    /// The newest sample's time, 0 without samples.
    pub fn newest(&self) -> f64 {
        self.points.back().map(|p| p.time).unwrap_or(0.0)
    }

    pub fn storage_warning(&self) -> &str {
        &self.storage_warning
    }

    /// All events kept, oldest first.
    pub fn all_events(&self) -> &VecDeque<Event> {
        &self.events
    }

    /// Monotonic counter incremented whenever events are appended, loaded, or cleared.
    pub fn events_gen(&self) -> u64 {
        self.events_gen
    }

    /// Monotonic counter incremented whenever the history is cleared.
    pub fn clear_gen(&self) -> u64 {
        self.clear_gen
    }

    fn open_append(&mut self) -> Result<(), String> {
        let Some(path) = &self.path else { return Ok(()) };
        let f = OpenOptions::new().create(true).append(true).open(path).map_err(|e| io_text(&e))?;
        self.size = f.metadata().map_err(|e| io_text(&e))?.len();
        self.file = Some(f);
        Ok(())
    }

    fn load(&mut self, now: f64) -> Result<(), String> {
        let Some(path) = self.path.clone() else { return Ok(()) };
        let f = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io_text(&e)),
        };
        let cutoff = now - RETENTION_SECS;
        let latest = now + 60.0;
        let mut input = BufReader::with_capacity(256 << 10, f);
        let mut raw = Vec::with_capacity(4096);
        let mut exe_scratch = String::with_capacity(256);
        let mut off: u64 = 0;
        loop {
            raw.clear();
            let n = input.read_until(b'\n', &mut raw).map_err(|e| io_text(&e))?;
            if n == 0 {
                break;
            }
            let start = off;
            off += n as u64;
            let mut line = &raw[..];
            while let [rest @ .., b'\r' | b'\n'] = line {
                line = rest;
            }
            if line.is_empty() {
                continue;
            }
            let Ok(r) = serde_json::from_slice::<LoadRecord<'_>>(line) else { continue };
            match r.kind.as_ref() {
                "meta" => {
                    if let Some(m) = r.machine.filter(|m| !m.is_empty()) {
                        self.machine = m.into_owned();
                    }
                }
                "point" => {
                    if let Some(p) = r.point
                        && p.time >= cutoff
                        && p.time <= latest
                    {
                        self.points.push_back(StoredPoint::from_point(&p));
                        if self.points.len() % (1 << 15) == 0 {
                            // Keeps a long file's points from piling up while it loads.
                            self.coarsen(latest - 60.0);
                        }
                    }
                }
                "snapshot" => {
                    if let Some(s) = r.snapshot
                        && s.time >= cutoff
                        && line.len() <= i32::MAX as usize
                    {
                        self.snapshots.push_back(SnapshotRef {
                            time: s.time,
                            loc: SnapLoc::File { off: start, size: line.len() as u32 },
                        });
                        for p in &s.processes {
                            executable_key_into(&p.name, &p.cmd, &mut exe_scratch);
                            if !self.executables.contains(exe_scratch.as_str()) {
                                self.executables.insert(exe_scratch.clone());
                            }
                        }
                    }
                }
                "event" => {
                    if let Some(e) = r.event
                        && e.time >= cutoff
                    {
                        if let Some(p) = &e.process {
                            executable_key_into(&p.name, &p.cmd, &mut exe_scratch);
                            if !self.executables.contains(exe_scratch.as_str()) {
                                self.executables.insert(exe_scratch.clone());
                            }
                        }
                        self.events.push_back(e);
                    }
                }
                _ => {}
            }
        }
        self.prune(now);
        self.trim_events(0);
        self.coarsen(now);
        if !self.events.is_empty() {
            self.events_gen = self.events_gen.wrapping_add(1);
        }
        Ok(())
    }

    fn prune(&mut self, now: f64) {
        let cutoff = now - RETENTION_SECS;
        let i = self.points.partition_point(|p| p.time < cutoff);
        self.points.drain(..i);
        let i = self.snapshots.partition_point(|s| s.time < cutoff);
        self.snapshots.drain(..i);
        let i = self.events.partition_point(|e| e.time < cutoff);
        self.events.drain(..i);
        self.trim_events(EVENT_SLACK);
    }

    /// Keeps the newest [`MAX_EVENTS`] once the list is more than `slack` over that.
    fn trim_events(&mut self, slack: usize) {
        if self.events.len() <= MAX_EVENTS + slack {
            return;
        }
        let excess = self.events.len() - MAX_EVENTS;
        self.events.drain(..excess);
    }

    /// Averages samples older than the detail window into ten-second buckets. Only buckets
    /// that end before the cutoff are merged, so no bucket is averaged twice.
    fn coarsen(&mut self, now: f64) {
        let before = ((now - DETAIL_WINDOW_SECS) / COARSE_STEP_SECS).floor() * COARSE_STEP_SECS;
        let points = &mut self.points;
        let slice = points.make_contiguous();
        let end = slice.partition_point(|p| p.time < before);
        let mut out = 0;
        let mut i = 0;
        while i < end {
            let bucket = (slice[i].time / COARSE_STEP_SECS).floor();
            let mut sum = PointSum::default();
            while i < end && (slice[i].time / COARSE_STEP_SECS).floor() == bucket {
                sum.add(&slice[i]);
                i += 1;
            }
            slice[out] = sum.mean();
            out += 1;
        }
        if out == end {
            return;
        }
        points.drain(out..end);
        if points.capacity() > 2 * points.len() + 1024 {
            points.shrink_to(points.len() + points.len() / 4);
        }
    }

    /// Replaces the file with what is kept in memory. Snapshots are copied from the current
    /// file, since only their places are in memory. The file must not be open for appending.
    fn rewrite(&mut self) -> Result<(), String> {
        let Some(path) = self.path.clone() else { return Ok(()) };
        let tmp = tmp_path(&path);
        let has_file_snapshots = self.snapshots.iter().any(|s| matches!(s.loc, SnapLoc::File { .. }));
        let src = if has_file_snapshots {
            match File::open(&path) {
                Ok(f) => Some(f),
                Err(e) => return Err(io_text(&e)),
            }
        } else {
            None
        };
        let written = self.write_temp(&tmp, src);
        // `src` was moved into `write_temp` and dropped before the rename, which Windows may
        // refuse over an open file.
        let result = written.and_then(|(snapshots, size)| {
            fs::rename(&tmp, &path).map_err(|e| io_text(&e))?;
            Ok((snapshots, size))
        });
        match result {
            Ok((snapshots, size)) => {
                self.snapshots = snapshots;
                self.size = size;
                Ok(())
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                Err(e)
            }
        }
    }

    fn write_temp(&self, tmp: &Path, src: Option<File>) -> Result<(VecDeque<SnapshotRef>, u64), String> {
        let f = OpenOptions::new().create(true).write(true).truncate(true).open(tmp).map_err(|e| io_text(&e))?;
        let mut w = BufWriter::with_capacity(256 << 10, f);
        let mut off: u64 = 0;
        let mut line_buf = Vec::with_capacity(4096);
        fn put_bytes(w: &mut BufWriter<File>, off: &mut u64, b: &[u8]) -> Result<(), String> {
            w.write_all(b).map_err(|e| io_text(&e))?;
            w.write_all(b"\n").map_err(|e| io_text(&e))?;
            *off += b.len() as u64 + 1;
            Ok(())
        }
        fn put_record(
            w: &mut BufWriter<File>,
            off: &mut u64,
            line_buf: &mut Vec<u8>,
            r: &RecordRef<'_>,
        ) -> Result<usize, String> {
            line_buf.clear();
            serde_json::to_writer(&mut *line_buf, r).map_err(|e| e.to_string())?;
            let len = line_buf.len();
            line_buf.push(b'\n');
            w.write_all(line_buf).map_err(|e| io_text(&e))?;
            *off += len as u64 + 1;
            Ok(len)
        }
        if !self.machine.is_empty() {
            let r = RecordRef {
                kind: "meta",
                machine: Some(self.machine.as_str()),
                point: None,
                snapshot: None,
                event: None,
            };
            put_record(&mut w, &mut off, &mut line_buf, &r)?;
        }
        for p in &self.points {
            let pt = p.point();
            let r = RecordRef {
                kind: "point",
                machine: None,
                point: Some(&pt),
                snapshot: None,
                event: None,
            };
            put_record(&mut w, &mut off, &mut line_buf, &r)?;
        }
        let mut src_reader = src.map(|f| (BufReader::with_capacity(256 << 10, f), 0u64));
        let mut snapshots = VecDeque::with_capacity(self.snapshots.len());
        let mut buf = Vec::new();
        for s in &self.snapshots {
            match &s.loc {
                SnapLoc::File { off: at, size } => {
                    let Some((reader, cur_pos)) = src_reader.as_mut() else { continue };
                    let seek_ok = if *cur_pos == *at {
                        true
                    } else if *cur_pos != u64::MAX && *at > *cur_pos && (*at - *cur_pos) <= i64::MAX as u64 {
                        reader.seek_relative((*at - *cur_pos) as i64).is_ok()
                    } else {
                        reader.seek(SeekFrom::Start(*at)).is_ok()
                    };
                    if !seek_ok {
                        *cur_pos = u64::MAX;
                        continue;
                    }
                    *cur_pos = *at;
                    buf.resize(*size as usize, 0);
                    if reader.read_exact(&mut buf).is_err() {
                        *cur_pos = u64::MAX;
                        continue;
                    }
                    *cur_pos += *size as u64;
                    if buf.first() != Some(&b'{') {
                        continue; // the line is gone or was changed outside the app
                    }
                    snapshots.push_back(SnapshotRef {
                        time: s.time,
                        loc: SnapLoc::File { off, size: buf.len() as u32 },
                    });
                    put_bytes(&mut w, &mut off, &buf)?;
                }
                SnapLoc::Memory(procs) => {
                    let snap_off = off;
                    let r = RecordRef {
                        kind: "snapshot",
                        machine: None,
                        point: None,
                        snapshot: Some(SnapshotRefSer { time: s.time, processes: procs.as_slice() }),
                        event: None,
                    };
                    let len = put_record(&mut w, &mut off, &mut line_buf, &r)?;
                    snapshots.push_back(SnapshotRef {
                        time: s.time,
                        loc: SnapLoc::File { off: snap_off, size: len as u32 },
                    });
                }
            }
        }
        for e in &self.events {
            let r = RecordRef {
                kind: "event",
                machine: None,
                point: None,
                snapshot: None,
                event: Some(e),
            };
            put_record(&mut w, &mut off, &mut line_buf, &r)?;
        }
        let f = w.into_inner().map_err(|e| io_text(e.error()))?;
        f.sync_all().map_err(|e| io_text(&e))?;
        Ok((snapshots, off))
    }

    fn read_snapshot(&self, s: &SnapshotRef) -> Result<Snapshot, String> {
        match &s.loc {
            SnapLoc::Memory(procs) => Ok(Snapshot { time: s.time, processes: (**procs).clone() }),
            SnapLoc::File { off, size } => {
                let path = self.path.as_ref().ok_or("history snapshot not found")?;
                let mut f = File::open(path).map_err(|e| io_text(&e))?;
                let mut buf = vec![0u8; *size as usize];
                f.seek(SeekFrom::Start(*off)).map_err(|e| io_text(&e))?;
                f.read_exact(&mut buf).map_err(|e| io_text(&e))?;
                let r: Record = serde_json::from_slice(&buf).map_err(|e| e.to_string())?;
                match r.snapshot {
                    Some(snap) if r.kind == "snapshot" => Ok(snap),
                    _ => Err("history snapshot not found".into()),
                }
            }
        }
    }

    /// Writes a record at the end of the file and returns where it starts and its length
    /// without the line break, or None when it was not written.
    fn append_ref(&mut self, r: &RecordRef<'_>) -> Option<(u64, u32)> {
        let file = self.file.as_mut()?;
        let result = serde_json::to_vec(r).map_err(|e| e.to_string()).and_then(|mut b| {
            let n = b.len();
            b.push(b'\n');
            file.write_all(&b).map_err(|e| io_text(&e))?;
            Ok(n)
        });
        match result {
            Ok(n) => {
                let off = self.size;
                self.size += n as u64 + 1;
                Some((off, n.min(u32::MAX as usize) as u32))
            }
            Err(e) => {
                self.storage_warning = format!("History could not be saved: {e}");
                if let Ok(meta) = file.metadata() {
                    self.size = meta.len();
                }
                None
            }
        }
    }

    /// Closes the file. The history stays readable from memory but is no longer saved.
    pub fn close(&mut self) {
        if let Some(f) = self.file.take() {
            let _ = f.sync_all();
        }
    }

    fn compact(&mut self, now: f64) -> Result<(), String> {
        self.file = None;
        self.coarsen(now);
        self.rewrite()?;
        self.open_append()?;
        self.last_compact = now;
        Ok(())
    }

    /// Returns any newly started processes in `current` that will require running `self.identify`
    /// so callers holding a lock (e.g. `HistoryStore`) can run signature checks outside the lock.
    pub(crate) fn unseen_activity(&self, now: f64, current: &[HistProcess], complete: bool) -> Vec<HistProcess> {
        if current.is_empty() || self.identify as *const () as usize == keep_identity as *const () as usize {
            return Vec::new();
        }
        let Some(known) = &self.known else {
            return Vec::new();
        };
        if self.last_activity == 0.0 || now - self.last_activity > 15.0 {
            return Vec::new();
        }
        let last = self.last_activity;
        let mut unseen = Vec::new();
        let mut seen = HashSet::new();
        for p in current {
            let key = (p.pid, p.start);
            if known.contains_key(&key) {
                continue;
            }
            if !complete && !(p.start > 0 && p.start as f64 >= last - 2.0) {
                continue;
            }
            if seen.insert(key) {
                unseen.push(p.clone());
            }
        }
        unseen
    }

    /// Records one sample: its point, a process snapshot at most every ten seconds, process
    /// start/exit/first-run/unsigned events, and high-use alerts (Go: `record`).
    pub fn record(&mut self, s: &HistorySample) {
        self.record_parts(&s.point, &s.processes, &s.activity, s.activity_complete, None);
    }

    pub(crate) fn record_parts(
        &mut self,
        p: &Point,
        processes: &[HistProcess],
        activity: &[HistProcess],
        activity_complete: bool,
        pre_identified: Option<&HashMap<(i64, i64), HistProcess>>,
    ) {
        let now = p.time;
        if now <= 0.0 || !now.is_finite() {
            return;
        }
        self.prune(now);
        if self.last_compact == 0.0 {
            self.last_compact = now;
        } else if now - self.last_compact >= COMPACT_INTERVAL_SECS
            && let Err(e) = self.compact(now)
        {
            self.storage_warning = format!("History could not be compacted: {e}");
        }
        self.points.push_back(StoredPoint::from_point(p));
        self.append_ref(&RecordRef {
            kind: "point",
            machine: None,
            point: Some(p),
            snapshot: None,
            event: None,
        });
        self.record_processes_with(now, activity, activity_complete, pre_identified);
        if !processes.is_empty() && now - self.last_snapshot >= SNAPSHOT_INTERVAL_SECS {
            let mut order: Vec<usize> = (0..processes.len()).collect();
            let cmp = |&a: &usize, &b: &usize| {
                processes[b]
                    .cpu
                    .partial_cmp(&processes[a].cpu)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(processes[b].rss.cmp(&processes[a].rss))
            };
            if order.len() > SNAPSHOT_PROCESSES {
                order.select_nth_unstable_by(SNAPSHOT_PROCESSES, cmp);
                order.truncate(SNAPSHOT_PROCESSES);
            }
            order.sort_by(cmp);
            let mut top = Vec::with_capacity(order.len());
            let mut exe_scratch = String::with_capacity(256);
            for idx in order {
                let proc = &processes[idx];
                executable_key_into(&proc.name, &proc.cmd, &mut exe_scratch);
                if !self.executables.contains(exe_scratch.as_str()) {
                    self.executables.insert(exe_scratch.clone());
                }
                top.push(proc.clone());
            }
            if self.path.is_some() {
                let r = RecordRef {
                    kind: "snapshot",
                    machine: None,
                    point: None,
                    snapshot: Some(SnapshotRefSer { time: now, processes: &top }),
                    event: None,
                };
                if let Some((off, size)) = self.append_ref(&r) {
                    self.snapshots.push_back(SnapshotRef { time: now, loc: SnapLoc::File { off, size } });
                }
            } else {
                self.snapshots.push_back(SnapshotRef { time: now, loc: SnapLoc::Memory(Box::new(top)) });
            }
            self.last_snapshot = now;
        }
        self.resource(now, "cpu", "CPU use", p.cpu, self.limits[0] as f64);
        self.resource(now, "memory", "Memory use", p.memory, self.limits[1] as f64);
        if let Some(gpu) = p.gpu {
            self.resource(now, "gpu", "GPU use", gpu, self.limits[2] as f64);
        }
    }

    pub(crate) fn record_processes(&mut self, now: f64, current: &[HistProcess], complete: bool) {
        self.record_processes_with(now, current, complete, None);
    }

    fn record_processes_with(
        &mut self,
        now: f64,
        current: &[HistProcess],
        complete: bool,
        pre_identified: Option<&HashMap<(i64, i64), HistProcess>>,
    ) {
        if current.is_empty() {
            return;
        }
        self.activity_gen = self.activity_gen.wrapping_add(1);
        let cur_gen = self.activity_gen;
        let baseline = self.known.is_none() || self.last_activity == 0.0 || now - self.last_activity > 15.0;
        let mut exe_scratch = String::new();
        if baseline {
            let mut map = self.known.take().unwrap_or_else(|| HashMap::with_capacity(current.len()));
            map.clear();
            for p in current {
                executable_key_into(&p.name, &p.cmd, &mut exe_scratch);
                if !self.executables.contains(exe_scratch.as_str()) {
                    self.executables.insert(exe_scratch.clone());
                }
                map.insert((p.pid, p.start), (cur_gen, p.clone()));
            }
            self.known = Some(map);
            self.last_activity = now;
            return;
        }
        let mut known = self.known.take().unwrap_or_default();
        let last = self.last_activity;
        let identify = self.identify;
        for p in current {
            let key = (p.pid, p.start);
            if let Some((entry_gen, _)) = known.get_mut(&key) {
                *entry_gen = cur_gen;
                continue;
            }
            // In a partial list, a process that was running before the last sample has only
            // become busy enough to be listed.
            if !complete && !(p.start > 0 && p.start as f64 >= last - 2.0) {
                executable_key_into(&p.name, &p.cmd, &mut exe_scratch);
                if !self.executables.contains(exe_scratch.as_str()) {
                    self.executables.insert(exe_scratch.clone());
                }
                known.insert(key, (cur_gen, p.clone()));
                continue;
            }
            let p = pre_identified
                .and_then(|m| m.get(&key).cloned())
                .unwrap_or_else(|| identify(p.clone()));
            known.insert(key, (cur_gen, p.clone()));
            self.add_event(Event {
                time: now,
                kind: "process_start".into(),
                severity: "info".into(),
                title: format!("{} started", p.name),
                message: format!("{} started with PID {}.", p.name, p.pid),
                process: Some(p.clone()),
                ..Default::default()
            });
            executable_key_into(&p.name, &p.cmd, &mut exe_scratch);
            if !exe_scratch.is_empty() && !self.executables.contains(exe_scratch.as_str()) {
                self.add_event(Event {
                    time: now,
                    kind: "process_new".into(),
                    severity: "notice".into(),
                    title: format!("New executable: {}", p.name),
                    message: executable_message(&p),
                    process: Some(p.clone()),
                    ..Default::default()
                });
            }
            if p.signed == Some(false) {
                self.add_event(Event {
                    time: now,
                    kind: "process_unsigned".into(),
                    severity: "warning".into(),
                    title: format!("Unverified executable: {}", p.name),
                    message: format!("{} has no Authenticode signature that Windows can verify.", exe_scratch),
                    process: Some(p),
                    ..Default::default()
                });
            }
            if !self.executables.contains(exe_scratch.as_str()) {
                self.executables.insert(exe_scratch.clone());
            }
        }
        let mut gone: Vec<HistProcess> = Vec::new();
        known.retain(|_, (entry_gen, proc)| {
            if *entry_gen == cur_gen {
                true
            } else {
                gone.push(std::mem::take(proc));
                false
            }
        });
        if !gone.is_empty() {
            gone.sort_by_key(|p| (p.pid, p.start));
            for p in gone {
                if !complete && (self.alive)(&p) != Some(false) {
                    continue; // it left the list but may still run
                }
                self.add_event(Event {
                    time: now,
                    kind: "process_exit".into(),
                    severity: "info".into(),
                    title: format!("{} exited", p.name),
                    message: format!("{} (PID {}) exited.", p.name, p.pid),
                    process: Some(p),
                    ..Default::default()
                });
            }
        }
        self.known = Some(known);
        self.last_activity = now;
    }

    pub(crate) fn resource(&mut self, now: f64, metric: &'static str, label: &str, value: f64, threshold: f64) {
        let r = self.resources.entry(metric).or_default();
        if value >= threshold {
            if r.since == 0.0 {
                r.since = now;
            }
            if !r.active && now - r.since >= 30.0 {
                r.active = true;
                self.add_event(Event {
                    time: now,
                    kind: format!("resource_{metric}"),
                    severity: "warning".into(),
                    title: format!("{label} is high"),
                    message: format!(
                        "{label} stayed at or above {threshold:.0}% for 30 seconds (now {value:.0}%)."
                    ),
                    metric: metric.to_string(),
                    value,
                    threshold,
                    ..Default::default()
                });
            }
        } else if value < threshold - 15.0 {
            r.since = 0.0;
            r.active = false;
        }
    }

    pub(crate) fn add_event(&mut self, mut e: Event) {
        self.next_event_id += 1;
        e.id = format!("{}-{}-{}", (e.time * 1000.0) as i64, e.kind, self.next_event_id);
        self.append_ref(&RecordRef {
            kind: "event",
            machine: None,
            point: None,
            snapshot: None,
            event: Some(&e),
        });
        self.events.push_back(e);
        self.events_gen = self.events_gen.wrapping_add(1);
        self.trim_events(EVENT_SLACK);
    }

    /// Points, events and (optionally) a process snapshot for a time range (Go: `query`).
    pub fn query(&self, q: &Query, now: f64) -> QueryResult {
        let mut q = q.clone();
        if q.to <= 0.0 {
            q.to = now;
        }
        if q.from <= 0.0 {
            q.from = q.to - 3600.0;
        }
        if q.from > q.to {
            std::mem::swap(&mut q.from, &mut q.to);
        }
        q.from = q.from.max(now - RETENTION_SECS);
        if q.points == 0 {
            q.points = 600;
        }
        q.points = q.points.min(2000);
        let mut out = QueryResult {
            machine: self.machine.clone(),
            from: q.from,
            to: q.to,
            storage_warning: self.storage_warning.clone(),
            ..Default::default()
        };
        if let (Some(f), Some(l)) = (self.points.front(), self.points.back()) {
            out.oldest = f.time;
            out.newest = l.time;
        }
        let first = self.points.partition_point(|p| p.time < q.from);
        let last = self.points.partition_point(|p| p.time <= q.to).max(first);
        out.points = downsample(self.points.range(first..last), q.from, q.to, q.points);
        if q.event_type != "none" {
            let limit = if q.event_limit == 0 { 1000 } else { q.event_limit }.min(MAX_EVENTS);
            let lo = self.events.partition_point(|e| e.time < q.from);
            let hi = self.events.partition_point(|e| e.time <= q.to).max(lo);
            for e in self.events.range(lo..hi).rev() {
                if out.events.len() >= limit {
                    break;
                }
                if !q.event_type.is_empty() && event_group(&e.kind) != q.event_type && e.kind != q.event_type {
                    continue;
                }
                out.events.push(e.clone());
            }
        }
        if q.process_time > 0.0
            && let Some(snap) = self.snapshot_near(q.process_time)
        {
            out.process_time = snap.time;
            out.processes = snap.processes;
        }
        out
    }

    /// The snapshot taken nearest `time`, if one was taken within 30 seconds of it.
    pub fn snapshot_near(&self, time: f64) -> Option<Snapshot> {
        if self.snapshots.is_empty() {
            return None;
        }
        let mut i = self.snapshots.partition_point(|s| s.time < time) as isize;
        let len = self.snapshots.len() as isize;
        if i == len
            || (i > 0
                && (self.snapshots[(i - 1) as usize].time - time).abs()
                    <= (self.snapshots[i as usize].time - time).abs())
        {
            i -= 1;
        }
        if i < 0 || i >= len {
            return None;
        }
        let s = &self.snapshots[i as usize];
        if (s.time - time).abs() > SNAPSHOT_TOLERANCE_SECS {
            return None;
        }
        self.read_snapshot(s).ok()
    }

    /// Deletes everything recorded and starts the file again (Go: `clear`).
    pub fn clear(&mut self) -> Result<(), String> {
        self.file = None;
        self.points = VecDeque::new();
        self.snapshots = VecDeque::new();
        self.events = VecDeque::new();
        self.events_gen = self.events_gen.wrapping_add(1);
        self.clear_gen = self.clear_gen.wrapping_add(1);
        self.known = None;
        self.activity_gen = 0;
        self.executables = HashSet::new();
        self.resources = HashMap::new();
        self.last_activity = 0.0;
        self.last_snapshot = 0.0;
        self.rewrite()?;
        self.open_append()
    }
}

fn tmp_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(".tmp");
    PathBuf::from(s)
}

fn executable_message(p: &HistProcess) -> String {
    if !p.cmd.is_empty() {
        format!("{} ran for the first time in the recorded history.", p.cmd)
    } else {
        format!("{} ran for the first time in the recorded history.", p.name)
    }
}

/// The group an event type belongs to: `alerts` (first runs, signature and high-use alerts),
/// `processes` (starts and exits) or `other` (Go: `eventGroup`).
pub fn event_group(kind: &str) -> &'static str {
    if kind == "process_new" || kind == "process_unsigned" || kind.starts_with("resource_") {
        "alerts"
    } else if kind.starts_with("process_") {
        "processes"
    } else {
        "other"
    }
}

/// Averages time-ordered points into at most `limit` equal slices of `from`–`to`.
fn downsample<'a>(
    points: std::collections::vec_deque::Iter<'a, StoredPoint>,
    from: f64,
    to: f64,
    limit: usize,
) -> Vec<Point> {
    if points.len() <= limit || limit == 0 {
        return points.map(StoredPoint::point).collect();
    }
    let width = ((to - from) / limit as f64).max(0.001);
    let mut out = Vec::with_capacity(limit);
    let mut sum = PointSum::default();
    let mut bucket: isize = -1;
    for p in points {
        let i = (((p.time - from) / width) as isize).clamp(0, limit as isize - 1);
        if i != bucket && sum.n > 0 {
            out.push(sum.mean().point());
            sum = PointSum::default();
        }
        bucket = i;
        sum.add(p);
    }
    if sum.n > 0 {
        out.push(sum.mean().point());
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A temporary folder removed when dropped.
    pub(crate) struct TempDir(pub PathBuf);
    impl TempDir {
        pub(crate) fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static N: AtomicU64 = AtomicU64::new(0);
            let p = std::env::temp_dir().join(format!(
                "kds-hist-{tag}-{}-{}-{}",
                std::process::id(),
                (now_secs() * 1e6) as u64,
                N.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        pub(crate) fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Go's `historyTestStore`: a store with a path whose file is never opened, so nothing
    /// is written (and snapshots are not kept).
    fn test_store(dir: &TempDir) -> MachineHistory {
        let mut h = MachineHistory::memory("");
        h.path = Some(dir.path().join("history.jsonl"));
        h
    }

    fn sample(at: f64, activity: Vec<HistProcess>) -> HistorySample {
        HistorySample {
            point: Point { time: at, cpu: 20.0, memory: 40.0, ..Default::default() },
            processes: Vec::new(),
            activity,
            activity_complete: true,
        }
    }

    fn types<'a, I: IntoIterator<Item = &'a Event>>(events: I) -> Vec<&'a str> {
        events.into_iter().map(|e| e.kind.as_str()).collect()
    }

    fn proc(pid: i64, start: i64, name: &str, cmd: &str) -> HistProcess {
        HistProcess { pid, start, name: name.into(), cmd: cmd.into(), ..Default::default() }
    }

    #[test]
    fn process_events_and_identity() {
        let dir = TempDir::new("ident");
        let mut h = test_store(&dir);
        h.set_identify(|mut p| {
            p.signed = Some(false);
            p.publisher.clear();
            p
        });
        let old = proc(10, 100, "old.exe", r"C:\Apps\old.exe");
        h.record_processes(1000.0, std::slice::from_ref(&old), true);
        assert!(h.events.is_empty(), "baseline created events: {:?}", types(&h.events));
        let started = proc(10, 200, "new.exe", r"C:\Apps\new.exe");
        h.record_processes(1001.0, &[old.clone(), started.clone()], true);
        assert_eq!(types(&h.events), ["process_start", "process_new", "process_unsigned"]);
        assert_eq!(h.events[0].process.as_ref().unwrap().identity(), "10:200", "PID reuse is told apart by start time");
        // A known unsigned executable alerts on a later start too, without another first-run alert.
        h.record_processes(1002.0, std::slice::from_ref(&old), true);
        h.record_processes(1003.0, &[old, started], true);
        assert_eq!(
            types(&h.events),
            ["process_start", "process_new", "process_unsigned", "process_exit", "process_start", "process_unsigned"]
        );
        assert_eq!(event_group("process_new"), "alerts");
        assert_eq!(event_group("process_unsigned"), "alerts");
        assert_eq!(event_group("process_start"), "processes");
        assert_eq!(event_group("resource_cpu"), "alerts");
    }

    #[test]
    fn unknown_identity_is_not_unsigned() {
        let dir = TempDir::new("unknown");
        let mut h = test_store(&dir);
        h.set_identify(identity::identify_process);
        h.record_processes(1000.0, &[proc(1, 1, "one", "")], true);
        let missing = dir.path().join("missing.exe").to_string_lossy().to_string();
        h.record_processes(1001.0, &[proc(2, 2, "two", &missing)], true);
        assert!(!h.events.iter().any(|e| e.kind == "process_unsigned"), "an inaccessible executable was called unsigned");
        let p = identity::identify_process(proc(0, 0, "", &missing));
        assert!(p.signed.is_none() && p.publisher.is_empty(), "{p:?}");
    }

    #[test]
    fn partial_process_lists_do_not_invent_starts_or_exits() {
        let dir = TempDir::new("partial");
        let mut h = test_store(&dir);
        let a = proc(1, 900, "a", "");
        let b = proc(2, 900, "b", "");
        h.record_processes(1000.0, std::slice::from_ref(&a), false);
        // b ran before the last sample: it has only become busy enough to be listed.
        h.record_processes(1001.0, &[a.clone(), b.clone()], false);
        assert!(h.events.is_empty(), "{:?}", types(&h.events));
        // a really started now.
        let fresh = proc(3, 1001, "fresh", "");
        h.record_processes(1002.0, &[a.clone(), b.clone(), fresh.clone()], false);
        assert_eq!(types(&h.events), ["process_start", "process_new"]);
        // b leaves the list; nothing can tell whether it still runs, so no exit.
        h.record_processes(1003.0, &[a.clone(), fresh.clone()], false);
        assert_eq!(h.events.len(), 2);
        // fresh leaves the list and the check says it is gone.
        h.set_alive_check(|p| Some(p.pid != 3));
        h.record_processes(1004.0, std::slice::from_ref(&a), false);
        assert_eq!(types(&h.events), ["process_start", "process_new", "process_exit"]);
    }

    #[test]
    fn resource_warning_timing_and_reset() {
        let dir = TempDir::new("res");
        let mut h = test_store(&dir);
        for i in 0..29 {
            h.resource(1000.0 + i as f64, "cpu", "CPU use", 95.0, 90.0);
        }
        assert!(h.events.is_empty(), "resource warning fired before 30 seconds");
        h.resource(1029.5, "cpu", "CPU use", 95.0, 90.0);
        h.resource(1030.0, "cpu", "CPU use", 95.0, 90.0);
        assert_eq!(types(&h.events), ["resource_cpu"]);
        assert_eq!(h.events[0].message, "CPU use stayed at or above 90% for 30 seconds (now 95%).");
        assert_eq!(h.events[0].title, "CPU use is high");
        h.resource(1031.0, "cpu", "CPU use", 99.0, 90.0);
        assert_eq!(h.events.len(), 1, "active resource warning repeated");
        h.resource(1032.0, "cpu", "CPU use", 80.0, 90.0); // hysteresis keeps the incident active
        h.resource(1040.0, "cpu", "CPU use", 99.0, 90.0);
        assert_eq!(h.events.len(), 1, "resource warning reset inside the margin");
        h.resource(1041.0, "cpu", "CPU use", 70.0, 90.0);
        for i in 0..31 {
            h.resource(1042.0 + i as f64, "cpu", "CPU use", 95.0, 90.0);
        }
        assert_eq!(h.events.len(), 2, "resource warning did not rearm");
    }

    #[test]
    fn prune_and_compaction() {
        let now = now_secs().floor();
        let dir = TempDir::new("prune");
        let mut h = test_store(&dir);
        h.record(&sample(now - 73.0 * 3600.0 + 0.5, vec![]));
        h.record(&sample(now - 3600.0 + 0.5, vec![]));
        h.add_event(Event { time: now - 73.0 * 3600.0, kind: "process_start".into(), ..Default::default() });
        h.prune(now);
        assert_eq!((h.points.len(), h.events.len()), (1, 0), "retention was not applied");

        let path = dir.path().join("history2.jsonl");
        let mut store = MachineHistory::open(&path, now).unwrap();
        let old = now - 73.0 * 3600.0;
        store.record(&sample(old, vec![]));
        store.record(&sample(now - 2.0 * 3600.0, vec![]));
        store.last_compact = old - 3600.0;
        store.record(&sample(now, vec![]));
        let data = fs::read(&path).unwrap();
        let mut loaded = MachineHistory::memory("");
        loaded.path = Some(path.clone());
        loaded.load(now).unwrap();
        assert!(!data.is_empty());
        assert_eq!((store.points.len(), loaded.points.len()), (2, 2), "compacted file has wrong data");
    }

    #[test]
    fn query_and_downsample() {
        let dir = TempDir::new("query");
        let mut h = test_store(&dir);
        let base = (now_secs() - 3600.0).floor();
        for i in 0..10 {
            let mut s = sample(base + i as f64, vec![]);
            s.point.cpu = i as f64;
            if i % 2 == 0 {
                s.point.gpu = Some((i * 2) as f64);
            }
            h.record(&s);
        }
        h.add_event(Event { time: base + 2.0, kind: "process_start".into(), ..Default::default() });
        h.add_event(Event { time: base + 3.0, kind: "resource_cpu".into(), ..Default::default() });
        let q = Query { from: base, to: base + 9.0, points: 5, event_type: "alerts".into(), ..Default::default() };
        let out = h.query(&q, now_secs());
        assert_eq!(out.points.len(), 5);
        assert_eq!(types(&out.events), ["resource_cpu"]);
        assert_eq!(out.points[0].cpu, 0.5);
        assert_eq!(out.points[0].gpu, Some(0.0), "downsample did not average present optional values");
        assert_eq!(out.points[1].gpu, Some(4.0), "optional values were not averaged over reported samples");
        let swapped = h.query(&Query { from: base + 9.0, to: base, event_limit: 1, ..Default::default() }, now_secs());
        assert!(!swapped.points.is_empty());
        assert_eq!(types(&swapped.events), ["resource_cpu"], "range swap or newest-first limit failed");
    }

    #[test]
    fn snapshots_and_persistence() {
        let dir = TempDir::new("snap");
        let path = dir.path().join("history.jsonl");
        let now = now_secs().floor();
        let mut h = MachineHistory::open(&path, now).unwrap();
        let base = now - 60.0;
        let mut s = sample(base, vec![proc(100, 1, "app", "")]);
        for j in 0..35 {
            s.processes.push(HistProcess {
                pid: j + 1,
                start: 1,
                name: format!("p{j}"),
                cpu: j as f64,
                rss: j,
                ..Default::default()
            });
        }
        h.record(&s);
        assert_eq!(h.snapshots.len(), 1, "snapshot was not recorded");
        let snap = h.read_snapshot(&h.snapshots[0]).unwrap();
        assert_eq!(snap.processes.len(), 30);
        assert_eq!(snap.processes[0].pid, 35, "snapshot was not sorted");
        h.add_event(Event { time: base, kind: "process_start".into(), ..Default::default() });
        h.close();
        drop(h);
        let mut reopened = MachineHistory::open(&path, now).unwrap();
        let out = reopened.query(&Query { from: base - 1.0, to: base + 1.0, process_time: base + 2.0, ..Default::default() }, now);
        assert_eq!(out.points.len(), 1);
        assert_eq!(out.processes.len(), 30);
        assert_eq!(out.process_time, base);
        assert_eq!(out.events.len(), 1);
        let far = reopened.query(&Query { from: base - 1.0, to: base + 100.0, process_time: base + 31.0, ..Default::default() }, now);
        assert!(far.processes.is_empty(), "selected a process snapshot too far from the requested time");
        reopened.clear().unwrap();
        let cleared = reopened.query(&Query { from: base - 1.0, to: base + 1.0, ..Default::default() }, now);
        assert!(cleared.points.is_empty() && cleared.events.is_empty() && reopened.snapshots.is_empty(), "clear left history behind");
    }

    #[test]
    fn load_skips_corrupt_lines() {
        let dir = TempDir::new("corrupt");
        let path = dir.path().join("history.jsonl");
        let now = now_secs().floor();
        let point = Point { time: now - 60.0, cpu: 12.0, ..Default::default() };
        let line = serde_json::to_string(&Record { kind: "point".into(), point: Some(point), ..Default::default() }).unwrap();
        // A truncated last line, as after a crash, is skipped too.
        let data = format!("not json\n{line}\n{{\"kind\":\"point\",\"point\":null}}\r\n{{\"kind\":\"point\",\"poi");
        fs::write(&path, data).unwrap();
        let h = MachineHistory::open(&path, now).unwrap();
        assert_eq!(h.points.len(), 1);
        assert_eq!(h.points[0].cpu, 12.0, "valid records around corrupt lines were lost");
    }

    #[test]
    fn reads_go_written_lines() {
        let dir = TempDir::new("golines");
        let path = dir.path().join("history.jsonl");
        let now = now_secs().floor();
        let t = now - 30.0;
        let data = format!(
            "{{\"kind\":\"meta\",\"machine\":\"local\"}}\n\
             {{\"kind\":\"point\",\"point\":{{\"time\":{t},\"cpu\":5,\"memory\":50,\"gpu\":7,\"rx\":1,\"tx\":2,\"diskRead\":3,\"cpuTemp\":44}}}}\n\
             {{\"kind\":\"snapshot\",\"snapshot\":{{\"time\":{t},\"processes\":[{{\"pid\":4,\"start\":9,\"name\":\"x.exe\",\"cpu\":1,\"rss\":2,\"mem\":0.1,\"signed\":true}}]}}}}\n\
             {{\"kind\":\"event\",\"event\":{{\"id\":\"1-process_new-2\",\"time\":{t},\"type\":\"process_new\",\"severity\":\"notice\",\"title\":\"New executable: x.exe\",\"message\":\"m\",\"process\":{{\"pid\":4,\"start\":9,\"name\":\"x.exe\",\"cpu\":0,\"rss\":0,\"mem\":0}}}}}}\n"
        );
        fs::write(&path, data).unwrap();
        let h = MachineHistory::open(&path, now).unwrap();
        assert_eq!(h.machine, "local");
        let out = h.query(&Query { from: t - 1.0, to: t + 1.0, process_time: t, ..Default::default() }, now);
        assert_eq!(out.points[0].gpu, Some(7.0));
        assert_eq!(out.points[0].cpu_temp, Some(44.0));
        assert_eq!(out.points[0].disk_active, None);
        assert_eq!(out.processes[0].signed, Some(true));
        assert_eq!(out.events[0].kind, "process_new");
        // The rewrite on open keeps Go's field names and leaves out empty values.
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"diskRead\":3.0") || text.contains("\"diskRead\":3"), "{text}");
        assert!(!text.contains("diskWrite") && !text.contains("\"ppid\""), "{text}");
        assert!(text.contains("\"type\":\"process_new\""), "{text}");
    }

    #[test]
    fn coarsens_old_samples() {
        let now = now_secs().floor();
        let dir = TempDir::new("coarse");
        let mut h = test_store(&dir);
        let start = ((now - 8.0 * 3600.0) / COARSE_STEP_SECS).floor() * COARSE_STEP_SECS;
        for i in 0..8 * 3600 {
            let mut s = sample(start + i as f64, vec![]);
            s.point.cpu = (i % 10) as f64;
            h.record(&s);
        }
        h.coarsen(now);
        let cutoff = now - DETAIL_WINDOW_SECS;
        let (mut old, mut recent) = (0, 0);
        for p in &h.points {
            if p.time < cutoff - COARSE_STEP_SECS {
                old += 1;
                assert!((4.0..=5.0).contains(&p.cpu), "old samples were not averaged: {p:?}");
            } else {
                recent += 1;
            }
        }
        assert!(old <= 2 * 3600 / 10 + 1 && recent >= 6 * 3600 - 20, "coarsening kept {old} old and {recent} recent points");
        let before = h.points.len();
        h.coarsen(now);
        assert_eq!(h.points.len(), before, "coarsening again merged buckets twice");
    }

    #[test]
    fn compaction_keeps_snapshots() {
        let dir = TempDir::new("compactsnap");
        let path = dir.path().join("history.jsonl");
        let now = now_secs().floor();
        let mut h = MachineHistory::open(&path, now).unwrap();
        let base = now - 3600.0;
        for i in 0..3 {
            let mut s = sample(base + (i * 20) as f64, vec![]);
            s.processes = vec![proc(100 + i, 1, &format!("p{i}"), r"C:\p.exe")];
            h.record(&s);
        }
        h.compact(base + 60.0).unwrap();
        let mut s = sample(base + 80.0, vec![]);
        s.processes = vec![proc(200, 1, "after", "")];
        h.record(&s);
        for (i, want) in [100, 101, 102, 200].into_iter().enumerate() {
            let at = base + [0.0, 20.0, 40.0, 80.0][i];
            let out = h.query(&Query { from: base - 1.0, to: base + 100.0, process_time: at, ..Default::default() }, now);
            assert_eq!(out.process_time, at, "snapshot {i} after compaction");
            assert_eq!(out.processes.len(), 1);
            assert_eq!(out.processes[0].pid, want);
        }
    }

    #[test]
    fn events_stay_bounded() {
        let dir = TempDir::new("bounded");
        let mut h = test_store(&dir);
        let at = now_secs();
        for _ in 0..MAX_EVENTS + EVENT_SLACK + 10 {
            h.add_event(Event { time: at, kind: "process_start".into(), ..Default::default() });
        }
        assert!(h.events.len() <= MAX_EVENTS + EVENT_SLACK, "event list was not trimmed: {}", h.events.len());
        let out = h.query(&Query { from: at - 1.0, to: at + 1.0, event_limit: MAX_EVENTS * 2, ..Default::default() }, now_secs());
        assert_eq!(out.events.len(), MAX_EVENTS);
    }

    #[test]
    fn memory_history_keeps_snapshots() {
        let mut h = MachineHistory::memory("local");
        let now = now_secs().floor();
        let mut s = sample(now, vec![]);
        s.processes = vec![proc(7, 1, "seven", "")];
        h.record(&s);
        assert_eq!(h.snapshot_near(now + 5.0).unwrap().processes[0].pid, 7);
    }

    #[test]
    fn clean_path_like_go() {
        if cfg!(windows) {
            assert_eq!(clean_path(r"C:\Apps\.\x\..\new.exe"), r"C:\Apps\new.exe");
            assert_eq!(clean_path("C:/Apps//a.exe"), r"C:\Apps\a.exe");
        } else {
            assert_eq!(clean_path("/usr//bin/./x/../sshd"), "/usr/bin/sshd");
            assert_eq!(clean_path("a/../../b"), "../b");
        }
        assert_eq!(executable_key("Name.EXE", ""), "name.exe");
    }
}
