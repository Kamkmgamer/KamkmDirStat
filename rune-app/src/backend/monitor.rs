//! Activity monitor: CPU, memory, GPU, network and processes of this computer or of a
//! server, sampled about once a second, plus the actions to end processes and free the
//! cache.
//!
//! Port of `internal/monitor/monitor.go`. The pieces:
//!
//! - The sample model ([`MonitorSample`], [`MonitorHello`], ...). Every platform produces
//!   the same model; the protocol client turns `remote_monitor.py`'s JSON into it.
//! - [`MonitorSession`] monitors one computer at a time, on its own threads, and keeps it
//!   running: a monitor that stalls or whose connection drops after it first connected is
//!   replaced, so a heavily loaded machine does not leave the view frozen. The UI polls
//!   [`MonitorSession::status`] and queues actions with [`MonitorSession::action`].
//! - The local monitor of each platform: Windows samples with the same system queries
//!   Task Manager uses (`monitor_windows`), macOS reads Mach and libproc statistics
//!   (`monitor_macos`), and Linux runs `remote_monitor.py` locally (`monitor_linux`), the
//!   same sampler servers run over SSH.
//! - [`LocalSampler`] and [`end_local_process`], the older synchronous API the UI calls.

// The session API is wired to the UI in a later round.
#![allow(dead_code)]

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------------------
// Sample model
// ---------------------------------------------------------------------------------------

/// One graphics adapter.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GpuSample {
    pub name: String,
    /// "NVIDIA", "AMD", "Intel", "Apple", "Qualcomm", or empty when unknown.
    pub vendor: String,
    /// Utilisation in percent; 0 when unknown (see `util`).
    pub util_pct: f32,
    /// Memory in use in MiB; 0 when unknown (see `mem_used_bytes`).
    pub mem_used_mb: u64,
    /// Memory size in MiB; 0 when unknown (see `mem_total_bytes`).
    pub mem_total_mb: u64,
    pub temp_c: Option<f32>,
    pub power_w: Option<f32>,
    /// Utilisation in percent, or None when the system does not report it (for example
    /// in the first sample on Windows, which has no earlier one to measure from).
    pub util: Option<f32>,
    /// Memory in use in bytes, when known.
    pub mem_used_bytes: Option<u64>,
    /// Memory size in bytes, when known.
    pub mem_total_bytes: Option<u64>,
}

/// Average utilization across adapters that supply a reading, including idle adapters.
pub(crate) fn gpu_average(sample: &MonitorSample) -> Option<f32> {
    let (sum, count) = sample.gpus.iter().filter_map(|gpu| gpu.util)
        .filter(|value| value.is_finite())
        .fold((0.0, 0u32), |(sum, count), value| (sum + value, count + 1));
    (count != 0).then(|| sum / count as f32)
}

impl GpuSample {
    /// Builds an entry from what the samplers report, filling the legacy fields too.
    pub fn new(
        vendor: &str,
        name: &str,
        util: Option<f64>,
        mem_used: Option<f64>,
        mem_total: Option<f64>,
        temp: Option<f64>,
        power: Option<f64>,
    ) -> Self {
        let bytes = |v: Option<f64>| v.filter(|v| v.is_finite() && *v >= 0.0).map(|v| v as u64);
        let mem_used_bytes = bytes(mem_used);
        let mem_total_bytes = bytes(mem_total);
        let util = util.filter(|v| v.is_finite()).map(|v| v as f32);
        GpuSample {
            name: name.to_string(),
            vendor: vendor.to_string(),
            util_pct: util.unwrap_or(0.0),
            mem_used_mb: mem_used_bytes.unwrap_or(0) >> 20,
            mem_total_mb: mem_total_bytes.unwrap_or(0) >> 20,
            temp_c: temp.filter(|v| v.is_finite()).map(|v| v as f32),
            power_w: power.filter(|v| v.is_finite()).map(|v| v as f32),
            util,
            mem_used_bytes,
            mem_total_bytes,
        }
    }
}

/// One network interface. Rates are bytes per second since the previous sample.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct NetIfaceSample {
    pub name: String,
    pub rx_bps: f64,
    pub tx_bps: f64,
    pub total_rx: u64,
    pub total_tx: u64,
}

/// One process.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ProcessSample {
    /// Process I/O can include devices and network traffic on Windows.
    #[serde(default)]
    pub io_bps: Option<[f64; 2]>,
    pub pid: u32,
    pub name: String,
    /// The owner's account name (never a raw SID or UID unless the name cannot be found).
    pub user: String,
    /// Share of the whole machine's CPU time, 0-100.
    pub cpu_pct: f32,
    /// Memory: the private working set on Windows, the footprint on macOS, RSS on Linux.
    pub mem_bytes: u64,
    /// Start time token to pass back when ending the process, so a reused PID is refused.
    /// Its unit depends on the platform (milliseconds since 1601 on Windows, milliseconds
    /// since 1970 on macOS, clock ticks after boot on Linux); treat it as opaque.
    pub start_time: u64,
    pub ppid: u32,
    /// Owned by the account running the monitor.
    pub own: bool,
    /// `mem_bytes` as a share of physical memory, 0-100.
    pub mem_pct: f32,
    /// A kernel process or thread.
    pub kernel: bool,
    /// Part of the system or of this app; it cannot be ended here.
    pub protected: bool,
    /// The executable path or command line, when known.
    pub cmd: String,
}

/// What the monitored computer says about itself once, when the monitor connects.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct MonitorHello {
    /// "windows", "linux" or "darwin".
    #[serde(default)]
    pub platform: String,
    /// "admin" (Windows, running as administrator), "root", "sudo" (no password needed),
    /// "sudo-password" (actions on other users' processes need the password), or "none".
    #[serde(default)]
    pub privilege: String,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub host: String,
    /// Human-readable OS name, such as "Windows 11 Pro 24H2 (build 26100)".
    #[serde(default)]
    pub system: String,
    /// CPU architecture.
    #[serde(default)]
    pub machine: String,
    #[serde(default, rename = "cpuModel")]
    pub cpu_model: String,
}

impl MonitorHello {
    /// True when privileged actions (ending other users' processes, freeing the cache)
    /// need the account password, which the UI asks for each time and never stores.
    pub fn needs_password(&self) -> bool {
        self.privilege == "sudo-password"
    }

