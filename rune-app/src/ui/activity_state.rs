//! State and logic of the Activity tab, a port of the original's `ui/monitor.js`.
//!
//! Each machine (this computer and the SSH server) has its own [`MonitorView`] inside its
//! [`MachineWorkspace`]: a [`MonitorSession`] that samples on its own threads, a poller thread
//! that wakes the UI when the session's status changes, the connection text, the notice bar and
//! the actions waiting for an answer. The session records every sample in the history through
//! its sample hook. Switching machines never stops the other one's monitor.
//!
//! The SSH server's monitor runs on the server's shared SSH session (`server_state`, through
//! `RemoteMachine::start_monitor`) and is shown with [`AppState::attach_monitor_session`];
//! other code can start its own with [`AppState::start_monitor_target`] (a target to start,
//! the history hook is added).

use crate::backend::history::HistoryStore;
use crate::backend::monitor::{
    MonitorAction, MonitorHello, MonitorSample, MonitorSession, MonitorStatus, MonitorTarget, ProcessSample,
    SampleHook, gpu_average,
};
use crate::format::format_bytes;
use crate::ui::activity_layout::{self, DashState, Rect};
use crate::ui::state::{AppState, MachineTab, MachineWorkspace, ProcSortCol, ViewTab};
use rune::TextEdit;
use std::cell::{Ref, RefCell};
use std::cmp::Ordering as CmpOrdering;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Minimum interval between updates of the Activity Processes section, so rows
/// stay readable and clickable even when Activity refreshes at 0.1 s.
pub(super) const PROCESS_MIN_REFRESH_MS: u64 = 2_000;

/// Accumulates per-process CPU readings between slower Processes table updates
/// so fast sampling rates (e.g. 0.1 s) report the window average instead of
/// single-tick quantization spikes.
#[derive(Default)]
struct ProcessWindow {
    last_timestamp_ms: Option<i64>,
    samples: usize,
    total_weight: f64,
    timed: Option<bool>,
    cpu_weighted: HashMap<(u32, u64), f64>,
    latest: Option<Arc<MonitorSample>>,
}

impl ProcessWindow {
    fn clear_all(&mut self) {
        self.last_timestamp_ms = None;
        self.clear_window();
    }

    fn clear_window(&mut self) {
        self.samples = 0;
        self.total_weight = 0.0;
        self.timed = None;
        self.cpu_weighted.clear();
        self.latest = None;
    }

    fn has_pending(&self) -> bool {
        self.samples > 0
    }

    fn note_timestamp(&mut self, timestamp_ms: i64) {
        if timestamp_ms > 0 {
            self.last_timestamp_ms = Some(timestamp_ms);
        }
    }

    fn push(&mut self, sample: &Arc<MonitorSample>) {
        let ts = sample.timestamp_ms;
        let dt = self.last_timestamp_ms.and_then(|prev| {
            (prev > 0 && ts > prev && ts - prev <= 15_000).then_some((ts - prev) as f64)
        });
        if let Some(prev) = self.last_timestamp_ms
            && prev > 0
            && ts > 0
            && (ts <= prev || ts - prev > 15_000)
        {
            self.clear_window();
        }
        let weight = match (self.timed, dt) {
            (Some(false), Some(dt)) if self.samples == 1 => {
                self.total_weight *= dt;
                for sum in self.cpu_weighted.values_mut() {
                    *sum *= dt;
                }
                self.timed = Some(true);
                dt
            }
            (Some(true), None) => {
                self.clear_window();
                self.timed = Some(false);
                1.0
            }
            (_, Some(dt)) => {
                self.timed = Some(true);
                dt
            }
            (_, None) => {
                self.timed = Some(false);
                1.0
            }
        };
        self.samples += 1;
        self.total_weight += weight;
        for p in &sample.processes {
            let cpu = if p.cpu_pct.is_finite() { (p.cpu_pct as f64).max(0.0) } else { 0.0 };
            *self.cpu_weighted.entry((p.pid, p.start_time)).or_insert(0.0) += cpu * weight;
        }
        self.note_timestamp(ts);
        self.latest = Some(Arc::clone(sample));
    }

    fn take_averaged(&mut self) -> Option<Arc<MonitorSample>> {
        let latest = self.latest.take()?;
        let result = if self.samples <= 1 || self.total_weight <= 0.0 {
            latest
        } else {
            let mut averaged = (*latest).clone();
            let denom = self.total_weight;
            for p in &mut averaged.processes {
                let sum = self.cpu_weighted.get(&(p.pid, p.start_time)).copied().unwrap_or(0.0);
                let avg = (sum / denom).max(0.0);
                p.cpu_pct = ((avg * 100.0).round() / 100.0) as f32;
            }
            Arc::new(averaged)
        };
        self.clear_window();
        Some(result)
    }
}

/// What the notice bar under the Activity header says, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    Ok,
    Error,
    Busy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
    pub kind: NoticeKind,
}

/// One machine's monitor, as the original's `monitorSessions[t]`.
#[derive(Default)]
pub struct MonitorView {
    pub session: Option<Arc<MonitorSession>>,
    /// The name in the header (the host, or "This computer").
    pub who: String,
    /// The line under the name: "Connecting…", "Monitoring stopped. The last values are shown." …
    pub sub: String,
    /// The history key the session reported ("local", or user@host:port).
    pub machine: String,
    pub hello: Option<MonitorHello>,
    pub last_seq: u64,
    last_display: Option<std::time::Instant>,
    /// Changes whenever a displayed sample or chart is replaced, including demo samples.
    pub(super) display_revision: u64,
    pending_ring: Option<(crate::backend::monitor::MonitorHistoryRing, Arc<MonitorSample>)>,
    /// Sample shown by the Activity Processes section, updated on a slower cadence
    /// than fast Activity chart refreshes so rows stay readable and clickable.
    pub(super) process_sample: Option<Arc<MonitorSample>>,
    last_process_display: Option<std::time::Instant>,
    pub(super) process_display_revision: u64,
    process_window: ProcessWindow,
    pub reconnecting: bool,
    /// Actions sent and not yet answered: (id, label).
    pub pending: Vec<(i64, String)>,
    pub notice: Option<Notice>,
    /// Bumped whenever the monitor starts or stops, so an old poller ends.
    pub generation: Arc<AtomicU64>,
}

impl MonitorView {
    pub fn notice(&mut self, text: impl Into<String>, kind: NoticeKind) {
        let text = text.into();
        self.notice = if text.is_empty() { None } else { Some(Notice { text, kind }) };
    }

    #[cfg(test)]
    pub(crate) fn reset_process_timer_for_test(&mut self, ago: Duration) {
        self.last_process_display = Some(std::time::Instant::now() - ago);
    }
}

