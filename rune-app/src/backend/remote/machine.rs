//! One SSH server the app works with (the server half of `machine.go`, `job.go`,
//! `search_job.go`, `monitor.go` and `open.go`'s state). Each server has its own connection,
//! scan, searches, download and monitor, so work on one never disturbs another.

use super::tree::RemoteTree;
use super::util::Hook;
use super::{CancelToken, RemoteProgress, SCAN_CANCELLED, ScanOptions, clean_remote_path, scan_into};
use crate::backend::monitor::{MonitorAction, MonitorSession, MonitorStatus, MonitorTarget, ProtoTransport, RemoteConnector, SampleHook};
use crate::backend::search::{Query, QueryResult};
use crate::backend::sshc::{self, Connection, HostKeyCheck, Session, Trust};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

/// Where connecting to the server stands.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ConnectPhase {
    /// Nothing started yet (or the host key was rejected).
    #[default]
    Idle,
    /// Asking `ssh -G` for the SSH config.
    Resolving,
    /// Reading the server's host key.
    CheckingHostKey,
    /// The key is new or changed: the UI asks, then calls
    /// [`RemoteMachine::trust_host_key`] or [`RemoteMachine::reject_host_key`].
    HostKey(HostKeyCheck),
    /// Authenticating.
    Connecting,
    /// The session is open.
    Connected,
    /// Connecting failed; the message is for the user.
    Failed(String),
}

/// Where the scan stands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ScanPhase {
    #[default]
    Idle,
    /// Resolving, checking the host key or connecting (see [`ConnectPhase`]).
    Connecting,
    /// Waiting for the user to trust the host key; it resumes on trust.
    WaitingForHostKey,
    Scanning,
    Done,
    Failed,
    Cancelled,
}

/// A scan's state for the UI (Go's `ScanStatus`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScanStatus {
    pub phase: ScanPhase,
    pub running: bool,
    pub cancelling: bool,
    pub cancelled: bool,
    pub error: String,
    pub progress: RemoteProgress,
    pub root_path: String,
    /// "remote-native", "remote", "shell" or "sftp".
    pub mode: String,
    pub files: u64,
    pub size: i64,
    /// The first five problems.
    pub errors: Vec<String>,
    pub error_count: usize,
    pub skipped: Vec<String>,
    pub notes: Vec<String>,
    pub seconds: f64,
    /// The results moved from memory to the cache file.
    pub on_disk: bool,
    /// The user cleared the results.
    pub cleared: bool,
}

impl ScanStatus {
    /// The footer Go's page shows for finished results, with `count` and `size`
    /// formatting numbers and byte sizes the UI's way.
    pub fn footer(&self, count: impl Fn(u64) -> String, size: impl Fn(i64) -> String) -> String {
        let mut foot = format!("{} files · {} {}", count(self.files), size(self.size), mode_note(&self.mode));
        if !self.skipped.is_empty() {
            foot.push_str(&format!(" · Skipped {}", self.skipped.join(", ")));
        }
        if !self.errors.is_empty() {
            foot.push_str(&format!(" · {}", self.errors.iter().take(2).cloned().collect::<Vec<_>>().join("; ")));
        }
        foot
    }
}

/// What the page's footer says about how a server scan counted sizes.
pub fn mode_note(mode: &str) -> &'static str {
    match mode {
        "sftp" => "(file sizes, listed over SFTP)",
        "remote-native" => "on disk · aggregated on the server by the fast scanner",
        "remote" => "on disk · aggregated on the server",
        _ => "on disk · streamed from the server",
    }
}

/// Everything about the server the UI polls.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MachineStatus {
    /// The history key, user@host:port, once resolved (else as entered).
    pub machine: String,
    pub connection: ConnectPhase,
    pub scan: ScanStatus,
}

/// A search's state (Go's `SearchStatus`): the result for query number `seq`.
#[derive(Debug, Clone, Default)]
pub struct SearchStatus {
    pub seq: u64,
    pub result: Option<QueryResult>,
    pub error: String,
}

/// A download's state (the download part of Go's `OpenStatus`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DownloadStatus {
    pub seq: u64,
    pub running: bool,
    /// The file on the server.
    pub path: String,
    pub done: u64,
    pub total: u64,
    /// The copy on this computer once finished; open it with
    /// [`crate::backend::open::open_default`].
    pub local: Option<PathBuf>,
    pub cancelled: bool,
    pub error: String,
}