    /// True when the monitor can end other users' processes and free the cache.
    pub fn is_privileged(&self) -> bool {
        matches!(self.privilege.as_str(), "admin" | "root" | "sudo" | "sudo-password")
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub struct DiskSample {
    pub read: f64,
    pub write: f64,
    pub active: Option<f64>,
    pub latency_ms: Option<f64>,
    pub mhz: Option<f64>,
    pub temp_c: Option<f64>,
}

/// One sample of the whole machine.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct MonitorSample {
    #[serde(default)]
    pub disk: Option<DiskSample>,
    pub timestamp_ms: i64,
    pub host_name: String,
    pub os_name: String,
    pub uptime_secs: u64,
    pub cpu_brand: String,
    /// Total CPU use, 0-100.
    pub cpu_pct: f32,
    /// User-mode share of CPU time, 0-100.
    pub cpu_user_pct: f32,
    /// Kernel-mode share of CPU time (excluding idle), 0-100.
    pub cpu_kernel_pct: f32,
    pub per_core: Vec<f32>,
    pub mem_total: u64,
    pub mem_used: u64,
    pub mem_available: u64,
    /// Cache: the standby list on Windows, file-backed and purgeable memory on macOS,
    /// page cache and reclaimable slab on Linux.
    pub mem_cached: u64,
    pub swap_total: u64,
    pub swap_used: u64,
    pub gpus: Vec<GpuSample>,
    pub net_rx_bps: f64,
    pub net_tx_bps: f64,
    pub interfaces: Vec<NetIfaceSample>,
    /// Number of processes on the machine.
    pub total_process_count: usize,
    /// The processes; see `processes_complete`.
    pub processes: Vec<ProcessSample>,

    /// Time spent waiting for I/O, 0-100 (Linux only).
    pub cpu_iowait_pct: Option<f32>,
    /// 1, 5 and 15 minute load averages (empty on Windows).
    pub load_avg: Vec<f64>,
    /// Free memory: the free and zeroed lists on Windows.
    pub mem_free: u64,
    pub mem_buffers: u64,
    /// Modified memory waiting to be written.
    pub mem_dirty: u64,
    /// Shared memory (Linux).
    pub mem_shmem: u64,
    /// Wired memory (macOS).
    pub mem_wired: Option<u64>,
    /// Compressed memory (macOS).
    pub mem_compressed: Option<u64>,
    /// Commit charge in bytes (Windows).
    pub commit_used: Option<u64>,
    /// Commit limit in bytes (Windows).
    pub commit_limit: Option<u64>,
    /// Why GPU figures are missing, or empty.
    pub gpu_note: String,
    /// True when `processes` lists every process; false when it holds only the busiest
    /// ones (the 60 using the most CPU and the 60 using the most memory, as servers send).
    pub processes_complete: bool,
}

/// Number of points used as the fallback window when samples carry no timestamps,
/// and the number of columns in the high-core-count heat map.
pub const SPARK_LEN: usize = 60;
/// Fixed time span shown across every Activity chart (one minute), regardless of update rate.
pub const SPARK_WINDOW_MS: i64 = 60_000;
/// Safety cap on retained points in one minute (covers 10 Hz sampling plus jitter).
pub const SPARK_MAX_POINTS: usize = 660;

/// Rolling history for the sparklines (always retains the last minute).
#[derive(Debug, Clone, Default)]
pub struct MonitorHistoryRing {
    pub times: VecDeque<i64>,
    pub cpu: VecDeque<f32>,
    pub mem: VecDeque<f32>,
    pub gpu: VecDeque<f32>,
    pub net_rx: VecDeque<f32>,
    pub net_tx: VecDeque<f32>,
    pub per_core: Vec<VecDeque<f32>>,
}

impl MonitorHistoryRing {
    pub fn push(&mut self, s: &MonitorSample) {
        self.times.push_back(s.timestamp_ms);
        self.cpu.push_back(s.cpu_pct.clamp(0.0, 100.0));
        let mem_pct = if s.mem_total > 0 {
            (s.mem_used as f32 / s.mem_total as f32) * 100.0
        } else {
            0.0
        };
        self.mem.push_back(mem_pct.clamp(0.0, 100.0));
        let gpu_pct = s.gpus.iter().map(|g| g.util_pct).fold(0.0f32, f32::max);
        self.gpu.push_back(gpu_pct.clamp(0.0, 100.0));
        self.net_rx.push_back(s.net_rx_bps as f32);
        self.net_tx.push_back(s.net_tx_bps as f32);

        if self.per_core.len() != s.per_core.len() {
            self.per_core = vec![VecDeque::with_capacity(SPARK_LEN); s.per_core.len()];
        }
        for (ring, &val) in self.per_core.iter_mut().zip(s.per_core.iter()) {
            ring.push_back(val.clamp(0.0, 100.0));
        }

        // Keep one full minute of timed samples (plus one anchor sample at/before the left edge
        // so the curve exits cleanly at x = 0). Samples without timestamps fall back to SPARK_LEN.
        let cutoff = s.timestamp_ms.saturating_sub(SPARK_WINDOW_MS);
        while self.times.len() > SPARK_MAX_POINTS
            || (s.timestamp_ms <= 0 && self.times.len() > SPARK_LEN)
            || (s.timestamp_ms > 0
                && self.times.len() > 2
                && self.times[0] > 0
                && self.times[1] <= cutoff)
        {
            self.times.pop_front();
            let keep = self.times.len();
            if self.cpu.len() > keep { self.cpu.pop_front(); }
            if self.mem.len() > keep { self.mem.pop_front(); }
            if self.gpu.len() > keep { self.gpu.pop_front(); }
            if self.net_rx.len() > keep { self.net_rx.pop_front(); }
            if self.net_tx.len() > keep { self.net_tx.pop_front(); }
            for ring in &mut self.per_core {
                if ring.len() > keep {
                    ring.pop_front();
                }
            }
        }
    }
}

/// Rounds to one decimal, as the Go samplers do.
pub(crate) fn round1(v: f64) -> f64 {
    (v * 10.0 + 0.5).trunc() / 10.0
}

/// Rounds to two decimals, as the Go samplers do.
pub(crate) fn round2(v: f64) -> f64 {
    (v * 100.0 + 0.5).trunc() / 100.0
}

/// Go's architecture names, which the hello message reports on Windows and macOS.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub(crate) fn go_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        other => other,
    }
}

/// Sums interface rates into the sample's totals.
pub(crate) fn sum_network(sample: &mut MonitorSample) {
    sample.net_rx_bps = sample.interfaces.iter().map(|i| i.rx_bps).sum();
    sample.net_tx_bps = sample.interfaces.iter().map(|i| i.tx_bps).sum();
}

// ---------------------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------------------

/// A request for the monitored computer: end a process or free the cache. It is sent to
/// `remote_monitor.py` as one JSON line, exactly as monitor.go's `Action`.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct MonitorAction {
    /// Chosen by the caller; the result carries the same ID.
    pub id: i64,
    /// "kill" or "dropcaches".
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub pid: i64,
    /// The process's `start_time` from the sample.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub start: i64,
    /// "TERM" (End) or "KILL" (Force end).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub signal: String,
    /// The sudo or administrator password for this one action. Never stored.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub password: String,
}

fn is_zero(v: &i64) -> bool {
    *v == 0
}

impl std::fmt::Debug for MonitorAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MonitorAction")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("pid", &self.pid)
            .field("start", &self.start)
            .field("signal", &self.signal)
            .field("password", &if self.password.is_empty() { "" } else { "<redacted>" })
            .finish()
    }
}

impl MonitorAction {
    /// Ends process `pid` whose sample reported `start`. `force` sends KILL (Force end);
    /// otherwise the process is asked to close (End).
    pub fn end_process(id: i64, pid: u32, start: u64, force: bool, password: Option<String>) -> Self {
        MonitorAction {
            id,
            kind: "kill".into(),
            pid: pid as i64,
            start: start as i64,
            signal: if force { "KILL" } else { "TERM" }.into(),
            password: password.unwrap_or_default(),
        }
    }

    /// Frees the cache: the standby list on Windows, purge on macOS, drop_caches on Linux.
    pub fn drop_caches(id: i64, password: Option<String>) -> Self {
        MonitorAction { id, kind: "dropcaches".into(), password: password.unwrap_or_default(), ..Default::default() }
    }

    pub(crate) fn force(&self) -> bool {
        self.signal == "KILL"
    }
}

/// Checks an action before it is queued (monitor.go's validateMonitorAction).
pub fn validate_action(a: &MonitorAction) -> Result<(), String> {
    match a.kind.as_str() {
        "kill" => {
            if a.pid <= 1 || a.start < 0 || (a.signal != "TERM" && a.signal != "KILL") {
                return Err("Invalid request to end a process.".into());
            }
        }
        "dropcaches" => {
            if a.pid != 0 || !a.signal.is_empty() {
                return Err("Invalid request to free the cache.".into());
            }
        }
        _ => return Err("Unknown monitor action.".into()),
    }
    if a.password.len() > 1024 {
        return Err("The password is too long.".into());
    }
    Ok(())
}

/// The outcome of an action.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ActionResult {
    /// The action's ID; None when the request could not be read.
    #[serde(default)]
    pub id: Option<i64>,
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub message: String,
}

impl ActionResult {
    pub(crate) fn from_outcome(id: i64, outcome: Result<String, String>) -> Self {
        match outcome {
            Ok(message) => ActionResult { id: Some(id), ok: true, message },
            Err(message) => ActionResult { id: Some(id), ok: false, message },
        }
    }
}

/// The most results a status keeps.
pub const MAX_MONITOR_RESULTS: usize = 20;

// ---------------------------------------------------------------------------------------
// Session status, cancellation and the context a monitor runs in
// ---------------------------------------------------------------------------------------