/// A process End / Force end or Free cache waiting for confirmation, worded as the original's
/// `confirmAction` calls are.
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorConfirm {
    pub machine: MachineTab,
    pub action: PendingAction,
    pub title: String,
    pub text: String,
    /// "PID 42 · alice · 12 MiB\n/usr/bin/thing", shown under the label `detail_label`.
    pub detail: Option<String>,
    pub detail_label: &'static str,
    pub ok_label: &'static str,
    /// Whether the sudo password is asked for this action. It is never stored.
    pub password: bool,
    pub password_label: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PendingAction {
    EndProcess { pid: u32, start: u64, name: String, force: bool },
    FreeCache,
}

/// The Activity tab's own state: layout, the confirmation dialog and pointer feedback.
pub struct ActivityUi {
    pub dash: DashState,
    placement: RefCell<Option<DashboardPlacement>>,
    /// The dashboard's laid-out rectangle in window points.
    pub dash_rect: [f32; 4],
    pub drag: Option<crate::ui::activity::CardDrag>,
    pub resize: Option<crate::ui::activity::CardResize>,
    /// The sparkline and hovered age from the right edge in milliseconds (0..=60_000).
    pub spark_hover: Option<(&'static str, i64)>,
    pub paused_graph: Option<(MachineTab, crate::backend::monitor::MonitorHistoryRing)>,
    pub(super) paused_graph_revision: u64,
    pub confirm: Option<MonitorConfirm>,
    pub password: TextEdit,
    pub next_action_id: i64,
}

pub(super) struct DashboardPlacement {
    dash: DashState,
    no_gpu: bool,
    width: f32,
    pub cards: Vec<(&'static str, Rect)>,
    pub height: f32,
}

impl ActivityUi {
    pub fn new(saved: &crate::settings::ActivityLayout) -> Self {
        ActivityUi {
            dash: DashState::load(saved),
            placement: RefCell::new(None),
            dash_rect: [0.0; 4],
            drag: None,
            resize: None,
            spark_hover: None,
            paused_graph: None,
            paused_graph_revision: 0,
            confirm: None,
            password: TextEdit::default(),
            next_action_id: 0,
        }
    }

    pub(super) fn placement(&self, no_gpu: bool, width: f32) -> Ref<'_, DashboardPlacement> {
        let cached = self.placement.borrow();
        if cached.as_ref().is_none_or(|p| p.no_gpu != no_gpu || p.width != width || p.dash != self.dash) {
            drop(cached);
            let ids = self.dash.visible(no_gpu);
            let (rects, height) = activity_layout::place(&self.dash, &ids, no_gpu, width);
            let cards = ids.into_iter().filter_map(|id| Some((id, *rects.get(id)?))).collect();
            self.placement.replace(Some(DashboardPlacement { dash: self.dash.clone(), no_gpu, width, cards, height }));
            return Ref::map(self.placement.borrow(), |p| p.as_ref().expect("dashboard placement just computed"));
        }
        Ref::map(cached, |p| p.as_ref().expect("dashboard placement is cached"))
    }
}

// ---- Privilege, as monitor.js words it ----

pub fn privilege_of(hello: Option<&MonitorHello>) -> &str {
    hello.map(|h| h.privilege.as_str()).filter(|p| !p.is_empty()).unwrap_or("none")
}

pub fn on_windows(hello: Option<&MonitorHello>) -> bool {
    hello.is_some_and(|h| h.platform == "windows")
}

/// The privilege's short label and what it allows (Go: `privilegeInfo`).
pub fn privilege_info(hello: Option<&MonitorHello>) -> (&'static str, &'static str) {
    let p = privilege_of(hello);
    if p == "none" && on_windows(hello) {
        return ("Standard user", "You can end your own processes. Restart as administrator to end others or free the cache.");
    }
    match p {
        "root" => ("Root", "Connected as root: you can end any process and free the cache."),
        "sudo" => ("Sudo", "This account can use sudo without a password: you can end any process and free the cache."),
        "sudo-password" => (
            "Sudo",
            "This account is an administrator. You are asked for its sudo password to end other users' processes or free the cache.",
        ),
        "admin" => ("Administrator", "Running as administrator: you can end other users' processes and free the cache."),
        _ => ("Standard user", "You can end your own processes. Connect as root or a sudo user to end others or free the cache."),
    }
}

fn privileged(priv_: &str) -> bool {
    matches!(priv_, "root" | "sudo" | "sudo-password" | "admin")
}

/// Whether End and Force end are offered for a process (Go: `canEnd`).
pub fn can_end(p: &ProcessSample, priv_: &str) -> bool {
    !p.kernel && !p.protected && (p.own || privileged(priv_))
}

/// Why End is disabled, or the button's own explanation.
pub fn end_reason(p: &ProcessSample, priv_: &str, force: bool) -> String {
    if p.kernel {
        "Kernel threads cannot be ended.".into()
    } else if p.protected {
        "This process runs the system or this monitoring session.".into()
    } else if !can_end(p, priv_) {
        "You can only end your own processes. Connect as root or a sudo user to end this one.".into()
    } else if force {
        "Stop immediately (SIGKILL); unsaved work is lost.".into()
    } else {
        "Ask the process to exit (SIGTERM).".into()
    }
}

pub fn needs_sudo_password(p: Option<&ProcessSample>, priv_: &str) -> bool {
    priv_ == "sudo-password" && !p.is_some_and(|p| p.own)
}

pub fn can_free_cache(priv_: &str) -> bool {
    privileged(priv_)
}

// ---- Process list ----

/// The processes matching the filter (name, exact PID, user or path), sorted as the column
/// headers say, ties broken by CPU and then memory (Go: `filterProcesses` and `PROC_SORTS`).
pub(super) fn sorted_process_indices(sample: &MonitorSample, filter: &str, sort: ProcSortCol, desc: bool) -> Vec<usize> {
    let q = filter.trim().to_lowercase();
    let mut list: Vec<usize> = sample
        .processes
        .iter()
        .enumerate()
        .filter(|(_, p)| {
            q.is_empty()
                || p.name.to_lowercase().contains(&q)
                || p.pid.to_string() == q
                || p.user.to_lowercase().contains(&q)
                || p.cmd.to_lowercase().contains(&q)
        })
        .map(|(i, _)| i)
        .collect();
    // Compute case-folded sort values once, outside the comparator.
    let sort_key: Option<Vec<String>> = match sort {
        ProcSortCol::Name => Some(sample.processes.iter().map(|p| p.name.to_lowercase()).collect()),
        ProcSortCol::User => Some(sample.processes.iter().map(|p| p.user.to_lowercase()).collect()),
        _ => None,
    };
    let dir = |o: CmpOrdering| if desc { o.reverse() } else { o };
    list.sort_by(|&ai, &bi| {
        let (a, b) = (&sample.processes[ai], &sample.processes[bi]);
        let primary = match sort {
            ProcSortCol::Name => sort_key.as_ref().map_or(CmpOrdering::Equal, |keys| keys[ai].cmp(&keys[bi])),
            ProcSortCol::Pid => a.pid.cmp(&b.pid),
            ProcSortCol::User => sort_key.as_ref().map_or(CmpOrdering::Equal, |keys| keys[ai].cmp(&keys[bi])).then_with(|| a.user.cmp(&b.user)),
            ProcSortCol::Cpu => a.cpu_pct.partial_cmp(&b.cpu_pct).unwrap_or(CmpOrdering::Equal),
            ProcSortCol::Memory => a.mem_bytes.cmp(&b.mem_bytes),
            ProcSortCol::Tree => a.name.cmp(&b.name),
            ProcSortCol::Io => a.io_bps.map_or(-1., |[r, w]| r + w).total_cmp(&b.io_bps.map_or(-1., |[r, w]| r + w)),
        };
        dir(primary)
            .then_with(|| b.cpu_pct.partial_cmp(&a.cpu_pct).unwrap_or(CmpOrdering::Equal))
            .then_with(|| b.mem_bytes.cmp(&a.mem_bytes))
    });
    list
}

/// A header press: the same column flips its direction; another starts ascending for names,
/// users and PIDs and descending for figures.
pub fn press_sort(s: &mut AppState, col: ProcSortCol) {
    if s.proc_sort == col {
        s.proc_sort_desc = !s.proc_sort_desc;
    } else {
        s.proc_sort = col;
        s.proc_sort_desc = !matches!(col, ProcSortCol::Tree | ProcSortCol::Name | ProcSortCol::User | ProcSortCol::Pid);
    }
}

// ---- Sessions ----

/// The status figures whose change wakes the UI.
fn signature(st: &MonitorStatus) -> (u64, bool, bool, bool, usize, Option<i64>, bool, bool) {
    (
        st.seq,
        st.running,
        st.connecting,
        st.reconnecting,
        st.results.len(),
        st.results.last().and_then(|r| r.id),
        st.hello.is_some(),
        st.error.is_some(),
    )
}

/// Keep durable history and process snapshots at one-second resolution even at 10 Hz.
pub fn history_hook(store: &HistoryStore) -> SampleHook {
    let store = store.clone();
    let due = std::sync::Mutex::new(None::<std::time::Instant>);
    Arc::new(move |machine: &str, sample: &MonitorSample| {
        let now = std::time::Instant::now();
        let mut next = due.lock().unwrap();
        // Fast high-rate ticks may omit the full process list between 1-second scans; wait up to
        // 500 ms past the 1 s mark for a sample that carries processes so history keeps full data.
        let has_procs = sample.processes_complete || !sample.processes.is_empty();
        if next.is_some_and(|at| now + Duration::from_millis(35) < at) {
            return;
        }
        if !has_procs && next.is_some_and(|at| now < at + Duration::from_millis(500)) {
            return;
        }
        let base = next
            .filter(|&at| at + Duration::from_millis(500) >= now)
            .unwrap_or(now);
        *next = Some(base + Duration::from_secs(1));
        drop(next);
        store.record(machine, sample);
    })
}

impl AppState {
    pub(super) fn toggle_activity_charts(&mut self) {
        if self.act.paused_graph.as_ref().is_some_and(|(machine, _)| *machine == self.machine_tab) {
            self.act.paused_graph = None;
        } else {
            let ws = self.active_ws();
            let revision = ws.mon.display_revision;
            let ring = ws.monitor_ring.clone();
            self.act.paused_graph = Some((self.machine_tab, ring));
            self.act.paused_graph_revision = revision;
        }
        self.act.spark_hover = None;
    }

    pub fn ws(&self, which: MachineTab) -> &MachineWorkspace {
        match which {
            MachineTab::Local => &self.local,
            MachineTab::Remote => &self.remote,
        }
    }

    pub fn ws_mut(&mut self, which: MachineTab) -> &mut MachineWorkspace {
        match which {
            MachineTab::Local => &mut self.local,
            MachineTab::Remote => &mut self.remote,
        }
    }

    /// Monitors `target` on `which`, recording its samples in the history. `who` is the name
    /// the header shows.
    pub fn start_monitor_target(&mut self, which: MachineTab, target: MonitorTarget, who: &str) {
        let target = target.with_sample_hook(history_hook(&self.history));
        let session = Arc::new(MonitorSession::new());
        session.start(target);
        self.attach_monitor_session(which, session, who);
    }

    /// Shows and polls a session that is already running (its sample hook should record the
    /// samples in `self.history`, see [`history_hook`]). Replaces the machine's earlier one.
    pub fn attach_monitor_session(&mut self, which: MachineTab, session: Arc<MonitorSession>, who: &str) {
        let token = {
            let ws = self.ws_mut(which);
            let mon = &mut ws.mon;
            if let Some(old) = mon.session.take()
                && !Arc::ptr_eq(&old, &session)
            {
                old.stop();
            }
            let token = mon.generation.fetch_add(1, Ordering::SeqCst) + 1;
            mon.session = Some(session.clone());
            mon.who = who.to_string();
            mon.sub = "Connecting…".into();
            mon.machine = session.status().machine;
            mon.hello = None;
            mon.last_seq = 0;
            mon.last_display = None;
            mon.display_revision = mon.display_revision.wrapping_add(1);
            mon.pending_ring = None;
            mon.process_sample = None;
            mon.last_process_display = None;
            mon.process_display_revision = mon.process_display_revision.wrapping_add(1);
            mon.process_window.clear_all();
            mon.reconnecting = false;
            mon.pending.clear();
            mon.notice = None;
            ws.monitor_running = true;
            ws.monitor_error = None;
            ws.monitor_sample = None;
            ws.monitor_ring = Default::default();
            token
        };
        if which == self.machine_tab {
            self.act.spark_hover = None;
        }
        if self.act.paused_graph.as_ref().is_some_and(|(m, _)| *m == which) {
            self.act.paused_graph = None;
        }
        super::processes::reset(self, which);
        self.follow_monitor_machine(which);
        let Some(handle) = self.handle.clone() else { return };
        let generation = self.ws(which).mon.generation.clone();
        let changes = session.changes();
        let _ = std::thread::Builder::new().name("monitor-view".into()).spawn(move || {
            let mut last = None;
            loop {
                if generation.load(Ordering::SeqCst) != token {
                    return;
                }
                let st = session.status();
                let sig = signature(&st);
                if last.as_ref() != Some(&sig) {
                    last = Some(sig);
                    handle.update_if(move |s, _| s.poll_monitor_for_view(which, token));
                }
                if !st.running {
                    return;
                }
                if changes.recv().is_err() {
                    handle.update_if(move |s, _| s.poll_monitor_for_view(which, token));
                    return;
                }
            }
        });
    }

    /// Monitors this computer.
    pub fn start_local_monitor(&mut self) {
        if self.local.monitor_running && self.local.mon.session.is_some() {
            return;
        }
        self.start_monitor_target(MachineTab::Local, MonitorTarget::local(), "This computer");
    }

    /// Monitors the SSH server: restarts the connected server's monitor on its shared
    /// session, or connects with the form (see `server_state`).
    pub fn start_remote_monitor(&mut self) {
        crate::ui::server_state::start_monitor(self);
    }

    pub fn stop_active_monitor(&mut self) {
        self.end_monitor(self.machine_tab, "Monitoring stopped. The last values are shown.", false);
    }

    /// Stops a machine's monitor; `text` becomes the line under its name (Go: `endMonitor`).
    pub fn end_monitor(&mut self, which: MachineTab, text: &str, error: bool) {
        if which == MachineTab::Local {
            self.workflow.pause();
        }
        let ws = self.ws_mut(which);
        let mon = &mut ws.mon;
        mon.generation.fetch_add(1, Ordering::SeqCst);
        if let Some(session) = &mon.session {
            session.stop();
        }
        mon.sub = text.to_string();
        mon.reconnecting = false;
        let unanswered = !mon.pending.is_empty();
        mon.pending.clear();
        if error {
            mon.notice(text, NoticeKind::Error);
            ws.monitor_error = Some(text.to_string());
        } else if unanswered {
            mon.notice("Monitoring stopped before the server confirmed the last action.", NoticeKind::Error);
        }
        ws.monitor_running = false;
    }

    pub(crate) fn update_sample_intervals(&self) {
        let history = self.live_history().then(|| self.shown_history_machine());
        for which in [MachineTab::Local, MachineTab::Remote] {
            let ws = self.ws(which);
            let Some(session) = &ws.mon.session else { continue };
            let ms = if !self.appearance_open && !self.shell.hidden && self.active_tab == ViewTab::Activity && self.machine_tab == which {
                self.settings.activity_refresh_ms
            } else if history.as_ref() == Some(&ws.mon.machine) {
                self.settings.history_refresh_ms
            } else {
                1000
            };
            session.set_interval_ms(ms);
        }
    }

    /// Slow display intervals need their own deadline between the history sampler's
    /// one-second ticks. Keep only the latest snapshot with the buffered chart.
    pub(super) fn poll_activity(&mut self, tx: &mut rune::Tx) -> bool {
        if self.appearance_open || self.shell.hidden || self.active_tab != ViewTab::Activity {
            return false;
        }
        let interval = Duration::from_millis(self.settings.activity_refresh_ms);
        let ws = self.ws_mut(self.machine_tab);
        if !ws.monitor_running || (interval <= Duration::from_secs(1) && ws.mon.pending_ring.is_none()) {
            return false;
        }
        if let Some(last) = ws.mon.last_display {
            let remaining = interval.saturating_sub(last.elapsed());
            if !remaining.is_zero() {
                tx.wake_after(remaining);
                return false;
            }
        }
        let Some((ring, sample)) = ws.mon.pending_ring.take() else { return false };
        ws.monitor_ring = ring;
        ws.monitor_sample = Some(sample);
        ws.mon.display_revision = ws.mon.display_revision.wrapping_add(1);
        let now = std::time::Instant::now();
        ws.mon.last_display = Some(now);
        if interval >= Duration::from_millis(PROCESS_MIN_REFRESH_MS)
            && let Some(averaged) = ws.mon.process_window.take_averaged()
        {
            ws.mon.process_sample = Some(averaged);
            ws.mon.process_display_revision = ws.mon.process_display_revision.wrapping_add(1);
            ws.mon.last_process_display = Some(now);
        }
        if interval > Duration::from_secs(1) {
            tx.wake_after(interval);
        }
        true
    }

    fn poll_monitor_for_view(&mut self, which: MachineTab, token: u64) -> bool {
        let running = self.ws(which).monitor_running;
        let before = &self.ws(which).mon;
        let previous = (
            before.display_revision,
            before.process_display_revision,
            before.pending.len(),
            before.reconnecting,
            before.hello.is_some(),
        );
        let previous_machine = self.history_machine.clone();
        self.poll_monitor(which, token);
        let history_changed = self.history_sample(which);
        let after = &self.ws(which).mon;
        (!self.appearance_open && !self.shell.hidden && self.active_tab == ViewTab::Activity && self.machine_tab == which &&
            previous != (
                after.display_revision,
                after.process_display_revision,
                after.pending.len(),
                after.reconnecting,
                after.hello.is_some(),
            ))
            || running != self.ws(which).monitor_running
            || history_changed || previous_machine != self.history_machine
    }

    /// Takes in what a machine's session knows (Go: `pollMonitor`). Called by the poller when
    /// the status changes; tests call it directly.
    pub fn poll_monitor(&mut self, which: MachineTab, token: u64) {
        let ws = self.ws(which);
        if ws.mon.generation.load(Ordering::SeqCst) != token {
            return;
        }
        let Some(session) = ws.mon.session.clone() else { return };
        // Something else (the sidebar) asked the monitor to stop.
        if !ws.monitor_running {
            self.end_monitor(which, "Monitoring stopped. The last values are shown.", false);
            return;
        }
        let st = session.status();
        self.apply_monitor_status(which, st);
    }

    /// Applies one status of a machine's session to its view.
    pub fn apply_monitor_status(&mut self, which: MachineTab, st: MonitorStatus) {
        if which == MachineTab::Local && self.workflow.running && st.running && st.seq != self.local.mon.last_seq
            && let Some(sample) = &st.sample
            && self.workflow.observe(sample)
        {
            self.show_toast("Workflow reminder".into(), "Optional: capture a screenshot or clip from History > Workflow.".into(), false);
        }
        if !st.machine.is_empty() && st.machine != self.ws(which).mon.machine {
            super::processes::reset(self, which);
        }
        if st.seq != self.ws(which).mon.last_seq && let Some(sample) = &st.sample {
            super::processes::observe(self, which, sample);
        }
        let mut machine_changed = false;
        let mut completed_actions: Vec<(bool, String)> = Vec::new();
        let smoothing = self.settings.chart_smoothing;
        let refresh = if self.active_tab == ViewTab::History { 1000 } else { self.settings.activity_refresh_ms };
        {
            let ws = self.ws_mut(which);
            let mon = &mut ws.mon;
            if !st.machine.is_empty() && st.machine != mon.machine {
                mon.machine = st.machine.clone();
                machine_changed = true;
            }
            if st.hello.is_some() && mon.hello.is_none() {
                mon.hello = st.hello.clone();
            }
            let mut action_ok = false;
            for r in &st.results {
                let Some(id) = r.id else { continue };
                if let Some(i) = mon.pending.iter().position(|(p, _)| *p == id) {
                    mon.pending.remove(i);
                    mon.notice(r.message.clone(), if r.ok { NoticeKind::Ok } else { NoticeKind::Error });
                    action_ok |= r.ok;
                    completed_actions.push((r.ok, r.message.clone()));
                }
            }
            if action_ok {
                mon.last_process_display = None;
            }
            if st.reconnecting && !mon.reconnecting {
                mon.reconnecting = true;
                mon.notice("The connection stopped responding. Reconnecting…", NoticeKind::Busy);
            } else if !st.reconnecting && mon.reconnecting {
                mon.reconnecting = false;
                mon.notice = None;
            }
            if let Some(sample) = &st.sample
                && st.seq != mon.last_seq
            {
                mon.last_seq = st.seq;
                let now = std::time::Instant::now();
                let activity_due = refresh <= 1000 || !st.running || mon.last_display.is_none_or(|last| {
                    last.elapsed() >= Duration::from_millis(refresh.saturating_sub(40))
                });
                if activity_due {
                    mon.last_display = Some(now);
                    if let Some((pending, _)) = mon.pending_ring.take() {
                        ws.monitor_ring = pending;
                    }
                    push_ring_with_smoothing(&mut ws.monitor_ring, sample, smoothing);
                    ws.monitor_sample = Some(sample.clone());
                    mon.display_revision = mon.display_revision.wrapping_add(1);
                } else {
                    let (pending, latest) = mon.pending_ring.get_or_insert_with(|| (ws.monitor_ring.clone(), sample.clone()));
                    *latest = sample.clone();
                    push_ring_with_smoothing(pending, sample, smoothing);
                }

                // Keep the Processes table updating slowly even at fast Activity rates so rows
                // stay readable and clickable, averaging CPU use across the buffered samples.
                // Fast local ticks may omit the process list between 1 s scans; skip them here.
                let has_procs = sample.processes_complete || !sample.processes.is_empty();
                let proc_due = !st.running
                    || mon.process_sample.is_none()
                    || mon.last_process_display.is_none()
                    || if refresh >= PROCESS_MIN_REFRESH_MS {
                        activity_due
                    } else {
                        mon.last_process_display.is_some_and(|last| {
                            last.elapsed() >= Duration::from_millis(PROCESS_MIN_REFRESH_MS.saturating_sub(40))
                        })
                    };
                if has_procs {
                    if proc_due {
                        let next = if mon.process_window.has_pending() {
                            mon.process_window.push(sample);
                            mon.process_window.take_averaged().unwrap_or_else(|| sample.clone())
                        } else {
                            mon.process_window.note_timestamp(sample.timestamp_ms);
                            sample.clone()
                        };
                        mon.process_sample = Some(next);
                        mon.last_process_display = Some(now);
                        mon.process_display_revision = mon.process_display_revision.wrapping_add(1);
                    } else {
                        mon.process_window.push(sample);
                    }
                } else if proc_due && mon.process_window.has_pending() {
                    if let Some(next) = mon.process_window.take_averaged() {
                        mon.process_sample = Some(next);
                        mon.last_process_display = Some(now);
                        mon.process_display_revision = mon.process_display_revision.wrapping_add(1);
                    }
                }
            }
        }
        if !completed_actions.is_empty() {
            let mut any_ok = false;
            for (ok, msg) in completed_actions {
                any_ok |= ok;
                if self.active_tab != ViewTab::Activity {
                    if ok {
                        super::storage_state::toast(self, msg);
                    } else {
                        super::storage_state::toast_error(self, msg);
                    }
                }
            }
            if any_ok && which == MachineTab::Local {
                if self.ports.open {
                    super::ports::refresh(self);
                }
                super::explorer::refresh_file_locks(self);
            }
        }
        if machine_changed {
            self.follow_monitor_machine(which);
        }
        if !st.running {
            match st.error {
                Some(e) => self.end_monitor(which, &e, true),
                None => self.end_monitor(which, "Monitoring stopped.", false),
            }
        }
    }

    /// The History and Events tabs follow the monitor shown when it starts on another computer.
    fn follow_monitor_machine(&mut self, which: MachineTab) {
        if which != self.machine_tab {
            return;
        }
        let machine = self.ws(which).mon.machine.clone();
        if !machine.is_empty() && self.history_machine.as_deref() != Some(machine.as_str()) {
            self.select_history_machine(&machine);
        }
    }

    // ---- Actions ----

    /// Asks before ending a process (Go: `endProcess`).
    pub fn ask_end_process(&mut self, p: &ProcessSample, force: bool) {
        let which = self.machine_tab;
        let hello = self.ws(which).mon.hello.clone();
        let priv_ = privilege_of(hello.as_ref()).to_string();
        let win = on_windows(hello.as_ref());
        let password = needs_sudo_password(Some(p), &priv_);
        let mut text = if force {
            "It stops immediately; unsaved work is lost.".to_string()
        } else if win {
            "Its windows are asked to close so it can save its work.".to_string()
        } else {
            "It is asked to exit so it can save its work.".to_string()
        };
        if !p.own {
            let user = if p.user.is_empty() { "another account" } else { p.user.as_str() };
            text.push_str(&format!(" It belongs to {user}{}", if win { "." } else { ", so sudo is used." }));
        }
        let cmd = if p.cmd.is_empty() { p.name.clone() } else { p.cmd.clone() };
        self.act.password = TextEdit::default();
        self.act.confirm = Some(MonitorConfirm {
            machine: which,
            action: PendingAction::EndProcess { pid: p.pid, start: p.start_time, name: p.name.clone(), force },
            title: format!("{}{}?", if force { "Force end " } else { "End " }, p.name),
            text,
            detail: Some(format!("PID {} · {} · {}\n{cmd}", p.pid, p.user, format_bytes(p.mem_bytes))),
            detail_label: "Process",
            ok_label: if force { "Force end" } else { "End process" },
            password,
            password_label: password_label(hello.as_ref()),
        });
    }

    /// Asks before freeing the memory cache.
    pub fn ask_free_cache(&mut self) {
        let which = self.machine_tab;
        let hello = self.ws(which).mon.hello.clone();
        let priv_ = privilege_of(hello.as_ref()).to_string();
        let what = if hello.as_ref().is_some_and(|h| h.platform == "darwin") {
            "Runs purge."
        } else if on_windows(hello.as_ref()) {
            "Clears the standby list."
        } else {
            "Runs drop_caches."
        };
        self.act.password = TextEdit::default();
        self.act.confirm = Some(MonitorConfirm {
            machine: which,
            action: PendingAction::FreeCache,
            title: "Free the memory cache?".into(),
            text: format!(
                "{what} Programs keep their memory, but file access may be slower for a while. Rarely needed: the system frees cache by itself."
            ),
            detail: None,
            detail_label: "Process",
            ok_label: "Free cache",
            password: needs_sudo_password(None, &priv_),
            password_label: password_label(hello.as_ref()),
        });
    }

    pub fn cancel_monitor_confirm(&mut self) {
        self.act.confirm = None;
        self.act.password = TextEdit::default();
    }

    /// Sends the confirmed action to the machine's session (Go: `sendAction`). The password, if
    /// any, goes with this one action and is cleared from the field.
    pub fn confirm_monitor_action(&mut self) {
        let Some(c) = self.act.confirm.take() else { return };
        let password = std::mem::take(&mut self.act.password).text.clone();
        let password = (c.password && !password.is_empty()).then_some(password);
        self.act.next_action_id += 1;
        let id = self.act.next_action_id;
        let (action, label) = match &c.action {
            PendingAction::EndProcess { pid, start, name, force } => (
                MonitorAction::end_process(id, *pid, *start, *force, password),
                format!("{} {name} (PID {pid})…", if *force { "Force-ending" } else { "Ending" }),
            ),
            PendingAction::FreeCache => (MonitorAction::drop_caches(id, password), "Freeing the memory cache…".to_string()),
        };
        let mon = &mut self.ws_mut(c.machine).mon;
        let Some(session) = mon.session.clone() else {
            mon.notice("The monitor is not connected.", NoticeKind::Error);
            return;
        };
        mon.pending.push((id, label.clone()));
        mon.notice(label, NoticeKind::Busy);
        if let Err(e) = session.action(action) {
            mon.pending.retain(|(p, _)| *p != id);
            mon.notice(e, NoticeKind::Error);
        }
    }

    /// Restarts the app as administrator (Windows).
    pub fn restart_elevated(&mut self) {
        self.local.mon.notice("Waiting for Windows to grant administrator access…", NoticeKind::Busy);
        match crate::backend::drives::launch_elevated() {
            Ok(()) => {
                crate::shell::shutdown(self);
                std::process::exit(0);
            }
            Err(e) => self.local.mon.notice(e, NoticeKind::Error),
        }
    }

    /// Saves the Activity layout with the other settings.
    pub fn save_dash(&mut self) {
        self.settings.activity_layout = self.act.dash.to_saved();
        self.save_prefs();
    }

    /// Shows a sample on a machine as if its monitor had sent it (scenes and tests).
    pub fn show_demo_sample(&mut self, which: MachineTab, sample: MonitorSample, hello: MonitorHello, who: &str) {
        let ws = self.ws_mut(which);
        push_ring(&mut ws.monitor_ring, &sample);
        ws.monitor_sample = Some(Arc::new(sample));
        ws.mon.display_revision = ws.mon.display_revision.wrapping_add(1);
        ws.mon.process_sample = None;
        ws.mon.last_process_display = None;
        ws.mon.process_display_revision = ws.mon.process_display_revision.wrapping_add(1);
        ws.mon.process_window.clear_all();
        ws.monitor_running = true;
        ws.mon.hello = Some(hello);
        ws.mon.who = who.to_string();
        ws.mon.machine = if which == MachineTab::Local { "local".into() } else { ws.mon.machine.clone() };
    }
}

fn password_label(hello: Option<&MonitorHello>) -> String {
    let user = hello.map(|h| h.user.as_str()).filter(|u| !u.is_empty()).unwrap_or("this account");
    format!("sudo password for {user}")
}

/// Adds a sample to the sparkline rings; the GPU line is the average of the GPUs that report it.
pub fn push_ring(ring: &mut crate::backend::monitor::MonitorHistoryRing, s: &MonitorSample) {
    push_ring_with_smoothing(ring, s, crate::settings::ChartSmoothing::Balanced);
}

fn push_ring_with_smoothing(ring: &mut crate::backend::monitor::MonitorHistoryRing, s: &MonitorSample, smoothing: crate::settings::ChartSmoothing) {
    let previous = ring.times.back().copied();
    ring.push(s);
    if let Some(last) = ring.gpu.back_mut() {
        *last = gpu_average(s).unwrap_or(0.0).clamp(0.0, 100.0);
    }
    // Only the displayed trace is filtered. Use elapsed time so the response
    // is independent of the refresh setting, and never revisit older points.
    let Some(previous) = previous.filter(|&t| t > 0 && t < s.timestamp_ms) else { return };
    let dt = s.timestamp_ms - previous;
    if dt >= 5_000 {
        return;
    }
    let tau = match smoothing {
        crate::settings::ChartSmoothing::Raw => return,
        crate::settings::ChartSmoothing::Balanced => 750.0,
        crate::settings::ChartSmoothing::Smooth => 2000.0,
    };
    let alpha = -(-(dt as f32) / tau).exp_m1();
    let series = [&mut ring.cpu, &mut ring.mem, &mut ring.gpu, &mut ring.net_rx, &mut ring.net_tx];
    for values in series.into_iter().chain(&mut ring.per_core) {
        let mut tail = values.iter_mut().rev();
        if let (Some(current), Some(prev)) = (tail.next(), tail.next())
            && prev.is_finite()
        {
            *current = *prev + alpha * (*current - *prev);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::monitor::{ActionResult, MonitorStatus};

    fn proc(pid: u32, name: &str, user: &str, cpu: f32, mem: u64) -> ProcessSample {
        ProcessSample { pid, name: name.into(), user: user.into(), cpu_pct: cpu, mem_bytes: mem, own: true, ..Default::default() }
    }

    fn sample() -> MonitorSample {
        MonitorSample {
            processes: vec![
                proc(10, "beta", "root", 5.0, 100),
                proc(2, "Alpha", "alice", 5.0, 300),
                proc(33, "gamma", "Bob", 20.0, 50),
            ],
            ..Default::default()
        }
    }

    #[test]
    fn sorts_every_column_with_cpu_and_memory_ties() {
        let s = sample();
        let names = |filter, sort, desc| sorted_process_indices(&s, filter, sort, desc)
            .into_iter().map(|i| s.processes[i].name.as_str()).collect::<Vec<_>>();
        assert_eq!(names("", ProcSortCol::Cpu, true), ["gamma", "Alpha", "beta"]);
        assert_eq!(names("", ProcSortCol::Name, false), ["Alpha", "beta", "gamma"]);
        assert_eq!(names("", ProcSortCol::Pid, false), ["Alpha", "beta", "gamma"]);
        assert_eq!(names("", ProcSortCol::User, false), ["Alpha", "gamma", "beta"]);
        assert_eq!(names("", ProcSortCol::Memory, true), ["Alpha", "beta", "gamma"]);
        // Filter by name, exact PID, or user.
        assert_eq!(names("alp", ProcSortCol::Cpu, true), ["Alpha"]);
        assert_eq!(names("33", ProcSortCol::Cpu, true), ["gamma"]);
        assert!(names("3", ProcSortCol::Cpu, true).is_empty(), "PIDs match exactly");
        assert_eq!(names("bob", ProcSortCol::Cpu, true), ["gamma"]);
    }

    #[test]
    fn placement_tracks_width_gpu_visibility_and_layout_edits() {
        let mut act = ActivityUi::new(&Default::default());
        let width = |act: &ActivityUi, w| {
            act.placement(false, w).cards.iter().find(|(id, _)| *id == "tile-cpu").unwrap().1.w
        };
        assert_ne!(width(&act, 1100.0), width(&act, 950.0));
        assert!(!act.placement(true, 950.0).cards.iter().any(|(id, _)| *id == "gpu"));
        assert!(act.placement(false, 950.0).cards.iter().any(|(id, _)| *id == "gpu"));
        act.dash.hidden.insert("gpu");
        assert!(!act.placement(false, 950.0).cards.iter().any(|(id, _)| *id == "gpu"));
    }

    #[test]
    fn pause_captures_chart_revision_while_display_keeps_advancing() {
        let mut s = AppState::default();
        let local = MachineTab::Local;
        s.show_demo_sample(local, sample(), MonitorHello::default(), "x");
        s.act.spark_hover = Some(("tile-cpu", 500));
        s.toggle_activity_charts();
        let revision = s.local.mon.display_revision;
        assert_eq!(s.act.paused_graph_revision, revision);
        assert_eq!(s.act.spark_hover, None);

        s.show_demo_sample(local, sample(), MonitorHello::default(), "x");
        assert_ne!(s.local.mon.display_revision, revision);
        assert_eq!(s.act.paused_graph_revision, revision);
        assert_eq!(s.act.paused_graph.as_ref().unwrap().1.cpu.len(), 1);
        assert_eq!(s.local.monitor_ring.cpu.len(), 2);

        s.toggle_activity_charts();
        assert!(s.act.paused_graph.is_none());
    }

    #[test]
    fn privilege_decides_what_can_be_ended() {
        let mut p = proc(5, "x", "other", 0.0, 0);
        p.own = false;
        assert!(!can_end(&p, "none"));
        assert!(can_end(&p, "sudo-password"));
        assert!(needs_sudo_password(Some(&p), "sudo-password"));
        assert!(needs_sudo_password(None, "sudo-password"));
        assert!(!needs_sudo_password(Some(&p), "sudo"));
        p.protected = true;
        assert!(!can_end(&p, "root"));
        assert_eq!(end_reason(&p, "root", false), "This process runs the system or this monitoring session.");
        let win = MonitorHello { platform: "windows".into(), privilege: "none".into(), ..Default::default() };
        assert!(privilege_info(Some(&win)).1.contains("Restart as administrator"));
        assert_eq!(privilege_info(None).0, "Standard user");
        assert!(!can_free_cache("none") && can_free_cache("admin"));
    }

    #[test]
    fn end_process_is_worded_and_sent_with_the_password_once() {
        let mut s = AppState::default();
        let hello = MonitorHello { platform: "linux".into(), privilege: "sudo-password".into(), user: "kim".into(), ..Default::default() };
        s.show_demo_sample(MachineTab::Local, sample(), hello, "box");
        let mut p = proc(77, "daemon", "www", 0.0, 2048);
        p.own = false;
        p.start_time = 99;
        s.ask_end_process(&p, true);
        let c = s.act.confirm.clone().unwrap();
        assert_eq!(c.title, "Force end daemon?");
        assert_eq!(c.text, "It stops immediately; unsaved work is lost. It belongs to www, so sudo is used.");
        assert!(c.password);
        assert_eq!(c.password_label, "sudo password for kim");
        assert_eq!(c.detail.as_deref(), Some("PID 77 · www · 2.0 KiB\ndaemon"));
        s.act.password = TextEdit::new("hunter2");
        // No session: the message says so and nothing is kept.
        s.confirm_monitor_action();
        assert!(s.act.confirm.is_none());
        assert!(s.act.password.text.is_empty(), "the password is never kept");
        assert_eq!(s.local.mon.notice.as_ref().unwrap().kind, NoticeKind::Error);
    }

    #[test]
    fn smoothing_modes_keep_previous_points_and_use_elapsed_time() {
        use crate::settings::ChartSmoothing;
        let reading = |timestamp_ms, cpu_pct| MonitorSample { timestamp_ms, cpu_pct, ..Default::default() };
        let mut results = Vec::new();
        for mode in [ChartSmoothing::Raw, ChartSmoothing::Balanced, ChartSmoothing::Smooth] {
            let mut ring = crate::backend::monitor::MonitorHistoryRing::default();
            push_ring_with_smoothing(&mut ring, &reading(1000, 0.0), mode);
            push_ring_with_smoothing(&mut ring, &reading(1500, 100.0), mode);
            let first = ring.cpu[1];
            push_ring_with_smoothing(&mut ring, &reading(2000, 0.0), mode);
            assert_eq!(ring.cpu[1], first);
            results.push(first);
        }
        assert_eq!(results[0], 100.0);
        assert!(results[0] > results[1] && results[1] > results[2] && results[2] > 0.0);
    }

    #[test]
    fn activity_refresh_only_throttles_the_visible_sample() {
        let mut s = AppState::default();
        s.settings.activity_refresh_ms = 10_000;
        for seq in 1..=3 {
            if seq == 3 {
                s.local.mon.last_display = Some(std::time::Instant::now() - Duration::from_secs(11));
            }
            s.apply_monitor_status(MachineTab::Local, MonitorStatus {
                running: true, seq, sample: Some(Arc::new(sample())), ..Default::default()
            });
            assert_eq!(s.local.mon.last_seq, seq);
            assert_eq!(s.local.mon.display_revision, if seq == 3 { 2 } else { 1 });
            assert_eq!(s.local.monitor_ring.cpu.len(), if seq == 3 { 3 } else { 1 });
        }
    }

    #[test]
    fn slow_activity_ticks_between_samples_and_does_not_throttle_history() {
        let mut s = AppState::default();
        s.active_tab = ViewTab::Activity;
        s.local.monitor_running = true;
        s.settings.activity_refresh_ms = 1100;
        let update = |seq| MonitorStatus {
            running: true, seq, sample: Some(Arc::new(MonitorSample {
                timestamp_ms: seq as i64 * 1000, ..sample()
            })), ..Default::default()
        };
        s.apply_monitor_status(MachineTab::Local, update(1));
        s.apply_monitor_status(MachineTab::Local, update(2));
        let mut tx = rune::Tx::default();
        assert!(!s.poll_activity(&mut tx));
        assert_eq!(s.local.monitor_ring.cpu.len(), 1);
        s.local.mon.last_display = Some(std::time::Instant::now() - Duration::from_millis(1100));
        assert!(s.poll_activity(&mut tx));
        assert_eq!(s.local.mon.display_revision, 2);
        assert_eq!(s.local.monitor_ring.cpu.len(), 2);
        assert_eq!(s.local.monitor_sample.as_ref().unwrap().timestamp_ms, 2000);
        assert!(!s.poll_activity(&mut tx));
        s.active_tab = ViewTab::History;
        s.settings.history_refresh_ms = 100;
        s.apply_monitor_status(MachineTab::Local, update(3));
        assert_eq!(s.local.monitor_sample.as_ref().unwrap().timestamp_ms, 3000);
    }

    #[test]
    fn results_reconnects_and_stops_show_in_the_notice() {
        let mut s = AppState::default();
        s.local.monitor_running = true;
        s.local.mon.pending.push((4, "Ending x (PID 9)…".into()));
        let mut st = MonitorStatus {
            running: true,
            machine: "local".into(),
            seq: 1,
            sample: Some(Arc::new(sample())),
            results: vec![ActionResult { id: Some(4), ok: true, message: "Ended x.".into() }],
            ..Default::default()
        };
        s.apply_monitor_status(MachineTab::Local, st.clone());
        assert!(s.local.mon.pending.is_empty());
        assert_eq!(s.local.mon.notice, Some(Notice { text: "Ended x.".into(), kind: NoticeKind::Ok }));
        assert!(s.local.monitor_sample.is_some());
        assert_eq!(s.local.monitor_ring.cpu.len(), 1);
        // The same sequence number is not counted twice.
        s.apply_monitor_status(MachineTab::Local, st.clone());
        assert_eq!(s.local.monitor_ring.cpu.len(), 1);

        st.reconnecting = true;
        s.apply_monitor_status(MachineTab::Local, st.clone());
        assert_eq!(s.local.mon.notice.as_ref().unwrap().kind, NoticeKind::Busy);
        st.reconnecting = false;
        s.apply_monitor_status(MachineTab::Local, st.clone());
        assert!(s.local.mon.notice.is_none());

        s.local.mon.pending.push((5, "Freeing…".into()));
        st.running = false;
        st.error = Some("Python 3 is missing.".into());
        s.apply_monitor_status(MachineTab::Local, st);
        assert!(!s.local.monitor_running);
        assert_eq!(s.local.mon.sub, "Python 3 is missing.");
        assert_eq!(s.local.mon.notice.as_ref().unwrap().kind, NoticeKind::Error);
    }

    #[test]
    fn stopping_keeps_the_last_values() {
        let mut s = AppState::default();
        s.show_demo_sample(MachineTab::Local, sample(), MonitorHello::default(), "x");
        s.local.mon.pending.push((1, "Ending…".into()));
        s.stop_active_monitor();
        assert!(!s.local.monitor_running);
        assert!(s.local.monitor_sample.is_some());
        assert_eq!(s.local.mon.sub, "Monitoring stopped. The last values are shown.");
        assert_eq!(
            s.local.mon.notice.as_ref().unwrap().text,
            "Monitoring stopped before the server confirmed the last action."
        );
    }

    #[test]
    fn fast_activity_refresh_throttles_processes_and_averages_cpu() {
        let mut s = AppState::default();
        s.active_tab = ViewTab::Activity;
        s.local.monitor_running = true;
        s.settings.activity_refresh_ms = 100;

        let make = |t: i64, p1_cpu: f32, p2_cpu: f32, p2_mem: u64, include_p3: bool| {
            let mut processes = vec![
                proc(1, "spiky", "you", p1_cpu, 100),
                proc(2, "steady", "you", p2_cpu, p2_mem),
            ];
            if include_p3 {
                processes.push(proc(3, "exited", "you", 15.0, 50));
            }
            Arc::new(MonitorSample { timestamp_ms: t, cpu_pct: p1_cpu, processes, ..Default::default() })
        };

        // First sample shows immediately in both Activity and Processes.
        s.apply_monitor_status(MachineTab::Local, MonitorStatus {
            running: true, seq: 1, sample: Some(make(1_000, 10.0, 20.0, 200, true)), ..Default::default()
        });
        assert_eq!(s.local.mon.display_revision, 1);
        assert_eq!(s.local.mon.process_display_revision, 1);
        let initial_ptr = Arc::as_ptr(s.local.mon.process_sample.as_ref().unwrap());

        // 19 rapid 0.1 s samples: Activity advances every tick, Processes stays steady.
        for i in 1..20u64 {
            let p1_cpu = if i == 5 { 100.0 } else { 0.0 };
            s.apply_monitor_status(MachineTab::Local, MonitorStatus {
                running: true,
                seq: 1 + i,
                sample: Some(make(1_000 + i as i64 * 100, p1_cpu, 20.0, 200 + i * 10, true)),
                ..Default::default()
            });
            assert_eq!(s.local.mon.display_revision, 1 + i);
            assert_eq!(s.local.mon.process_display_revision, 1);
            assert_eq!(Arc::as_ptr(s.local.mon.process_sample.as_ref().unwrap()), initial_ptr);
        }

        // Once the minimum process interval elapses, the 20th tick publishes the
        // 2-second averaged CPU and latest process list / memory.
        s.local.mon.last_process_display =
            Some(std::time::Instant::now() - Duration::from_millis(PROCESS_MIN_REFRESH_MS));
        s.apply_monitor_status(MachineTab::Local, MonitorStatus {
            running: true,
            seq: 21,
            sample: Some(make(3_000, 0.0, 20.0, 999, false)),
            ..Default::default()
        });
        assert_eq!(s.local.mon.display_revision, 21);
        assert_eq!(s.local.mon.process_display_revision, 2);
        let shown = s.local.mon.process_sample.as_ref().unwrap();
        assert_eq!(shown.processes.len(), 2, "exited process disappears from the refreshed list");
        let spiky = shown.processes.iter().find(|p| p.pid == 1).unwrap();
        let steady = shown.processes.iter().find(|p| p.pid == 2).unwrap();
        assert!((spiky.cpu_pct - 5.0).abs() < 0.02, "100% for 1 of 20 ticks averages to 5%, got {}", spiky.cpu_pct);
        assert!((steady.cpu_pct - 20.0).abs() < 0.02, "steady 20% stays 20%, got {}", steady.cpu_pct);
        assert_eq!(steady.mem_bytes, 999, "memory uses the latest reading");
    }

    #[test]
    fn slow_activity_refresh_keeps_processes_in_lockstep_including_poll_activity() {
        let mut s = AppState::default();
        s.active_tab = ViewTab::Activity;
        s.local.monitor_running = true;
        s.settings.activity_refresh_ms = 2_500;

        let update = |seq: u64, cpu: f32| MonitorStatus {
            running: true,
            seq,
            sample: Some(Arc::new(MonitorSample {
                timestamp_ms: seq as i64 * 1_000,
                processes: vec![proc(1, "worker", "you", cpu, 500)],
                ..Default::default()
            })),
            ..Default::default()
        };

        s.apply_monitor_status(MachineTab::Local, update(1, 5.0));
        s.apply_monitor_status(MachineTab::Local, update(2, 10.0));
        s.apply_monitor_status(MachineTab::Local, update(3, 30.0));
        assert_eq!(s.local.mon.display_revision, 1);
        assert_eq!(s.local.mon.process_display_revision, 1);

        let mut tx = rune::Tx::default();
        s.local.mon.last_display = Some(std::time::Instant::now() - Duration::from_millis(2_500));
        assert!(s.poll_activity(&mut tx));
        assert_eq!(s.local.mon.display_revision, 2);
        assert_eq!(s.local.mon.process_display_revision, 2);
        let worker = &s.local.mon.process_sample.as_ref().unwrap().processes[0];
        assert!((worker.cpu_pct - 20.0).abs() < 0.02, "expected 20%, got {}", worker.cpu_pct);
    }

    #[test]
    fn completed_action_refreshes_processes_on_next_sample() {
        let mut s = AppState::default();
        s.local.monitor_running = true;
        s.settings.activity_refresh_ms = 100;
        s.apply_monitor_status(MachineTab::Local, MonitorStatus {
            running: true,
            seq: 1,
            sample: Some(Arc::new(sample())),
            ..Default::default()
        });
        assert_eq!(s.local.mon.process_display_revision, 1);

        s.local.mon.pending.push((7, "Ending beta…".into()));
        s.apply_monitor_status(MachineTab::Local, MonitorStatus {
            running: true,
            seq: 1,
            sample: Some(Arc::new(sample())),
            results: vec![ActionResult { id: Some(7), ok: true, message: "Ended beta.".into() }],
            ..Default::default()
        });
        s.apply_monitor_status(MachineTab::Local, MonitorStatus {
            running: true,
            seq: 2,
            sample: Some(Arc::new(MonitorSample {
                timestamp_ms: 1_100,
                processes: vec![proc(2, "Alpha", "alice", 5.0, 300)],
                ..Default::default()
            })),
            ..Default::default()
        });
        assert_eq!(s.local.mon.process_display_revision, 2);
        assert_eq!(s.local.mon.process_sample.as_ref().unwrap().processes.len(), 1);
    }

    #[test]
    fn process_window_handles_untimed_and_gap_samples() {
        let mut w = ProcessWindow::default();
        let untimed = |cpu: f32| Arc::new(MonitorSample {
            processes: vec![proc(1, "a", "u", cpu, 1)],
            ..Default::default()
        });
        w.push(&untimed(10.0));
        w.push(&untimed(30.0));
        let avg = w.take_averaged().unwrap();
        assert!((avg.processes[0].cpu_pct - 20.0).abs() < 0.02);

        let timed = |t: i64, cpu: f32| Arc::new(MonitorSample {
            timestamp_ms: t,
            processes: vec![proc(1, "a", "u", cpu, 1)],
            ..Default::default()
        });
        w.clear_all();
        w.note_timestamp(1_000);
        w.push(&timed(2_000, 100.0));
        // A >15s gap discards stale earlier samples from before the gap.
        w.push(&timed(30_000, 12.0));
        let after_gap = w.take_averaged().unwrap();
        assert!((after_gap.processes[0].cpu_pct - 12.0).abs() < 0.02);
    }
}