#[derive(Default)]
struct Pending {
    scan: Option<ScanOptions>,
    monitor: bool,
}

#[derive(Default)]
struct State {
    phase: ConnectPhase,
    machine: String,
    scan: ScanStatus,
    scan_cancel: Option<CancelToken>,
    scan_gen: u64,
    tree: Option<Arc<RemoteTree>>,
    pending: Pending,
    search: SearchState,
    download: DownloadState,
}

#[derive(Default)]
struct SearchState {
    seq: u64,
    pending: Option<(u64, Query)>,
    busy: bool,
    cancel: Option<Arc<AtomicBool>>,
    status: SearchStatus,
}

#[derive(Default)]
struct DownloadState {
    status: DownloadStatus,
    cancel: Option<Arc<AtomicBool>>,
    done: Arc<AtomicU64>,
    total: Arc<AtomicU64>,
}

struct Inner {
    entered: Connection,
    resolved: Mutex<Option<Connection>>,
    session: Mutex<Option<Session>>,
    connecting: Mutex<()>,
    state: Mutex<State>,
    search_done: Condvar,
    monitor: Arc<MonitorSession>,
    /// Called with every monitor sample (the UI records them in the history).
    sample_hook: Mutex<Option<SampleHook>>,
}

/// Why no session could be had.
enum NoSession {
    /// The host key is new or changed; the UI was asked.
    Trust,
    Cancelled,
    Failed(String),
}

/// One SSH server: its connection, scan, searches, download and monitor. Cheap to clone;
/// clones share everything. All methods return at once; work runs on threads and is polled
/// through [`RemoteMachine::status`], [`RemoteMachine::search_status`],
/// [`RemoteMachine::download_status`] and [`RemoteMachine::monitor_status`].
#[derive(Clone)]
pub struct RemoteMachine {
    inner: Arc<Inner>,
}