/// What a session knows: its connection, the newest sample and recent action results.
#[derive(Debug, Clone, Default)]
pub struct MonitorStatus {
    pub running: bool,
    /// History key of the monitored computer: "local", or user@host:port.
    pub machine: String,
    pub connecting: bool,
    /// Set while the monitor replaces a connection that stalled or dropped.
    pub reconnecting: bool,
    pub error: Option<String>,
    pub hello: Option<MonitorHello>,
    pub sample: Option<Arc<MonitorSample>>,
    /// Increases with every sample.
    pub seq: u64,
    /// The latest results, oldest first, at most [`MAX_MONITOR_RESULTS`].
    pub results: Vec<ActionResult>,
}

impl MonitorStatus {
    /// The result of the action with this ID, once it has arrived.
    pub fn result(&self, id: i64) -> Option<&ActionResult> {
        self.results.iter().rev().find(|r| r.id == Some(id))
    }

    pub(crate) fn add_result(&mut self, r: ActionResult) {
        self.results.push(r);
        if self.results.len() > MAX_MONITOR_RESULTS {
            let extra = self.results.len() - MAX_MONITOR_RESULTS;
            self.results.drain(..extra);
        }
    }
}

/// Why a monitor run ended.
#[derive(Debug, Clone, PartialEq)]
pub enum RunError {
    /// Stopped, or replaced by a newer monitor.
    Canceled,
    /// Failed with a message for the user.
    Failed(String),
}

impl RunError {
    pub fn message(&self) -> String {
        match self {
            RunError::Canceled => "The monitor was stopped.".into(),
            RunError::Failed(m) => m.clone(),
        }
    }
}

impl From<String> for RunError {
    fn from(m: String) -> Self {
        RunError::Failed(m)
    }
}

type Callback = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct CancelInner {
    cancelled: AtomicBool,
    callbacks: Mutex<Vec<Callback>>,
    wake: Condvar,
}

/// A cancellation signal shared between threads, like Go's context cancellation. Callbacks
/// registered with [`CancelToken::on_cancel`] run once when it is cancelled, which is how
/// blocked reads are unblocked (by closing the connection or ending the child process).
#[derive(Clone, Default)]
pub struct CancelToken(Arc<CancelInner>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::SeqCst)
    }

    /// Cancels the token and runs its callbacks. Later calls do nothing.
    pub fn cancel(&self) {
        let callbacks = {
            let mut list = self.0.callbacks.lock().unwrap();
            if self.0.cancelled.swap(true, Ordering::SeqCst) {
                return;
            }
            std::mem::take(&mut *list)
        };
        self.0.wake.notify_all();
        for f in callbacks {
            f();
        }
    }

    /// Runs `f` when the token is cancelled, or now if it already is.
    pub fn on_cancel(&self, f: impl FnOnce() + Send + 'static) {
        {
            let mut list = self.0.callbacks.lock().unwrap();
            if !self.0.cancelled.load(Ordering::SeqCst) {
                list.push(Box::new(f));
                return;
            }
        }
        f();
    }

    /// Sleeps for `d` or until cancelled. Returns false if the token was cancelled.
    pub fn sleep(&self, d: Duration) -> bool {
        let deadline = Instant::now() + d;
        let mut guard = self.0.callbacks.lock().unwrap();
        loop {
            if self.is_cancelled() {
                return false;
            }
            let now = Instant::now();
            if now >= deadline {
                return true;
            }
            guard = self.0.wake.wait_timeout(guard, deadline - now).unwrap().0;
        }
    }

    /// A token that is cancelled with this one, and can also be cancelled on its own.
    pub fn child(&self) -> CancelToken {
        let child = CancelToken::new();
        let weak = Arc::downgrade(&child.0);
        self.on_cancel(move || {
            if let Some(inner) = weak.upgrade() {
                CancelToken(inner).cancel();
            }
        });
        child
    }
}

type UpdateFn = dyn Fn(&mut dyn FnMut(&mut MonitorStatus)) -> bool + Send + Sync;

/// Applies changes to a session's status. Returns false when the status no longer belongs
/// to this monitor (it was stopped or replaced), which tells the monitor to finish.
#[derive(Clone)]
pub struct Updater(Arc<UpdateFn>);

impl Updater {
    pub fn new(f: impl Fn(&mut dyn FnMut(&mut MonitorStatus)) -> bool + Send + Sync + 'static) -> Self {
        Updater(Arc::new(f))
    }

    pub fn apply(&self, mut f: impl FnMut(&mut MonitorStatus)) -> bool {
        (self.0)(&mut f)
    }
}

/// Called with every sample before it is published, with the machine's history key, so a
/// history already holds a sample by the time the UI sees it (monitor.go's recordSample).
pub type SampleHook = Arc<dyn Fn(&str, &MonitorSample) + Send + Sync>;

/// The queue of actions for the running monitor.
#[derive(Clone)]
pub struct ActionReceiver(Arc<Mutex<mpsc::Receiver<MonitorAction>>>);

impl ActionReceiver {
    /// Waits up to `timeout` for the next action.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<MonitorAction> {
        let rx = self.0.lock().unwrap();
        rx.recv_timeout(timeout).ok()
    }
}

/// Creates an action queue, as a session does. Useful for running a monitor directly.
pub fn action_queue(capacity: usize) -> (mpsc::SyncSender<MonitorAction>, ActionReceiver) {
    let (tx, rx) = mpsc::sync_channel(capacity);
    (tx, ActionReceiver(Arc::new(Mutex::new(rx))))
}

/// Everything a running monitor needs: its cancellation, its action queue and a way to
/// publish what it learns.
#[derive(Clone)]
pub struct RunContext {
    pub(crate) sample_ms: Arc<AtomicU64>,
    pub cancel: CancelToken,
    pub actions: ActionReceiver,
    update: Updater,
    machine: String,
    on_sample: Option<SampleHook>,
}

impl RunContext {
    pub fn new(
        cancel: CancelToken,
        actions: ActionReceiver,
        update: Updater,
        machine: &str,
        on_sample: Option<SampleHook>,
    ) -> Self {
        RunContext { sample_ms: Arc::new(AtomicU64::new(1000)), cancel, actions, update, machine: machine.to_string(), on_sample }
    }

    pub fn machine(&self) -> &str {
        &self.machine
    }

    /// Changes the status directly.
    pub fn update(&self, f: impl FnMut(&mut MonitorStatus)) -> bool {
        self.update.apply(f)
    }

    /// Publishes the hello message, which marks the monitor as connected.
    pub fn set_hello(&self, hello: MonitorHello) -> bool {
        self.update.apply(|s| {
            s.hello = Some(hello.clone());
            s.connecting = false;
        })
    }

    /// Records and publishes a sample.
    pub fn publish_sample(&self, sample: MonitorSample) -> bool {
        if let Some(hook) = &self.on_sample {
            hook(&self.machine, &sample);
        }
        let sample = Arc::new(sample);
        self.update.apply(|s| {
            s.sample = Some(sample.clone());
            s.seq += 1;
        })
    }

    /// Publishes the outcome of an action.
    pub fn add_result(&self, r: ActionResult) -> bool {
        self.update.apply(|s| s.add_result(r.clone()))
    }

    /// The next queued action, waiting up to `timeout`.
    pub fn next_action(&self, timeout: Duration) -> Option<MonitorAction> {
        self.actions.recv_timeout(timeout)
    }
}

// ---------------------------------------------------------------------------------------
// Supervision
// ---------------------------------------------------------------------------------------

/// When a silent monitor is replaced by a new connection, and how long to wait between
/// attempts.
#[derive(Debug, Clone)]
pub struct SuperviseTimings {
    /// After the hello, samples arrive about once a second.
    pub stall: Duration,
    /// Connecting, authenticating and starting the sampler.
    pub connect: Duration,
    pub retry_delays: Vec<Duration>,
    /// How often the watchdog checks.
    pub tick: Duration,
}

impl Default for SuperviseTimings {
    fn default() -> Self {
        SuperviseTimings {
            stall: Duration::from_secs(15),
            connect: Duration::from_secs(45),
            retry_delays: vec![
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(5),
                Duration::from_secs(10),
            ],
            tick: Duration::from_secs(1),
        }
    }
}

