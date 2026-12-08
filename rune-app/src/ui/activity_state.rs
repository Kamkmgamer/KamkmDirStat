//! State and logic of the Activity tab, a port of the original's `ui/monitor.js`.
//!
//! Each machine (this computer and the SSH server) has its own [`MonitorView`] inside its
//! [`MachineWorkspace`]: a [`MonitorSession`] that samples on its own threads, a poller thread
//! that wakes the UI when the session's status changes, the connection text, the notice bar and
//! the actions waiting for an answer. The session records every sample in the history through
//! its sample hook. Switching machines never stops the other one's monitor.
//!
//! The SSH server's monitor is started by [`AppState::start_remote_monitor`] with the system
//! `ssh` command; other code can attach its own with [`AppState::start_monitor_target`] (a
//! target to start, the history hook is added) or [`AppState::attach_monitor_session`] (a
//! session already running).

use crate::backend::history::HistoryStore;
use crate::backend::monitor::{
    MonitorAction, MonitorHello, MonitorSample, MonitorSession, MonitorStatus, MonitorTarget, ProcessSample,
    ProtoTransport, RemoteConnector, SampleHook,
};
use crate::format::format_bytes;
use crate::ui::activity_layout::DashState;
use crate::ui::state::{AppState, MachineTab, MachineWorkspace, ProcSortCol};
use rune::TextEdit;
use std::cmp::Ordering as CmpOrdering;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
    /// The dashboard's laid-out rectangle in window points.
    pub dash_rect: [f32; 4],
    pub drag: Option<crate::ui::activity::CardDrag>,
    pub resize: Option<crate::ui::activity::CardResize>,
    /// The sparkline and sample index under the pointer.
    pub spark_hover: Option<(&'static str, usize)>,
    pub confirm: Option<MonitorConfirm>,
    pub password: TextEdit,
    pub next_action_id: i64,
}