impl RemoteMachine {
    /// A server reached with `c` (as the user entered it; aliases are resolved with
    /// `ssh -G` when connecting). Credentials stay in memory only.
    pub fn new(c: Connection) -> RemoteMachine {
        let machine = crate::backend::history::remote_key(&c.user, &c.host, &c.port);
        RemoteMachine {
            inner: Arc::new(Inner {
                entered: c,
                resolved: Mutex::new(None),
                session: Mutex::new(None),
                connecting: Mutex::new(()),
                state: Mutex::new(State { machine, ..Default::default() }),
                search_done: Condvar::new(),
                monitor: Arc::new(MonitorSession::new()),
                sample_hook: Mutex::new(None),
            }),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The connection and scan state.
    pub fn status(&self) -> MachineStatus {
        let st = self.state();
        let mut scan = st.scan.clone();
        if scan.running {
            if let Some(t) = &st.tree {
                let (size, files) = t.totals();
                scan.size = size;
                scan.files = files;
            }
        }
        MachineStatus { machine: st.machine.clone(), connection: st.phase.clone(), scan }
    }

    /// The scan's completion percentage (0..=99) when the server knows how many entries to
    /// expect, read without cloning [`ScanStatus`].
    pub fn scan_pc(&self) -> Option<u32> {
        let st = self.state();
        let p = &st.scan.progress;
        (p.expected > 0).then(|| ((100 * p.entries) / p.expected).min(99) as u32)
    }

    /// The scan's results (also while it runs, for partial views), or None.
    pub fn tree(&self) -> Option<Arc<RemoteTree>> {
        self.state().tree.clone()
    }

    /// The open SSH session, if connected.
    pub fn session(&self) -> Option<Session> {
        self.inner.session.lock().unwrap().clone().filter(|s| !s.is_closed())
    }

    fn set_phase(&self, p: ConnectPhase) {
        self.state().phase = p;
    }

    /// Returns the open session, or resolves, checks the host key and connects.
    fn ensure_session(&self, cancel: &CancelToken) -> Result<Session, NoSession> {
        let _one = self.inner.connecting.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = self.session() {
            return Ok(s);
        }
        if cancel.is_cancelled() {
            return Err(NoSession::Cancelled);
        }
        let resolved = { self.inner.resolved.lock().unwrap().clone() };
        let mut c = match resolved {
            Some(c) => c,
            None => {
                self.set_phase(ConnectPhase::Resolving);
                let c = sshc::resolve(&self.inner.entered).map_err(|e| self.fail(e))?;
                {
                    let mut st = self.state();
                    st.machine = crate::backend::history::remote_key(&c.user, &c.host, &c.port);
                }
                *self.inner.resolved.lock().unwrap() = Some(c.clone());
                c
            }
        };
        let flag = Arc::new(AtomicBool::new(false));
        let _hook = {
            let f = flag.clone();
            Hook::new(cancel, move || f.store(true, Ordering::SeqCst))
        };
        self.set_phase(ConnectPhase::CheckingHostKey);
        let check = match sshc::host_key_status_cancellable(&c, Some(&flag)) {
            Ok(k) => k,
            Err(_) if cancel.is_cancelled() => return Err(self.cancelled()),
            Err(e) => return Err(self.fail(e)),
        };
        if check.trust != Trust::Known {
            self.set_phase(ConnectPhase::HostKey(check));
            return Err(NoSession::Trust);
        }
        c.fingerprint = check.fingerprint.clone();
        self.set_phase(ConnectPhase::Connecting);
        let session = match Session::connect_cancellable(&c, Some(&flag)) {
            Ok(s) => s,
            Err(_) if cancel.is_cancelled() => return Err(self.cancelled()),
            Err(e) => return Err(self.fail(e)),
        };
        *self.inner.session.lock().unwrap() = Some(session.clone());
        self.set_phase(ConnectPhase::Connected);
        Ok(session)
    }

    fn fail(&self, e: String) -> NoSession {
        self.set_phase(ConnectPhase::Failed(e.clone()));
        NoSession::Failed(e)
    }

    fn cancelled(&self) -> NoSession {
        self.set_phase(ConnectPhase::Idle);
        NoSession::Cancelled
    }

    /// Trusts the key [`ConnectPhase::HostKey`] shows ("Trust once" with `always = false`,
    /// "Always trust" with `true`) and resumes the scan and monitor that were waiting.
    pub fn trust_host_key(&self, always: bool) -> Result<(), String> {
        let (scan, monitor) = {
            let mut st = self.state();
            let ConnectPhase::HostKey(check) = st.phase.clone() else {
                return Err("No host key is waiting to be trusted.".into());
            };
            sshc::trust_host_key(&check, always)?;
            st.phase = ConnectPhase::Idle;
            let p = std::mem::take(&mut st.pending);
            if p.scan.is_some() {
                st.scan.running = false;
            }
            (p.scan, p.monitor)
        };
        if let Some(opts) = scan {
            self.start_scan(opts)?;
        }
        if monitor {
            self.start_monitor();
        }
        Ok(())
    }

    /// Declines the key: nothing connects, and what was waiting is dropped.
    pub fn reject_host_key(&self) {
        let mut st = self.state();
        st.phase = ConnectPhase::Idle;
        if std::mem::take(&mut st.pending).scan.is_some() {
            st.scan = ScanStatus { phase: ScanPhase::Failed, error: sshc::HOST_KEY_NOT_TRUSTED.into(), ..Default::default() };
        }
    }

    /// Starts scanning `opts.path` (replacing earlier results). Returns at once; fails only
    /// for a bad path or a scan already running.
    pub fn start_scan(&self, mut opts: ScanOptions) -> Result<(), String> {
        let root = clean_remote_path(&opts.path)?;
        opts.path = root.clone();
        let tree = RemoteTree::new(&root);
        let cancel = CancelToken::new();
        let (generation, old) = {
            let mut st = self.state();
            if st.scan.running {
                tree.close();
                return Err("A scan is already running.".into());
            }
            st.scan_gen += 1;
            st.scan_cancel = Some(cancel.clone());
            st.scan = ScanStatus { phase: ScanPhase::Connecting, running: true, root_path: root.clone(), ..Default::default() };
            (st.scan_gen, st.tree.replace(tree.clone()))
        };
        if let Some(old) = old {
            old.close();
        }
        let me = self.clone();
        std::thread::Builder::new()
            .name("remote-scan".into())
            .spawn(move || me.run_scan(generation, opts, tree, cancel))
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn run_scan(&self, generation: u64, opts: ScanOptions, tree: Arc<RemoteTree>, cancel: CancelToken) {
        let started = Instant::now();
        let session = match self.ensure_session(&cancel) {
            Ok(s) => s,
            Err(why) => {
                let mut st = self.state();
                if st.scan_gen != generation {
                    return;
                }
                st.scan_cancel = None;
                match why {
                    NoSession::Trust => {
                        st.scan.phase = ScanPhase::WaitingForHostKey;
                        st.pending.scan = Some(opts);
                    }
                    NoSession::Cancelled => {
                        st.scan = ScanStatus { phase: ScanPhase::Cancelled, cancelled: true, error: SCAN_CANCELLED.into(), root_path: opts.path, ..Default::default() };
                    }
                    NoSession::Failed(e) => {
                        st.scan = ScanStatus { phase: ScanPhase::Failed, error: e, root_path: opts.path, ..Default::default() };
                    }
                }
                return;
            }
        };
        {
            let mut st = self.state();
            if st.scan_gen == generation {
                st.scan.phase = ScanPhase::Scanning;
            }
        }
        let me = self.clone();
        let report = move |p: &RemoteProgress| {
            let mut st = me.state();
            if st.scan_gen == generation && st.scan.running {
                st.scan.progress = p.clone();
            }
        };
        let (result, err) = scan_into(&session, &opts, &tree, Some(&report), &cancel);
        if err.is_err() {
            tree.mark_root_incomplete();
        }
        let (size, files) = tree.totals();
        let mut s = ScanStatus {
            phase: ScanPhase::Done,
            root_path: opts.path.clone(),
            mode: result.mode,
            errors: result.errors.into_iter().take(5).collect(),
            error_count: result.error_count,
            skipped: result.skipped,
            notes: result.notes,
            seconds: started.elapsed().as_secs_f64(),
            files,
            size,
            ..Default::default()
        };
        if let Err(e) = err {
            s.phase = ScanPhase::Failed;
            if e == SCAN_CANCELLED {
                s.phase = ScanPhase::Cancelled;
                s.cancelled = true;
            }
            s.error = e;
        }
        {
            let mut st = self.state();
            if st.scan_gen != generation {
                drop(st);
                tree.close();
                return;
            }
            s.progress = st.scan.progress.clone();
            st.scan_cancel = None;
            st.scan = s;
        }
        // The finished tree no longer changes, so move it out of memory. The window can
        // already browse it meanwhile; views switch to the file once it is written.
        if let Ok(true) = tree.release_memory() {
            let mut st = self.state();
            if st.scan_gen == generation && !st.scan.running {
                st.scan.on_disk = true;
            }
        }
    }

    /// Stops a running scan; the command on the server is stopped too. Partial results are
    /// kept and marked incomplete. A scan waiting for the host key is dropped.
    pub fn cancel_scan(&self) {
        let mut st = self.state();
        if st.pending.scan.take().is_some() {
            st.scan = ScanStatus { phase: ScanPhase::Cancelled, cancelled: true, error: SCAN_CANCELLED.into(), ..Default::default() };
            return;
        }
        if st.scan.running {
            st.scan.cancelling = true;
            if let Some(c) = &st.scan_cancel {
                c.cancel();
            }
        }
    }

    /// Forgets the scan's results (closing a report kept on the server).
    pub fn clear_results(&self) -> Result<(), String> {
        let tree = {
            let mut st = self.state();
            if st.scan.running {
                return Err("Stop the scan before clearing its results.".into());
            }
            st.scan = ScanStatus { cleared: true, ..Default::default() };
            st.tree.take()
        };
        if let Some(t) = tree {
            t.close();
        }
        Ok(())
    }

    // -- Searching -------------------------------------------------------------------------

    /// Searches the results as the user types: replaces a waiting search and stops a running
    /// local one. Poll [`RemoteMachine::search_status`] for the result numbered as returned.
    pub fn start_search(&self, q: Query) -> Result<u64, String> {
        if q.text.len() > 1000 || q.exts.len() > 50 {
            return Err("The search is too long.".into());
        }
        let mut st = self.state();
        st.search.seq += 1;
        let seq = st.search.seq;
        st.search.pending = Some((seq, q));
        if let Some(c) = &st.search.cancel {
            c.store(true, Ordering::SeqCst);
        }
        if !st.search.busy {
            st.search.busy = true;
            let me = self.clone();
            std::thread::Builder::new().name("remote-search".into()).spawn(move || me.run_searches()).map_err(|e| e.to_string())?;
        }
        self.inner.search_done.notify_all();
        Ok(seq)
    }

    fn run_searches(&self) {
        loop {
            let (seq, q, cancel, tree, running) = {
                let mut st = self.state();
                let Some((seq, q)) = st.search.pending.take() else {
                    st.search.busy = false;
                    return;
                };
                let cancel = Arc::new(AtomicBool::new(false));
                st.search.cancel = Some(cancel.clone());
                (seq, q, cancel, st.tree.clone(), st.scan.running)
            };
            let result = match tree {
                None => Err("No scan results yet.".to_string()),
                Some(_) if running => Err("Search is available when the scan finishes.".to_string()),
                Some(t) => t.search(&q, Some(&cancel)),
            };
            let mut st = self.state();
            st.search.cancel = None;
            if st.search.pending.is_none() || seq == st.search.seq {
                st.search.status = match result {
                    Ok(r) => SearchStatus { seq, result: Some(r), error: String::new() },
                    Err(e) => SearchStatus { seq, result: None, error: e },
                };
                self.inner.search_done.notify_all();
            }
        }
    }

    /// The latest search result.
    pub fn search_status(&self) -> SearchStatus {
        self.state().search.status.clone()
    }

    /// Waits until search `seq` finishes (or is superseded), or until `cancel_check()`
    /// returns true. Avoids cloning `QueryResult` while waiting.
    pub fn wait_search(&self, seq: u64, cancel_check: impl Fn() -> bool) -> Option<SearchStatus> {
        let mut st = self.state();
        loop {
            if st.search.status.seq == seq {
                return Some(st.search.status.clone());
            }
            if st.search.status.seq > seq || cancel_check() {
                return None;
            }
            let (guard, _) = self
                .inner
                .search_done
                .wait_timeout(st, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
        }
    }

    // -- Downloads -------------------------------------------------------------------------

    /// Copies a server file that [`RemoteTree::open`] allowed (`needs_download`) to this
    /// computer, after the user confirmed. Poll [`RemoteMachine::download_status`]; its
    /// `local` path is then opened with [`crate::backend::open::open_default`].
    pub fn start_download(&self, remote_path: &str) -> Result<u64, String> {
        let tree = self.tree().ok_or("No scan results yet.")?;
        let mut st = self.state();
        if st.download.status.running {
            let name = st.download.status.path.rsplit('/').next().unwrap_or("").to_string();
            return Err(format!("{name} is still downloading. Cancel it first."));
        }
        let seq = st.download.status.seq + 1;
        let cancel = Arc::new(AtomicBool::new(false));
        let (done, total) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        st.download = DownloadState {
            status: DownloadStatus { seq, running: true, path: remote_path.to_string(), ..Default::default() },
            cancel: Some(cancel.clone()),
            done: done.clone(),
            total: total.clone(),
        };
        drop(st);
        let me = self.clone();
        let path = remote_path.to_string();
        std::thread::Builder::new()
            .name("remote-download".into())
            .spawn(move || {
                let r = tree.download(&path, &cancel, &done, &total);
                let mut st = me.state();
                if st.download.status.seq != seq {
                    return;
                }
                let s = &mut st.download.status;
                s.running = false;
                s.done = done.load(Ordering::Relaxed);
                s.total = total.load(Ordering::Relaxed);
                match r {
                    Ok(local) => s.local = Some(local),
                    Err(_) if cancel.load(Ordering::Relaxed) => s.cancelled = true,
                    Err(e) => s.error = e,
                }
                st.download.cancel = None;
            })
            .map_err(|e| e.to_string())?;
        Ok(seq)
    }

    /// The download's progress.
    pub fn download_status(&self) -> DownloadStatus {
        let st = self.state();
        let mut s = st.download.status.clone();
        if s.running {
            s.done = st.download.done.load(Ordering::Relaxed);
            s.total = st.download.total.load(Ordering::Relaxed);
        }
        s
    }

    /// Stops the download and removes the partial copy.
    pub fn cancel_download(&self) {
        if let Some(c) = &self.state().download.cancel {
            c.store(true, Ordering::SeqCst);
        }
    }

    // -- Monitor ---------------------------------------------------------------------------

    /// Starts monitoring the server on its own channel of the session, reconnecting as
    /// [`MonitorSession`] decides. Returns at once; a new host key first waits for
    /// [`RemoteMachine::trust_host_key`].
    pub fn start_monitor(&self) {
        let me = self.clone();
        let _ = std::thread::Builder::new().name("remote-monitor-start".into()).spawn(move || {
            let cancel = CancelToken::new();
            match me.ensure_session(&cancel) {
                Ok(_) => {}
                Err(NoSession::Trust) => {
                    me.state().pending.monitor = true;
                    return;
                }
                Err(_) => return,
            }
            let machine = me.state().machine.clone();
            let weak: Weak<Inner> = Arc::downgrade(&me.inner);
            let connect: RemoteConnector = Arc::new(move |cancel: &CancelToken| {
                let inner = weak.upgrade().ok_or("The server was closed.")?;
                let m = RemoteMachine { inner };
                let session = match m.ensure_session(cancel) {
                    Ok(s) => s,
                    Err(NoSession::Trust) => return Err(sshc::HOST_KEY_NOT_TRUSTED.into()),
                    Err(NoSession::Cancelled) => return Err(sshc::CANCELLED.into()),
                    Err(NoSession::Failed(e)) => return Err(e),
                };
                monitor_transport(&session)
            });
            let mut target = MonitorTarget::remote(&machine, connect);
            if let Some(hook) = me.inner.sample_hook.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                target = target.with_sample_hook(hook);
            }
            me.inner.monitor.start(target);
        });
    }

    /// Sets the hook the monitor calls with every sample, from the next
    /// [`RemoteMachine::start_monitor`] on.
    pub fn set_sample_hook(&self, hook: SampleHook) {
        *self.inner.sample_hook.lock().unwrap_or_else(|e| e.into_inner()) = Some(hook);
    }

    /// The monitor session, for UI code that polls and sends actions to it directly. It is
    /// the same session [`RemoteMachine::start_monitor`] starts.
    pub fn monitor_session(&self) -> Arc<MonitorSession> {
        self.inner.monitor.clone()
    }

    /// Stops the monitor.
    pub fn stop_monitor(&self) {
        self.state().pending.monitor = false;
        self.inner.monitor.stop();
    }

    /// The monitor's state and latest sample.
    pub fn monitor_status(&self) -> MonitorStatus {
        self.inner.monitor.status()
    }

    /// Sends an action to the monitor (End or Force end a process, free memory). The
    /// action's `password` is the sudo password for this one action; it is never stored.
    pub fn monitor_action(&self, a: MonitorAction) -> Result<(), String> {
        self.inner.monitor.action(a)
    }

    /// Stops everything and closes the connection.
    pub fn close(&self) {
        self.cancel_scan();
        self.cancel_download();
        self.inner.monitor.stop();
        let tree = self.state().tree.take();
        if let Some(t) = tree {
            t.close();
        }
        if let Some(s) = self.inner.session.lock().unwrap().take() {
            s.close();
        }
    }
}

/// Opens a channel running the monitor script on `session`.
pub(crate) fn monitor_transport(session: &Session) -> Result<ProtoTransport, String> {
    let mut ch = session.exec(&crate::backend::monitor_proto::remote_command())?;
    let reader = ch.take_stdout().ok_or("ssh: no output")?;
    let writer = ch.take_stdin().ok_or("ssh: no input")?;
    let canceller = ch.canceller();
    Ok(ProtoTransport { reader: Box::new(reader), writer: Box::new(writer), abort: Arc::new(move || canceller.cancel()) })
}

#[cfg(test)]
impl RemoteMachine {
    /// The connection as entered (tests).
    pub(crate) fn entered_for_tests(&self) -> Connection {
        self.inner.entered.clone()
    }
}