/// A monitor implementation: runs until cancelled or until it fails.
pub type Runner = Arc<dyn Fn(&RunContext) -> Result<(), RunError> + Send + Sync>;

/// Runs the monitor and, once it has connected, starts it again whenever it stalls or its
/// connection drops. Errors before the first connection, such as missing Python, are
/// returned as they are (monitor.go's superviseMonitor).
pub fn supervise(
    cancel: &CancelToken,
    run: &dyn Fn(&RunContext) -> Result<(), RunError>,
    update: &Updater,
    actions: &ActionReceiver,
    machine: &str,
    on_sample: Option<SampleHook>,
    timings: &SuperviseTimings,
) -> Result<(), RunError> {
    let base = Instant::now();
    let mut connected = false;
    let mut failures = 0usize;
    loop {
        let attempt = cancel.child();
        let last = Arc::new(AtomicU64::new(base.elapsed().as_nanos() as u64));
        let hello = Arc::new(AtomicBool::new(false));
        let stalled = Arc::new(AtomicBool::new(false));

        // Updates from an abandoned attempt, which may still be finishing a sample, are dropped.
        let attempt_update = {
            let (attempt, last, hello, update) = (attempt.clone(), last.clone(), hello.clone(), update.clone());
            Updater::new(move |f| {
                if attempt.is_cancelled() {
                    return false;
                }
                last.store(base.elapsed().as_nanos() as u64, Ordering::SeqCst);
                update.apply(|s| {
                    f(s);
                    if !s.connecting {
                        hello.store(true, Ordering::SeqCst);
                        s.reconnecting = false;
                    }
                })
            })
        };

        let watchdog = {
            let (attempt, last, hello, stalled, timings) =
                (attempt.clone(), last.clone(), hello.clone(), stalled.clone(), timings.clone());
            std::thread::Builder::new().name("monitor-watchdog".into()).spawn(move || {
                while attempt.sleep(timings.tick) {
                    let limit = if hello.load(Ordering::SeqCst) { timings.stall } else { timings.connect };
                    let quiet = base.elapsed().saturating_sub(Duration::from_nanos(last.load(Ordering::SeqCst)));
                    if quiet > limit {
                        stalled.store(true, Ordering::SeqCst);
                        attempt.cancel();
                        return;
                    }
                }
            })
        };

        let ctx = RunContext::new(attempt.clone(), actions.clone(), attempt_update, machine, on_sample.clone());
        let result = run(&ctx);
        attempt.cancel();
        if let Ok(handle) = watchdog {
            let _ = handle.join();
        }
        if cancel.is_cancelled() {
            return Err(RunError::Canceled);
        }
        if hello.load(Ordering::SeqCst) {
            connected = true;
            failures = 0;
        }
        let was_stalled = stalled.load(Ordering::SeqCst);
        if !connected {
            if was_stalled {
                return Err(RunError::Failed("The monitor did not respond in time.".into()));
            }
            return result;
        }
        if result == Err(RunError::Canceled) && !was_stalled {
            return result; // superseded by a newer monitor
        }
        if !update.apply(|s| {
            s.connecting = true;
            s.reconnecting = true;
        }) {
            return Err(RunError::Canceled);
        }
        let delay = timings.retry_delays[failures.min(timings.retry_delays.len().saturating_sub(1))];
        if !cancel.sleep(delay) {
            return Err(RunError::Canceled);
        }
        failures += 1;
    }
}

// ---------------------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------------------

/// Opens a connection to the monitor on a server: usually an SSH exec channel running
/// [`crate::backend::monitor_proto::remote_command`]. It should give up when `cancel` is
/// cancelled.
pub type RemoteConnector = Arc<dyn Fn(&CancelToken) -> Result<ProtoTransport, String> + Send + Sync>;

/// A connection to a running `remote_monitor.py`: its standard output and input, and a
/// function that closes the connection, which unblocks a stalled read.
pub struct ProtoTransport {
    pub reader: Box<dyn std::io::Read + Send>,
    pub writer: Box<dyn std::io::Write + Send>,
    pub abort: Arc<dyn Fn() + Send + Sync>,
}

/// The computer to monitor.
#[derive(Clone)]
pub struct MonitorTarget {
    /// The history key: "local", or user@host:port for a server.
    pub machine: String,
    /// Opens the connection to a server; None for this computer.
    pub connect: Option<RemoteConnector>,
    /// Called with every sample, for example to record it in the history.
    pub on_sample: Option<SampleHook>,
}

impl MonitorTarget {
    /// This computer.
    pub fn local() -> Self {
        MonitorTarget { machine: "local".into(), connect: None, on_sample: None }
    }

    /// A server reached through `connect`.
    pub fn remote(machine: &str, connect: RemoteConnector) -> Self {
        MonitorTarget { machine: machine.into(), connect: Some(connect), on_sample: None }
    }

    pub fn with_sample_hook(mut self, hook: SampleHook) -> Self {
        self.on_sample = Some(hook);
        self
    }
}

#[derive(Default)]
struct SessionShared {
    listener: Option<mpsc::SyncSender<()>>,
    status: MonitorStatus,
    generation: u64,
    cancel: Option<CancelToken>,
    writes: Option<mpsc::SyncSender<MonitorAction>>,
}

/// Monitors one computer at a time. Each computer should have its own session, so
/// selecting another one never stops the first. Dropping a session stops it.
pub struct MonitorSession {
    shared: Arc<Mutex<SessionShared>>,
    sample_ms: Arc<AtomicU64>,
    timings: SuperviseTimings,
}

impl Default for MonitorSession {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for MonitorSession {
    fn drop(&mut self) {
        self.stop();
    }
}

impl MonitorSession {
    pub fn new() -> Self {
        Self::with_timings(SuperviseTimings::default())
    }

    /// A session with other reconnect timings (for tests).
    pub fn with_timings(timings: SuperviseTimings) -> Self {
        MonitorSession {
            shared: Arc::new(Mutex::new(SessionShared::default())),
            sample_ms: Arc::new(AtomicU64::new(1000)),
            timings,
        }
    }

    /// Notify the current view once, coalescing samples while it catches up.
    pub fn changes(&self) -> mpsc::Receiver<()> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.shared.lock().unwrap().listener = Some(tx);
        rx
    }

    /// Slower display rates must still collect a reading each second for history.
    pub fn set_interval_ms(&self, ms: u64) {
        self.sample_ms.store(ms.clamp(100, 1000), Ordering::Relaxed);
    }

    /// Monitors `target`, replacing whatever the session was monitoring. Returns at once;
    /// progress shows in [`MonitorSession::status`].
    pub fn start(&self, target: MonitorTarget) {
        let runner: Runner = match target.connect.clone() {
            None => local_runner(),
            Some(connect) => Arc::new(move |ctx: &RunContext| run_remote(ctx, &connect)),
        };
        self.start_runner(&target.machine, runner, target.on_sample);
    }

    /// Runs `runner` as the monitor of `machine`, replacing whatever the session was
    /// monitoring.
    pub fn start_runner(&self, machine: &str, runner: Runner, on_sample: Option<SampleHook>) {
        let (tx, rx) = action_queue(16);
        let cancel = CancelToken::new();
        let generation = {
            let mut st = self.shared.lock().unwrap();
            if let Some(old) = st.cancel.take() {
                old.cancel();
            }
            st.generation += 1;
            st.cancel = Some(cancel.clone());
            st.writes = Some(tx);
            st.status = MonitorStatus {
                running: true,
                connecting: true,
                machine: machine.to_string(),
                ..Default::default()
            };
            st.generation
        };
        let shared = self.shared.clone();
        let timings = self.timings.clone();
        let interval = self.sample_ms.clone();
        let machine = machine.to_string();
        let spawned = std::thread::Builder::new().name("monitor-session".into()).spawn(move || {
            let update = {
                let shared = shared.clone();
                Updater::new(move |f| {
                    let mut st = shared.lock().unwrap();
                    if st.generation != generation {
                        return false;
                    }
                    f(&mut st.status);
                    if let Some(tx) = &st.listener {
                        let _ = tx.try_send(());
                    }
                    true
                })
            };
            let run = |ctx: &RunContext| {
                let mut ctx = ctx.clone();
                ctx.sample_ms = interval.clone();
                runner(&ctx)
            };
            let result = supervise(&cancel, &run, &update, &rx, &machine, on_sample, &timings);
            cancel.cancel();
            let mut st = shared.lock().unwrap();
            if st.generation != generation {
                return;
            }
            st.cancel = None;
            st.writes = None;
            st.status.running = false;
            st.status.connecting = false;
            st.status.reconnecting = false;
            if let Err(RunError::Failed(message)) = result {
                st.status.error = Some(message);
            }
            st.listener = None;
        });
        if let Err(e) = spawned {
            let mut st = self.shared.lock().unwrap();
            st.status.running = false;
            st.status.connecting = false;
            st.status.error = Some(format!("Could not start the monitor: {e}"));
            st.listener = None;
        }
    }