impl ActivityUi {
    pub fn new(saved: &crate::settings::ActivityLayout) -> Self {
        ActivityUi {
            dash: DashState::load(saved),
            dash_rect: [0.0; 4],
            drag: None,
            resize: None,
            spark_hover: None,
            confirm: None,
            password: TextEdit::default(),
            next_action_id: 0,
        }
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
pub fn sorted_processes<'a>(sample: &'a MonitorSample, filter: &str, sort: ProcSortCol, desc: bool) -> Vec<&'a ProcessSample> {
    let q = filter.trim().to_lowercase();
    let mut list: Vec<&ProcessSample> = sample
        .processes
        .iter()
        .filter(|p| {
            q.is_empty()
                || p.name.to_lowercase().contains(&q)
                || p.pid.to_string() == q
                || p.user.to_lowercase().contains(&q)
                || p.cmd.to_lowercase().contains(&q)
        })
        .collect();
    let dir = |o: CmpOrdering| if desc { o.reverse() } else { o };
    list.sort_by(|a, b| {
        let primary = match sort {
            ProcSortCol::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            ProcSortCol::Pid => a.pid.cmp(&b.pid),
            ProcSortCol::User => a.user.to_lowercase().cmp(&b.user.to_lowercase()).then_with(|| a.user.cmp(&b.user)),
            ProcSortCol::Cpu => a.cpu_pct.partial_cmp(&b.cpu_pct).unwrap_or(CmpOrdering::Equal),
            ProcSortCol::Memory => a.mem_bytes.cmp(&b.mem_bytes),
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
        s.proc_sort_desc = !matches!(col, ProcSortCol::Name | ProcSortCol::User | ProcSortCol::Pid);
    }
}

/// The average use of the GPUs that report it (Go: `gpuAverage`).
pub fn gpu_average(s: &MonitorSample) -> Option<f32> {
    let known: Vec<f32> = s.gpus.iter().filter_map(|g| g.util).collect();
    if known.is_empty() { None } else { Some(known.iter().sum::<f32>() / known.len() as f32) }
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

/// The ssh command that runs the monitor script on a server, as `SshConfig` connects.
pub fn ssh_connector(cfg: &crate::backend::ssh::SshConfig) -> RemoteConnector {
    let cfg = cfg.clone();
    Arc::new(move |_cancel| {
        let mut cmd = std::process::Command::new("ssh");
        cmd.args(["-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=15", "-o", "StrictHostKeyChecking=accept-new"]);
        if !cfg.port.trim().is_empty() {
            cmd.args(["-p", cfg.port.trim()]);
        }
        if !cfg.key_file.trim().is_empty() {
            cmd.args(["-i", cfg.key_file.trim()]);
        }
        cmd.arg(cfg.target_spec()).arg(crate::backend::monitor_proto::remote_command());
        cmd.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = cmd.spawn().map_err(|e| format!("Could not run ssh: {e}"))?;
        let reader = Box::new(child.stdout.take().ok_or("Could not read from ssh.")?);
        let writer = Box::new(child.stdin.take().ok_or("Could not write to ssh.")?);
        let child = Arc::new(Mutex::new(child));
        Ok(ProtoTransport {
            reader,
            writer,
            abort: Arc::new(move || {
                if let Ok(mut c) = child.lock() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }),
        })
    })
}

/// The sample hook that records every sample, with its full process list, in the history.
pub fn history_hook(store: &HistoryStore) -> SampleHook {
    let store = store.clone();
    Arc::new(move |machine: &str, sample: &MonitorSample| store.record(machine, sample))
}

impl AppState {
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
        self.follow_monitor_machine(which);
        let Some(handle) = self.handle.clone() else { return };
        let generation = self.ws(which).mon.generation.clone();
        let _ = std::thread::Builder::new().name("monitor-poll".into()).spawn(move || {
            let mut last = None;
            let mut fast = true;
            loop {
                // Poll often until the first figures arrive, then a few times a second.
                std::thread::sleep(Duration::from_millis(if fast { 100 } else { 250 }));
                if generation.load(Ordering::SeqCst) != token {
                    return;
                }
                let st = session.status();
                fast = st.sample.is_none() && st.running;
                let sig = signature(&st);
                if last.as_ref() != Some(&sig) {
                    last = Some(sig);
                    handle.update(move |s, _| s.poll_monitor(which, token));
                }
                if !st.running {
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

    /// Monitors the SSH server in the connection form, over the system ssh command.
    pub fn start_remote_monitor(&mut self) {
        self.sync_ssh_from_edits();
        let cfg = self.ssh.clone();
        if cfg.host.trim().is_empty() {
            self.remote.monitor_error = Some("Enter an SSH host first.".into());
            self.remote.mon.sub = "Enter an SSH host first.".into();
            return;
        }
        let target = MonitorTarget::remote(&cfg.machine_key(), ssh_connector(&cfg));
        self.start_monitor_target(MachineTab::Remote, target, &cfg.target_spec());
    }

    pub fn stop_active_monitor(&mut self) {
        self.end_monitor(self.machine_tab, "Monitoring stopped. The last values are shown.", false);
    }

    /// Stops a machine's monitor; `text` becomes the line under its name (Go: `endMonitor`).
    pub fn end_monitor(&mut self, which: MachineTab, text: &str, error: bool) {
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
        let mut machine_changed = false;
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
            for r in &st.results {
                let Some(id) = r.id else { continue };
                if let Some(i) = mon.pending.iter().position(|(p, _)| *p == id) {
                    mon.pending.remove(i);
                    mon.notice(r.message.clone(), if r.ok { NoticeKind::Ok } else { NoticeKind::Error });
                }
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
                push_ring(&mut ws.monitor_ring, sample);
                ws.monitor_sample = Some(sample.clone());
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
            Ok(()) => std::process::exit(0),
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
    ring.push(s);
    if let Some(last) = ring.gpu.back_mut() {
        *last = gpu_average(s).unwrap_or(0.0).clamp(0.0, 100.0);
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
        let names = |v: Vec<&ProcessSample>| v.iter().map(|p| p.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(sorted_processes(&s, "", ProcSortCol::Cpu, true)), ["gamma", "Alpha", "beta"]);
        assert_eq!(names(sorted_processes(&s, "", ProcSortCol::Name, false)), ["Alpha", "beta", "gamma"]);
        assert_eq!(names(sorted_processes(&s, "", ProcSortCol::Pid, false)), ["Alpha", "beta", "gamma"]);
        assert_eq!(names(sorted_processes(&s, "", ProcSortCol::User, false)), ["Alpha", "gamma", "beta"]);
        assert_eq!(names(sorted_processes(&s, "", ProcSortCol::Memory, true)), ["Alpha", "beta", "gamma"]);
        // Filter by name, exact PID, or user.
        assert_eq!(names(sorted_processes(&s, "alp", ProcSortCol::Cpu, true)), ["Alpha"]);
        assert_eq!(names(sorted_processes(&s, "33", ProcSortCol::Cpu, true)), ["gamma"]);
        assert!(sorted_processes(&s, "3", ProcSortCol::Cpu, true).is_empty(), "PIDs match exactly");
        assert_eq!(names(sorted_processes(&s, "bob", ProcSortCol::Cpu, true)), ["gamma"]);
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
}