    /// Ends the monitoring.
    pub fn stop(&self) {
        let mut st = self.shared.lock().unwrap();
        if let Some(cancel) = st.cancel.take() {
            cancel.cancel();
        }
        st.generation += 1;
        st.writes = None;
        st.status.running = false;
        st.listener = None;
        st.status.connecting = false;
        st.status.reconnecting = false;
    }

    /// The latest the session knows.
    pub fn status(&self) -> MonitorStatus {
        self.shared.lock().unwrap().status.clone()
    }

    /// Queues a request for the monitored computer. Its outcome arrives later as a result
    /// with the same ID in the status.
    pub fn action(&self, a: MonitorAction) -> Result<(), String> {
        validate_action(&a)?;
        let st = self.shared.lock().unwrap();
        let Some(writes) = st.writes.as_ref().filter(|_| !st.status.connecting) else {
            return Err("The monitor is not connected.".into());
        };
        match writes.try_send(a) {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Full(_)) => {
                Err("The server is still handling earlier requests. Try again shortly.".into())
            }
            Err(mpsc::TrySendError::Disconnected(_)) => Err("The monitor is not connected.".into()),
        }
    }
}

/// Runs the monitor on a server through `connect` (monitor.go's runMonitor).
fn run_remote(ctx: &RunContext, connect: &RemoteConnector) -> Result<(), RunError> {
    let transport = connect(&ctx.cancel).map_err(RunError::Failed)?;
    let abort = transport.abort.clone();
    {
        let abort = abort.clone();
        ctx.cancel.on_cancel(move || abort());
    }
    let result = crate::backend::monitor_proto::run_protocol(
        transport.reader,
        transport.writer,
        abort.clone(),
        "the server",
        ctx,
        &crate::backend::monitor_proto::ProtocolOptions::default(),
    );
    abort();
    result
}

/// The monitor of this computer on this platform.
pub fn local_runner() -> Runner {
    #[cfg(windows)]
    {
        Arc::new(crate::backend::monitor_windows::run_local)
    }
    #[cfg(target_os = "linux")]
    {
        Arc::new(crate::backend::monitor_linux::run_local)
    }
    #[cfg(target_os = "macos")]
    {
        Arc::new(crate::backend::monitor_macos::run_local)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        Arc::new(|_: &RunContext| Err(RunError::Failed("Monitoring this computer is not available on this system.".into())))
    }
}

// ---------------------------------------------------------------------------------------
// Native local monitors (Windows and macOS)
// ---------------------------------------------------------------------------------------

/// Carries out one action and returns its outcome message.
pub(crate) type ActionHandler = Box<dyn FnMut(&MonitorAction) -> Result<String, String> + Send>;

/// A sampler of this computer that runs in-process.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub(crate) trait NativeSampler {
    fn hello(&self) -> MonitorHello;
    fn sample(&mut self) -> MonitorSample;
    /// Periodic sample called by `run_native`. Samplers may skip expensive sub-queries
    /// (such as full process enumeration) between slower cadences when running at high
    /// refresh rates.
    fn sample_periodic(&mut self) -> MonitorSample {
        self.sample()
    }
    fn handler(&self) -> ActionHandler;
}

/// How long the samplers measure before their first sample. It is shorter than the usual
/// second so the view shows figures almost as soon as it opens.
pub const FIRST_SAMPLE_DELAY: Duration = Duration::from_millis(250);

/// Runs a native sampler: hello, then samples on the visible chart's schedule, with actions carried
/// out beside the sampling (monitor.go's runLocalMonitor on Windows and macOS).
#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn run_native<S: NativeSampler>(ctx: &RunContext, mut sampler: S) -> Result<(), RunError> {
    let mut hello = sampler.hello();
    if hello.host.is_empty() {
        hello.host = sysinfo::System::host_name().unwrap_or_default();
    }
    if !ctx.set_hello(hello) {
        return Err(RunError::Canceled);
    }
    let actions = {
        let ctx = ctx.clone();
        let mut handle = sampler.handler();
        std::thread::Builder::new().name("monitor-actions".into()).spawn(move || {
            while !ctx.cancel.is_cancelled() {
                if let Some(a) = ctx.next_action(Duration::from_millis(500)) {
                    let id = a.id;
                    let outcome = handle(&a);
                    drop(a); // the password goes with it
                    ctx.add_result(ActionResult::from_outcome(id, outcome));
                }
            }
        })
    };
    let result = (|| {
        sampler.sample(); // the first sample only sets the starting counters
        let interval = || Duration::from_millis(ctx.sample_ms.load(Ordering::Relaxed));
        if !ctx.cancel.sleep(FIRST_SAMPLE_DELAY.min(interval())) {
            return Err(RunError::Canceled);
        }
        let mut next = Instant::now();
        loop {
            if !ctx.publish_sample(sampler.sample_periodic()) {
                return Err(RunError::Canceled);
            }
            next += interval();
            let now = Instant::now();
            if next < now {
                next = now + interval();
            }
            if !ctx.cancel.sleep(next - now) {
                return Err(RunError::Canceled);
            }
        }
    })();
    ctx.cancel.cancel();
    if let Ok(handle) = actions {
        let _ = handle.join();
    }
    result
}

// ---------------------------------------------------------------------------------------
// macOS GPU statistics (parsed here so the parser is tested on every platform)
// ---------------------------------------------------------------------------------------

/// Digits after each occurrence of `key`, the first occurrence that has any.
fn number_after<'a>(block: &'a str, key: &str) -> Option<&'a str> {
    let mut rest = block;
    while let Some(i) = rest.find(key) {
        let after = &rest[i + key.len()..];
        let n = after.bytes().take_while(|b| b.is_ascii_digit()).count();
        if n > 0 {
            return Some(&after[..n]);
        }
        rest = after;
    }
    None
}

/// `"model" = <"Name">` or `"model" = "Name"`.
fn ioreg_model(block: &str) -> Option<&str> {
    let key = "\"model\" = ";
    let mut rest = block;
    while let Some(i) = rest.find(key) {
        let after = &rest[i + key.len()..];
        let after = after.strip_prefix('<').unwrap_or(after);
        if let Some(body) = after.strip_prefix('"') {
            if let Some(end) = body.find('"') {
                if end > 0 {
                    return Some(&body[..end]);
                }
            }
        }
        rest = &rest[i + key.len()..];
    }
    None
}

/// Turns `ioreg -r -d 1 -w 0 -c IOAccelerator` output into GPU entries (gpu_ioreg.go).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn parse_ioreg_gpus(text: &str, cpu_model: &str) -> (Vec<GpuSample>, String) {
    // Blocks start at lines beginning with "+-o Class".
    let mut starts = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if let Some(rest) = line.strip_prefix("+-o ") {
            let class: String = rest.chars().take_while(|c| !c.is_whitespace()).collect();
            if !class.is_empty() {
                starts.push((offset, class));
            }
        }
        offset += line.len();
    }
    let mut gpus = Vec::new();
    for (i, (start, class)) in starts.iter().enumerate() {
        let end = starts.get(i + 1).map(|s| s.0).unwrap_or(text.len());
        let block = &text[*start..end];
        let Some(util) = number_after(block, "\"Device Utilization %\"=") else {
            continue;
        };
        let (mut vendor, mut name) = (String::new(), class.clone());
        if class.starts_with("AGX") {
            vendor = "Apple".into();
            name = format!("{cpu_model} GPU").trim().to_string();
            if let Some(cores) = number_after(block, "\"gpu-core-count\" = ") {
                name += &format!(" ({cores} cores)");
            }
        } else if class.contains("AMD") {
            vendor = "AMD".into();
        } else if class.contains("Intel") {
            vendor = "Intel".into();
        } else if class.contains("NVDA") || class.contains("GeForce") {
            vendor = "NVIDIA".into();
        }
        if let Some(model) = ioreg_model(block) {
            name = model.to_string();
        }
        let mem = number_after(block, "\"vramUsedBytes\"=")
            .or_else(|| number_after(block, "\"In use system memory\"="))
            .and_then(|m| m.parse::<f64>().ok());
        gpus.push(GpuSample::new(&vendor, &name, util.parse::<f64>().ok(), mem, None, None, None));
    }
    if gpus.is_empty() {
        return (gpus, "No GPU statistics found.".into());
    }
    (gpus, String::new())
}

// ---------------------------------------------------------------------------------------
// The synchronous API the UI calls today
// ---------------------------------------------------------------------------------------

/// Samples this computer on the caller's thread: call [`LocalSampler::sample`] about once
/// a second. On Windows and macOS it samples in-process; on Linux it reads samples from a
/// local `remote_monitor.py` (falling back to a basic sysinfo sampler without Python 3).
pub struct LocalSampler {
    inner: LocalInner,
}

enum LocalInner {
    #[cfg(windows)]
    Native(Box<crate::backend::monitor_windows::WindowsSampler>),
    #[cfg(target_os = "macos")]
    Native(Box<crate::backend::monitor_macos::MacSampler>),
    #[cfg(target_os = "linux")]
    Script { session: MonitorSession, last_seq: u64 },
    #[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
    Sysinfo(Box<SysinfoSampler>),
}

impl Default for LocalSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalSampler {
    pub fn new() -> Self {
        #[cfg(windows)]
        let inner = LocalInner::Native(Box::new(crate::backend::monitor_windows::WindowsSampler::new()));
        #[cfg(target_os = "macos")]
        let inner = LocalInner::Native(Box::new(crate::backend::monitor_macos::MacSampler::new()));
        #[cfg(target_os = "linux")]
        let inner = {
            let session = MonitorSession::new();
            session.start(MonitorTarget::local());
            LocalInner::Script { session, last_seq: 0 }
        };
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        let inner = LocalInner::Sysinfo(Box::new(SysinfoSampler::new()));
        #[allow(unused_mut)]
        let mut s = LocalSampler { inner };
        #[cfg(any(windows, target_os = "macos"))]
        if let LocalInner::Native(n) = &mut s.inner {
            n.sample(); // sets the starting counters
        }
        s
    }

    /// What this computer says about itself, once known.
    pub fn hello(&self) -> Option<MonitorHello> {
        match &self.inner {
            #[cfg(any(windows, target_os = "macos"))]
            LocalInner::Native(n) => Some(n.hello()),
            #[cfg(target_os = "linux")]
            LocalInner::Script { session, .. } => session.status().hello,
            LocalInner::Sysinfo(_) => None,
        }
    }

    /// The next sample. On Linux this waits (up to a few seconds) for the script's next one.
    pub fn sample(&mut self) -> MonitorSample {
        match &mut self.inner {
            #[cfg(any(windows, target_os = "macos"))]
            LocalInner::Native(n) => {
                let hello = n.hello();
                let mut s = n.sample();
                if s.host_name.is_empty() {
                    s.host_name = if hello.host.is_empty() {
                        sysinfo::System::host_name().unwrap_or_default()
                    } else {
                        hello.host
                    };
                }
                s
            }
            #[cfg(target_os = "linux")]
            LocalInner::Script { session, last_seq } => {
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    let st = session.status();
                    if let Some(sample) = st.sample.as_ref().filter(|_| st.seq > *last_seq) {
                        *last_seq = st.seq;
                        return (**sample).clone();
                    }
                    if !st.running {
                        break; // no Python 3 or no /proc
                    }
                    if Instant::now() >= deadline {
                        return st.sample.map(|s| (*s).clone()).unwrap_or_default();
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                // Fall back for good.
                let mut fallback = SysinfoSampler::new();
                let sample = fallback.sample();
                self.inner = LocalInner::Sysinfo(Box::new(fallback));
                sample
            }
            LocalInner::Sysinfo(s) => s.sample(),
        }
    }
}

/// Ends process `pid` on this computer, without the start-time check (the process's
/// current start time is looked up first). Prefer [`end_local_process_checked`] with the
/// sample's `start_time`, which refuses a PID that was reused.
pub fn end_local_process(pid: u32, force: bool) -> Result<(), String> {
    let Some(start) = local_process_start(pid) else {
        return Err(format!("Process {pid} is no longer running."));
    };
    end_local_process_checked(pid, start, force, None).map(|_| ())
}

/// Ends process `pid` on this computer if it still has start time `start`, as the
/// monitor's End (`force` false: asks it to close) and Force end (`force` true) do.
/// `password` is the sudo or administrator password for another user's process on Linux
/// and macOS; it is used once and not kept. Returns the message to show.
pub fn end_local_process_checked(pid: u32, start: u64, force: bool, password: Option<String>) -> Result<String, String> {
    let action = MonitorAction::end_process(0, pid, start, force, password);
    validate_action(&action)?;
    #[cfg(windows)]
    {
        crate::backend::monitor_windows::end_process(&action)
    }
    #[cfg(target_os = "linux")]
    {
        crate::backend::monitor_linux::end_process(&action)
    }
    #[cfg(target_os = "macos")]
    {
        crate::backend::monitor_macos::end_process(&action)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = action;
        Err("Monitoring this computer is not available on this system.".into())
    }
}

/// Frees this computer's cache: clears the standby list on Windows (needs administrator),
/// runs purge on macOS and drops the page cache on Linux (both need root or sudo, with
/// `password` when sudo asks for one). Returns the message to show.
pub fn free_local_cache(password: Option<String>) -> Result<String, String> {
    let action = MonitorAction::drop_caches(0, password);
    #[cfg(windows)]
    {
        crate::backend::monitor_windows::purge_standby(&action)
    }
    #[cfg(target_os = "linux")]
    {
        crate::backend::monitor_linux::drop_caches(&action)
    }
    #[cfg(target_os = "macos")]
    {
        crate::backend::monitor_macos::purge(&action)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = action;
        Err("Monitoring this computer is not available on this system.".into())
    }
}

/// The start time token of a process on this computer, as samples report it.
pub fn local_process_start(pid: u32) -> Option<u64> {
    #[cfg(windows)]
    {
        crate::backend::monitor_windows::process_start(pid)
    }
    #[cfg(target_os = "linux")]
    {
        crate::backend::monitor_linux::process_start(pid)
    }
    #[cfg(target_os = "macos")]
    {
        crate::backend::monitor_macos::process_start(pid)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

// ---------------------------------------------------------------------------------------
// Fallback sampler (sysinfo)
// ---------------------------------------------------------------------------------------

/// A basic sampler for systems without a native one, and for Linux without Python 3.
/// Process start times are seconds since 1970, which the native end-process checks do
/// not understand; ending processes from these samples uses [`end_local_process`].
pub struct SysinfoSampler {
    sys: sysinfo::System,
    networks: sysinfo::Networks,
    users: sysinfo::Users,
    host_name: String,
    os_name: String,
    cpu_brand: String,
    last_tick: Instant,
}

impl Default for SysinfoSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl SysinfoSampler {
    pub fn new() -> Self {
        use sysinfo::System;
        let mut sys = System::new();
        sys.refresh_cpu_all();
        let host_name = System::host_name().unwrap_or_else(|| "This PC".into());
        let os_name = System::long_os_version().unwrap_or_else(|| host_name.clone());
        let cpu_brand = sys.cpus().first().map(|c| c.brand().trim().to_string()).unwrap_or_else(|| "CPU".into());
        SysinfoSampler {
            sys,
            networks: sysinfo::Networks::new_with_refreshed_list(),
            users: sysinfo::Users::new_with_refreshed_list(),
            host_name,
            os_name,
            cpu_brand,
            last_tick: Instant::now(),
        }
    }

    pub fn sample(&mut self) -> MonitorSample {
        use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
        let now = Instant::now();
        let dt = now.duration_since(self.last_tick).as_secs_f64().max(0.1);
        self.last_tick = now;
        self.sys.refresh_cpu_all();
        self.sys.refresh_memory();
        self.sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .with_cpu()
                .with_memory()
                .with_user(UpdateKind::OnlyIfNotSet)
                .with_exe(UpdateKind::OnlyIfNotSet),
        );
        self.networks.refresh(true);

        let per_core: Vec<f32> = self.sys.cpus().iter().map(|c| c.cpu_usage()).collect();
        let cpu_pct = self.sys.global_cpu_usage();
        let cores = per_core.len().max(1) as f32;
        let mem_total = self.sys.total_memory();
        let mem_available = self.sys.available_memory();
        let me = std::process::id();

        let mut interfaces: Vec<NetIfaceSample> = self
            .networks
            .list()
            .iter()
            .filter(|(name, _)| name.as_str() != "lo")
            .map(|(name, d)| NetIfaceSample {
                name: name.clone(),
                rx_bps: d.received() as f64 / dt,
                tx_bps: d.transmitted() as f64 / dt,
                total_rx: d.total_received(),
                total_tx: d.total_transmitted(),
            })
            .collect();
        interfaces.sort_by(|a, b| a.name.cmp(&b.name));

        let my_uid = self.sys.process(sysinfo::Pid::from_u32(me)).and_then(|p| p.user_id().cloned());
        let processes: Vec<ProcessSample> = self
            .sys
            .processes()
            .iter()
            .map(|(pid, p)| {
                let user = p
                    .user_id()
                    .map(|u| self.users.get_user_by_id(u).map(|u| u.name().to_string()).unwrap_or_else(|| u.to_string()))
                    .unwrap_or_default();
                ProcessSample {
                    io_bps: None,
                    pid: pid.as_u32(),
                    name: p.name().to_string_lossy().to_string(),
                    user,
                    cpu_pct: (p.cpu_usage() / cores).clamp(0.0, 100.0),
                    mem_bytes: p.memory(),
                    start_time: p.start_time(),
                    ppid: p.parent().map(|p| p.as_u32()).unwrap_or(0),
                    own: my_uid.is_some() && p.user_id() == my_uid.as_ref(),
                    mem_pct: if mem_total > 0 { (100.0 * p.memory() as f64 / mem_total as f64) as f32 } else { 0.0 },
                    kernel: false,
                    protected: pid.as_u32() <= 1 || pid.as_u32() == me,
                    cmd: p.exe().map(|e| e.display().to_string()).unwrap_or_default(),
                }
            })
            .collect();

        let mut s = MonitorSample {
            timestamp_ms: chrono::Utc::now().timestamp_millis(),
            host_name: self.host_name.clone(),
            os_name: self.os_name.clone(),
            uptime_secs: System::uptime(),
            cpu_brand: self.cpu_brand.clone(),
            cpu_pct,
            per_core,
            mem_total,
            mem_used: mem_total.saturating_sub(mem_available),
            mem_available,
            mem_free: self.sys.free_memory(),
            swap_total: self.sys.total_swap(),
            swap_used: self.sys.used_swap(),
            interfaces,
            total_process_count: processes.len(),
            processes,
            processes_complete: true,
            gpu_note: "GPU statistics are not available on this system.".into(),
            ..Default::default()
        };
        let load = System::load_average();
        if load.one > 0.0 || load.five > 0.0 {
            s.load_avg = vec![load.one, load.five, load.fifteen];
        }
        sum_network(&mut s);
        s
    }
}

// ---------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn kill(pid: i64, start: i64, signal: &str) -> MonitorAction {
        MonitorAction { kind: "kill".into(), pid, start, signal: signal.into(), ..Default::default() }
    }

    #[test]
    fn validate_monitor_action() {
        let valid = [
            kill(1234, 99, "TERM"),
            MonitorAction { password: "secret".into(), ..kill(1234, 99, "KILL") },
            MonitorAction { kind: "dropcaches".into(), ..Default::default() },
        ];
        for a in &valid {
            assert!(validate_action(a).is_ok(), "{a:?} rejected");
        }
        let invalid = [
            kill(1, 0, "TERM"),
            kill(0, 0, "TERM"),
            kill(1234, 0, "HUP"),
            kill(1234, -1, "TERM"),
            MonitorAction { kind: "dropcaches".into(), pid: 1234, ..Default::default() },
            MonitorAction { kind: "reboot".into(), ..Default::default() },
            MonitorAction { kind: "dropcaches".into(), password: "x".repeat(2000), ..Default::default() },
        ];
        for a in &invalid {
            assert!(validate_action(a).is_err(), "{a:?} accepted");
        }
    }

    #[test]
    fn action_json_matches_go() {
        let a = MonitorAction::end_process(7, 1234, 99, true, Some("pw".into()));
        assert_eq!(
            serde_json::to_string(&a).unwrap(),
            r#"{"id":7,"type":"kill","pid":1234,"start":99,"signal":"KILL","password":"pw"}"#
        );
        let d = MonitorAction::drop_caches(3, None);
        assert_eq!(serde_json::to_string(&d).unwrap(), r#"{"id":3,"type":"dropcaches"}"#);
        assert!(!format!("{a:?}").contains("pw\""), "Debug must not show the password");
    }

    #[test]
    #[ignore = "measures the host's live hardware counters"]
    fn measure_fast_local_sampling() {
        let session = MonitorSession::new();
        session.set_interval_ms(100);
        let changes = session.changes();
        session.start(MonitorTarget::local());
        let read = || {
            loop {
                changes.recv_timeout(Duration::from_secs(10)).expect("monitor stopped or timed out");
                let status = session.status();
                if status.sample.is_some() {
                    return (status.seq, Instant::now());
                }
            }
        };
        let (start_seq, start) = read();
        let average_ms = loop {
            let (seq, now) = read();
            if seq >= start_seq + 20 {
                break now.duration_since(start).as_secs_f64() * 1000.0 / (seq - start_seq) as f64;
            }
        };
        session.stop();
        eprintln!("Local monitor averaged {average_ms:.1} ms between readings at the 100 ms setting");
        assert!((80.0..150.0).contains(&average_ms));
    }

    #[test]
    fn action_needs_connection() {
        let s = MonitorSession::new();
        s.stop();
        assert!(s.action(MonitorAction::drop_caches(1, None)).is_err());
    }

    fn wait_for(what: &str, mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn fake_runner(label: &'static str) -> Runner {
        Arc::new(move |ctx: &RunContext| {
            ctx.update(|s| {
                s.connecting = false;
                s.hello = Some(MonitorHello { host: label.into(), ..Default::default() });
                s.sample = Some(Arc::new(MonitorSample::default()));
                s.seq = 1;
            });
            while !ctx.cancel.is_cancelled() {
                if let Some(a) = ctx.next_action(Duration::from_millis(10)) {
                    ctx.add_result(ActionResult { id: Some(a.id), ok: true, message: label.into() });
                }
            }
            Err(RunError::Canceled)
        })
    }

    /// Two sessions, one for this computer and one for a server, never disturb each other.
    #[test]
    fn sessions_run_independently() {
        let local = MonitorSession::new();
        let remote = MonitorSession::new();
        local.start_runner("local", fake_runner("local"), None);
        remote.start_runner("root@server:22", fake_runner("remote"), None);
        wait_for("both monitors", || {
            let (l, r) = (local.status(), remote.status());
            l.running && r.running && !l.connecting && !r.connecting && l.seq == 1 && r.seq == 1
        });
        assert_eq!(local.status().machine, "local");
        assert_eq!(remote.status().machine, "root@server:22");

        local.action(MonitorAction::drop_caches(11, None)).unwrap();
        wait_for("the local action", || local.status().result(11).is_some());
        assert!(remote.status().result(11).is_none(), "a local action reached the SSH monitor");
        local.stop();
        assert!(!local.status().running && remote.status().running);
        assert!(local.action(MonitorAction::drop_caches(12, None)).is_err());
        remote.action(MonitorAction::drop_caches(21, None)).unwrap();
        wait_for("the SSH action", || remote.status().result(21).is_some());
        assert_eq!(remote.status().result(21).unwrap().message, "remote");
    }

    #[test]
    fn results_are_capped() {
        let mut s = MonitorStatus::default();
        for i in 0..30 {
            s.add_result(ActionResult { id: Some(i), ok: true, message: String::new() });
        }
        assert_eq!(s.results.len(), MAX_MONITOR_RESULTS);
        assert_eq!(s.results[0].id, Some(10));
    }

    fn fast_timings() -> SuperviseTimings {
        SuperviseTimings {
            stall: Duration::from_millis(1500),
            connect: Duration::from_secs(2),
            retry_delays: vec![Duration::from_millis(10)],
            tick: Duration::from_millis(100),
        }
    }

    fn status_updater(status: Arc<Mutex<MonitorStatus>>) -> Updater {
        Updater::new(move |f| {
            f(&mut status.lock().unwrap());
            true
        })
    }

    #[test]
    fn supervise_reconnects_after_stall() {
        let status = Arc::new(Mutex::new(MonitorStatus { running: true, connecting: true, ..Default::default() }));
        let update = status_updater(status.clone());
        let attempts = Arc::new(AtomicU64::new(0));
        let saw_reconnecting = Arc::new(AtomicBool::new(false));
        let cancel = CancelToken::new();
        let (_tx, rx) = action_queue(1);
        let run = {
            let (status, attempts, saw, cancel) = (status.clone(), attempts.clone(), saw_reconnecting.clone(), cancel.clone());
            move |ctx: &RunContext| {
                let n = attempts.fetch_add(1, Ordering::SeqCst) + 1;
                if status.lock().unwrap().reconnecting {
                    saw.store(true, Ordering::SeqCst);
                }
                ctx.update(|s| s.connecting = false);
                if n == 1 {
                    // A stalled connection: no samples, no error.
                    while ctx.cancel.sleep(Duration::from_millis(10)) {}
                    return Err(RunError::Canceled);
                }
                ctx.update(|s| s.seq += 1);
                cancel.cancel();
                Err(RunError::Canceled)
            }
        };
        let result = supervise(&cancel, &run, &update, &rx, "local", None, &fast_timings());
        assert_eq!(result, Err(RunError::Canceled));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert!(saw_reconnecting.load(Ordering::SeqCst));
        let s = status.lock().unwrap();
        assert!(!s.reconnecting && s.seq == 1, "status after reconnect: {s:?}");
    }

    #[test]
    fn supervise_returns_errors_before_connecting() {
        let update = status_updater(Arc::new(Mutex::new(MonitorStatus::default())));
        let attempts = AtomicU64::new(0);
        let (_tx, rx) = action_queue(1);
        let run = |_: &RunContext| {
            attempts.fetch_add(1, Ordering::SeqCst);
            Err(RunError::Failed("no python".into()))
        };
        let result = supervise(&CancelToken::new(), &run, &update, &rx, "local", None, &fast_timings());
        assert_eq!(result, Err(RunError::Failed("no python".into())));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn supervise_reconnects_after_drop() {
        let update = status_updater(Arc::new(Mutex::new(MonitorStatus::default())));
        let attempts = AtomicU64::new(0);
        let cancel = CancelToken::new();
        let (_tx, rx) = action_queue(1);
        let run = |ctx: &RunContext| {
            let n = attempts.fetch_add(1, Ordering::SeqCst) + 1;
            ctx.update(|s| s.connecting = false);
            if n < 3 {
                return Err(RunError::Failed("The monitor stopped unexpectedly: EOF".into()));
            }
            cancel.cancel();
            Err(RunError::Canceled)
        };
        let _ = supervise(&cancel, &run, &update, &rx, "local", None, &fast_timings());
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn supervise_reports_a_monitor_that_never_answers() {
        let update = status_updater(Arc::new(Mutex::new(MonitorStatus::default())));
        let (_tx, rx) = action_queue(1);
        let timings = SuperviseTimings { connect: Duration::from_millis(300), ..fast_timings() };
        let run = |ctx: &RunContext| {
            while ctx.cancel.sleep(Duration::from_millis(10)) {}
            Err(RunError::Canceled)
        };
        let result = supervise(&CancelToken::new(), &run, &update, &rx, "local", None, &timings);
        assert_eq!(result, Err(RunError::Failed("The monitor did not respond in time.".into())));
    }

    #[test]
    fn cancel_token_runs_callbacks_and_children() {
        let parent = CancelToken::new();
        let child = parent.child();
        let ran = Arc::new(AtomicBool::new(false));
        let r = ran.clone();
        child.on_cancel(move || r.store(true, Ordering::SeqCst));
        assert!(!child.is_cancelled());
        parent.cancel();
        assert!(child.is_cancelled() && ran.load(Ordering::SeqCst));
        assert!(!child.sleep(Duration::from_secs(5)));
    }

    // Shortened from ioreg -r -d 1 -w 0 -c IOAccelerator on an Apple Silicon Mac and an
    // Intel Mac with an AMD GPU (gpu_ioreg_test.go).
    const IOREG_SAMPLE: &str = r#"+-o AGXAcceleratorG13G  <class AGXAcceleratorG13G, id 0x1000004c7, registered, matched, active, busy 0 (0 ms), retain 46>
    {
      "IOClass" = "AGXAcceleratorG13G"
      "gpu-core-count" = 8
      "PerformanceStatistics" = {"In use system memory (driver)"=0,"Alloc system memory"=1217314816,"Tiler Utilization %"=6,"recoveryCount"=0,"In use system memory"=411123712,"Renderer Utilization %"=11,"Device Utilization %"=12}
    }

+-o AMDRadeonX5000_AMDNavi10GraphicsAccelerator  <class AMDRadeonX5000_AMDNavi10GraphicsAccelerator, id 0x10000035a, registered, matched, active, busy 0 (0 ms), retain 58>
    {
      "model" = <"AMD Radeon Pro 5500M">
      "PerformanceStatistics" = {"Device Utilization %"=3,"vramUsedBytes"=1073741824,"vramFreeBytes"=3221225472}
    }

+-o IntelAccelerator  <class IntelAccelerator, id 0x100000361, registered, matched, active, busy 0 (0 ms), retain 20>
    {
      "IOClass" = "IntelAccelerator"
    }
"#;

    #[test]
    fn parse_ioreg() {
        let (gpus, note) = parse_ioreg_gpus(IOREG_SAMPLE, "Apple M1");
        assert_eq!(note, "");
        assert_eq!(gpus.len(), 2, "{gpus:?}");
        let (apple, amd) = (&gpus[0], &gpus[1]);
        assert_eq!(apple.name, "Apple M1 GPU (8 cores)");
        assert_eq!(apple.vendor, "Apple");
        assert_eq!(apple.util, Some(12.0));
        assert_eq!(apple.mem_used_bytes, Some(411123712));
        assert_eq!(amd.name, "AMD Radeon Pro 5500M");
        assert_eq!(amd.vendor, "AMD");
        assert_eq!(amd.util, Some(3.0));
        assert_eq!(amd.mem_used_bytes, Some(1073741824));
        assert!(!parse_ioreg_gpus("", "Apple M1").1.is_empty(), "no note when nothing was found");
    }

    #[test]
    fn rounding_matches_go() {
        assert_eq!(round1(12.34), 12.3);
        assert_eq!(round1(12.35), 12.4);
        assert_eq!(round2(1.005 + 1e-9), 1.01);
    }
}
