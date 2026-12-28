//! The SSH server tab: connecting, the host key prompt, scanning the server, searching and
//! opening its files, and its monitor. A port of the server parts of the Go page's
//! `ui/storage.js` (`connect.onsubmit`, `begin`, `scanServer`, `pollScan`), `ui/open.js`
//! (copying a server file and opening it) and `ui/search.js`, on top of
//! [`RemoteMachine`], which does the work on its own threads.
//!
//! The flow is Go's: **Connect** resolves the host through the SSH config, reads the
//! server's host key and, for a key not yet trusted, asks (Trust once / Always trust /
//! Cancel, or a strong warning for a changed key). Once trusted, the server is monitored
//! and the Activity tab opens; its files are scanned only when the user asks with **Scan
//! files on …**. One SSH session per server is shared by the monitor, the scan, searches
//! and downloads. Passwords and passphrases stay in memory for this run only and are never
//! saved; the form's fields are emptied once the connection is made.
//!
//! A poller thread watches the [`RemoteMachine`] and wakes the UI when its state changes;
//! [`poll`] then takes the new state in. Without an app handle (tests, scenes) the caller
//! calls [`poll`] itself.

use crate::backend::open::{self, ConfirmKind, OpenAction, OpenStatus};
use crate::backend::remote::{ConnectPhase, MachineStatus, RemoteMachine, RemoteTree, ScanOptions, ScanPhase, ScanStatus};
use crate::backend::scanner::ScanProgress;
use crate::backend::search::{Query, QueryResult, TYPE_LIMIT, TypeStat};
use crate::backend::sshc::{Connection, HostKeyCheck, Trust};
use crate::format::{format_bytes, format_count};
use crate::ui::activity_state::history_hook;
use crate::ui::results::ScanResults;
use crate::ui::state::{AppState, MachineTab, ViewTab};
use crate::ui::storage_state::{self as st, ItemRef, PendingAction, Placeholder, StorageConfirm, StorageWs, ToastAction};
use rune::TextEdit;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub mod profiles;
pub mod transfers;

/// How the user signs in, as the Go form's Method list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthMethod {
    /// "SSH config and agent": the agent's keys and the config's identity files.
    #[default]
    Auto,
    Password,
    /// "Private key file", with its passphrase if it is encrypted.
    Key,
}

impl AuthMethod {
    pub const ALL: [AuthMethod; 3] = [AuthMethod::Auto, AuthMethod::Password, AuthMethod::Key];

    /// The label of the Go form's option.
    pub fn label(self) -> &'static str {
        match self {
            AuthMethod::Auto => "SSH config and agent",
            AuthMethod::Password => "Password",
            AuthMethod::Key => "Private key file",
        }
    }

    /// A shorter label for the segmented control in the narrow side panel.
    pub fn short_label(self) -> &'static str {
        match self {
            AuthMethod::Auto => "Agent",
            AuthMethod::Password => "Password",
            AuthMethod::Key => "Key file",
        }
    }

    fn wire(self) -> &'static str {
        match self {
            AuthMethod::Auto => "auto",
            AuthMethod::Password => "password",
            AuthMethod::Key => "key",
        }
    }
}

/// The host key question, as the Go page's `#trust` dialog.
#[derive(Debug, Clone)]
pub struct TrustPrompt {
    pub check: HostKeyCheck,
    /// user@host:port, as the dialog's Server line.
    pub target: String,
}

impl TrustPrompt {
    pub fn changed(&self) -> bool {
        self.check.trust == Trust::Changed
    }

    pub fn title(&self) -> &'static str {
        if self.changed() { "This server’s key has changed" } else { "Trust this server?" }
    }

    pub fn text(&self) -> &'static str {
        if self.changed() {
            "It is not the key you trusted before. That happens when a server is reinstalled, but it can also mean someone is intercepting the connection."
        } else {
            "This is the first connection to it from this computer. Nothing is sent until you choose."
        }
    }
}

/// A server file being copied to this computer.
#[derive(Debug, Clone)]
pub struct DownloadView {
    pub seq: u64,
    pub name: String,
    last_done: u64,
    last_at: Instant,
    rate: Option<f64>,
}

/// The status line of the side panel, as `status(text, error, busy)` in the Go page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatusLine {
    pub text: String,
    pub error: bool,
    pub busy: bool,
}

/// What the SSH server tab keeps beside the shared [`AppState`] fields (`ssh_host_edit`,
/// `ssh_user_edit`, `ssh_path_edit` and the scan switches in `ssh`).
#[derive(Default)]
pub struct ServerUi {
    pub parked: Vec<Parked>,
    pub history: Vec<RemoteScan>,
    pub profiles: profiles::Profiles,
    pub transfers: transfers::Transfers,
    pub port_edit: TextEdit,
    pub method: AuthMethod,
    pub password_edit: TextEdit,
    pub key_file_edit: TextEdit,
    pub passphrase_edit: TextEdit,
    /// The server connected to (or being connected to).
    pub machine: Option<RemoteMachine>,
    /// Resolving, checking the host key or waiting for the user to trust it.
    pub connecting: bool,
    /// The server is trusted and in use (Go's `serverConn`): its files can be scanned.
    pub connected: bool,
    /// user@host, with :port when it is not 22 (Go's `serverLabel`).
    pub who: String,
    /// The scan settings taken when connecting, as Go keeps them in `serverConn`.
    pub scan_opts: ScanOptions,
    pub trust: Option<TrustPrompt>,
    pub status: StatusLine,
    /// The monitor session is shown in the Activity tab.
    pub monitor_attached: bool,
    /// A scan was started and its end not yet taken in.
    pub scan_active: bool,
    /// Polls since the scan started, to redraw partial results every third one.
    tick: u32,
    pub download: Option<DownloadView>,
    /// The last server file copied to this computer.
    pub last_copy: Option<std::path::PathBuf>,
    /// Bumped to end the poller thread of an earlier machine.
    poll_gen: Arc<AtomicU64>,
}

// -----------------------------------------------------------------------------------------
// The form

/// The connection the form describes. The password and passphrase are only taken for the
/// method that uses them.
pub fn form_connection(s: &AppState) -> Connection {
    let f = &s.server;
    let key = f.method == AuthMethod::Key;
    Connection {
        host: s.ssh_host_edit.text.trim().to_string(),
        port: f.port_edit.text.trim().to_string(),
        user: s.ssh_user_edit.text.trim().to_string(),
        method: f.method.wire().into(),
        password: if f.method == AuthMethod::Password { f.password_edit.text.clone() } else { String::new() },
        key_file: if key { f.key_file_edit.text.trim().to_string() } else { String::new() },
        passphrase: if key { f.passphrase_edit.text.clone() } else { String::new() },
        ..Default::default()
    }
}

/// The scan settings of the form (the server report is always kept, as in Go).
pub fn form_scan_options(s: &AppState) -> ScanOptions {
    let path = s.ssh_path_edit.text.trim();
    ScanOptions {
        path: if path.is_empty() { "/".into() } else { path.to_string() },
        skip_virtual: s.ssh.stay_on_fs,
        server_report: true,
        server_helper: s.ssh.fast_helper,
    }
}

/// Checks the form before connecting, with the messages the Go app gives for the same
/// mistakes (the SSH layer checks them again).
pub fn validate(c: &Connection) -> Result<(), String> {
    let host = c.host.trim();
    if host.is_empty() || host.starts_with('-') || host.contains(['/', '\\', '\0', '\r', '\n', '\t', ' ']) {
        return Err("Enter a valid SSH host or config alias.".into());
    }
    if !c.port.is_empty() && !matches!(c.port.parse::<u16>(), Ok(p) if p > 0) {
        return Err("Enter a valid SSH port.".into());
    }
    match c.method.as_str() {
        "password" if c.password.is_empty() => Err("Enter an SSH password.".into()),
        "key" if c.key_file.is_empty() => Err("Enter a private key path.".into()),
        _ => Ok(()),
    }
}

/// user@host, with :port unless it is 22, from a history key user@host:port.
pub fn label_of(machine: &str) -> String {
    match machine.rsplit_once(':') {
        Some((base, "22")) => base.to_string(),
        _ => machine.to_string(),
    }
}

fn set_status(s: &mut AppState, text: impl Into<String>, error: bool, busy: bool) {
    let text = text.into();
    s.server.status = StatusLine { text: text.clone(), error, busy };
    if error {
        s.remote.scan_error = Some(text);
        s.remote.scan_status.clear();
    } else {
        s.remote.scan_error = None;
        s.remote.scan_status = text;
    }
}

/// Picks the sign-in method; the fields of the others are emptied, so no secret is kept
/// for a method not in use.
pub fn set_method(s: &mut AppState, m: AuthMethod) {
    s.server.method = m;
    if m != AuthMethod::Password {
        s.server.password_edit = TextEdit::default();
    }
    if m != AuthMethod::Key {
        s.server.passphrase_edit = TextEdit::default();
    }
}

fn clear_secrets(s: &mut AppState) {
    s.server.password_edit = TextEdit::default();
    s.server.passphrase_edit = TextEdit::default();
}

// -----------------------------------------------------------------------------------------
// Connecting

/// Connect: checks the form, then resolves the host, reads its key and, once it is
/// trusted, monitors the server.
pub fn connect(s: &mut AppState) {
    if s.server.connecting || s.server.scan_active || s.server.transfers.active() {
        return;
    }
    s.sync_ssh_from_edits();
    let c = form_connection(s);
    if let Err(e) = validate(&c) {
        set_status(s, e, true, false);
        return;
    }
    let opts = form_scan_options(s);
    if let Err(e) = crate::backend::remote::clean_remote_path(&opts.path) {
        set_status(s, e, true, false);
        return;
    }
    close_machine(s);
    reset_storage(s, None);
    s.server.profiles.bind_monitor(&c);
    let machine = RemoteMachine::new(c.clone());
    machine.set_sample_hook(history_hook(&s.history));
    machine.start_monitor();
    let who = label_of(&machine.status().machine);
    let sv = &mut s.server;
    sv.machine = Some(machine);
    sv.connecting = true;
    sv.connected = false;
    sv.who = who.clone();
    sv.scan_opts = opts;
    sv.trust = None;
    sv.monitor_attached = false;
    let mon = &mut s.remote.mon;
    mon.who = c.host.clone();
    mon.sub = "Connecting…".into();
    mon.notice = None;
    set_status(s, "Contacting server and checking its host key…", false, true);
    start_poller(s);
}

/// Closes the server connection when the app quits (`shell::shutdown`).
pub fn shutdown(s: &mut AppState) {
    for parked in s.server.parked.drain(..) {
        close_later(parked.machine);
    }
    close_machine(s);
}

pub struct Parked {
    pub machine: RemoteMachine,
    pub label: String,
    options: ScanOptions,
    storage: StorageWs,
    host: String,
    port: String,
    user: String,
}

pub struct RemoteScan {
    pub machine: String,
    pub path: String,
    pub mode: String,
    pub size: i64,
    pub at: i64,
    pub incomplete: bool,
}

pub fn switchable(s: &AppState) -> bool {
    !s.server.connecting
        && !s.server.scan_active
        && !s.server.transfers.active()
        && s.server.download.is_none()
        && s.remote.mon.pending.is_empty()
        && s.server.trust.is_none()
        && s.storage_ui.confirm.is_none()
        && s.act.confirm.is_none()
}

/// Keep the connection and its history hook running, but retire its view pollers.
/// Never carry a file-transfer grant, password or process action to the next server.
pub fn park(s: &mut AppState) {
    if !s.server.connected || !switchable(s) {
        return;
    }
    let Some(machine) = s.server.machine.take() else {
        return;
    };
    s.remote.mon.generation.fetch_add(1, Ordering::SeqCst);
    s.server.poll_gen.fetch_add(1, Ordering::SeqCst);
    let generation = s.remote.mon.generation.clone();
    let previous = std::mem::take(&mut s.remote);
    s.remote.mon.generation = generation;
    s.server.parked.push(Parked {
        machine,
        label: s.server.who.clone(),
        options: s.server.scan_opts.clone(),
        storage: previous.storage,
        host: s.ssh.host.clone(),
        port: s.server.port_edit.text.clone(),
        user: s.ssh.user.clone(),
    });
    close_machine(s);
    clear_secrets(s);
    s.server.who.clear();
    s.server.last_copy = None;
    s.ssh_host_edit = TextEdit::default();
    s.ssh_user_edit = TextEdit::default();
    s.ssh_path_edit.text = "/".into();
    s.server.port_edit = TextEdit::default();
    s.server.method = AuthMethod::Auto;
    s.server.key_file_edit = TextEdit::default();
    s.server.profiles.clear_selected();
    s.search_edit = TextEdit::default();
    s.ssh.host.clear();
    s.ssh.user.clear();
    super::processes::reset(s, MachineTab::Remote);
    set_status(s, "Server remains connected. Enter another address or switch back.", false, false);
}

pub fn resume(s: &mut AppState, index: usize) {
    if !switchable(s) || index >= s.server.parked.len() {
        return;
    }
    if s.server.connected {
        park(s);
    }
    if s.server.machine.is_some() {
        return;
    }
    let parked = s.server.parked.remove(index);
    s.server.who = parked.label;
    s.ssh_host_edit.text = parked.host;
    s.ssh_user_edit.text = parked.user;
    s.server.port_edit.text = parked.port;
    s.ssh_path_edit.text = parked.options.path.clone();
    s.ssh.stay_on_fs = parked.options.skip_virtual;
    s.ssh.fast_helper = parked.options.server_helper;
    s.sync_ssh_from_edits();
    clear_secrets(s);
    s.server.transfers.reset();
    s.server.scan_opts = parked.options;
    s.server.connected = true;
    s.remote.storage = parked.storage;
    s.server.machine = Some(parked.machine);
    s.server.monitor_attached = false;
    s.search_edit = TextEdit::default();
    st::exit_files(s);
    set_status(s, "Switched to connected server.", false, false);
    start_poller(s);
    poll(s);
    if s.remote.storage.results.is_some() {
        st::refresh_tab(s, MachineTab::Remote);
    }
}
pub fn disconnect(s: &mut AppState) {
    if !switchable(s) {
        return;
    }
    close_machine(s);
    reset_storage(s, None);
    s.server.who.clear();
    set_status(s, "Disconnected.", false, false);
}
pub fn close_parked(s: &mut AppState, index: usize) {
    if index < s.server.parked.len() {
        close_later(s.server.parked.remove(index).machine);
    }
}

/// Stops and forgets the current server: its monitor, scan, results and session.
fn close_machine(s: &mut AppState) {
    s.server.transfers.reset();
    super::explorer::disconnect(s);
    s.server.poll_gen.fetch_add(1, Ordering::SeqCst);
    if let Some(m) = s.server.machine.take() {
        if s.server.monitor_attached || s.remote.mon.session.is_some() {
            s.end_monitor(MachineTab::Remote, "Monitoring stopped.", false);
        }
        close_later(m);
    }
    s.server.connected = false;
    s.server.connecting = false;
    s.server.trust = None;
    s.server.monitor_attached = false;
    s.server.profiles.clear_monitor();
    s.server.scan_active = false;
    s.server.download = None;
    s.remote.scanning = false;
    s.remote.scan_progress = None;
}

/// Closes a machine once it no longer connects: a connection still being made would
/// otherwise open its session (and start its monitor) after it was closed.
fn close_later(m: RemoteMachine) {
    m.close();
    let _ = std::thread::Builder::new().name("server-close".into()).spawn(move || {
        let until = Instant::now() + Duration::from_secs(90);
        while Instant::now() < until {
            match m.status().connection {
                ConnectPhase::Resolving | ConnectPhase::CheckingHostKey | ConnectPhase::Connecting => {
                    std::thread::sleep(Duration::from_millis(200))
                }
                _ => break,
            }
        }
        m.close();
    });
}

/// Cancel while connecting: the connection is dropped and nothing is sent.
pub fn cancel_connect(s: &mut AppState) {
    if !s.server.connecting {
        return;
    }
    close_machine(s);
    s.remote.mon.sub = "Not monitoring.".into();
    set_status(s, "Connection cancelled.", false, false);
}

/// Trust once (`always = false`) or Always trust: the key is trusted and the monitor, and a
/// scan that was waiting, go on. When the key cannot be saved it is trusted for this
/// connection only, as Go says.
pub fn trust(s: &mut AppState, always: bool) {
    if s.server.trust.take().is_none() {
        return;
    }
    let Some(m) = s.server.machine.clone() else { return };
    let mut r = m.trust_host_key(always);
    if always && let Err(e) = &r {
        st::toast_error(s, format!("The server is trusted for this connection only: {e}"));
        r = m.trust_host_key(false);
    }
    if let Err(e) = r {
        set_status(s, e, true, false);
        s.server.connecting = false;
        return;
    }
    s.server.connected = true;
    set_status(
        s,
        if s.server.scan_active { "Connecting and starting the scan…" } else { "Connecting and starting the monitor…" },
        false,
        true,
    );
    poll(s);
}

/// Cancel in the host key dialog: nothing connects.
pub fn reject(s: &mut AppState) {
    if s.server.trust.take().is_none() {
        return;
    }
    if let Some(m) = &s.server.machine {
        m.reject_host_key();
    }
    let was_scanning = s.server.scan_active;
    close_machine(s);
    s.remote.mon.sub = "Not monitoring.".into();
    if was_scanning {
        s.remote.storage.placeholder = Some(Placeholder { text: "No results.".into(), done: true });
    }
    set_status(s, "Connection cancelled.", false, false);
}

/// Starts (or restarts) the server's monitor from the Activity tab; without a server it
/// connects with the form.
pub fn start_monitor(s: &mut AppState) {
    let Some(m) = s.server.machine.clone().filter(|_| s.server.connected) else {
        connect(s);
        return;
    };
    m.start_monitor();
    s.server.monitor_attached = false;
    s.remote.mon.sub = "Connecting…".into();
    start_poller(s);
}

// -----------------------------------------------------------------------------------------
// Polling

fn signature(m: &RemoteMachine) -> String {
    let st = m.status();
    let d = m.download_status();
    let mon = m.monitor_session().status();
    let p = &st.scan.progress;
    format!(
        "{:?}|{:?}{}{}{}{}|{} {} {} {}|{} {} {} {}|{}{}",
        std::mem::discriminant(&st.connection),
        st.scan.phase,
        st.scan.running,
        st.scan.cancelling,
        st.scan.on_disk,
        st.scan.cleared,
        p.files,
        p.directories,
        p.entries,
        p.current_path.len(),
        d.seq,
        d.running,
        d.done >> 16,
        d.error.len(),
        mon.running,
        mon.connecting,
    ) + match &st.connection {
        ConnectPhase::Failed(e) => e.as_str(),
        _ => "",
    }
}

/// Starts the thread that wakes the UI when the server's state changes.
fn start_poller(s: &mut AppState) {
    let Some(m) = s.server.machine.clone() else { return };
    let Some(h) = s.handle.clone() else { return };
    let token = s.server.poll_gen.fetch_add(1, Ordering::SeqCst) + 1;
    let gen_ = s.server.poll_gen.clone();
    let transfer_signature = s.server.transfers.poll_signature();
    let _ = std::thread::Builder::new().name("server-poll".into()).spawn(move || {
        let mut last = None;
        let mut quiet = 0u32;
        loop {
            std::thread::sleep(Duration::from_millis(150));
            if gen_.load(Ordering::SeqCst) != token {
                return;
            }
            let sig = (signature(&m), transfer_signature());
            if last.as_ref() != Some(&sig) {
                last = Some(sig);
                quiet = 0;
                h.update(move |s, tx| {
                    if s.server.poll_gen.load(Ordering::SeqCst) == token {
                        poll(s);
                        st::flush_scroll(s, tx);
                    }
                });
            } else {
                quiet += 1;
                // Nothing changes for long stretches once connected; the monitor has its
                // own poller. Keep watching, a little more slowly.
                if quiet > 40 {
                    std::thread::sleep(Duration::from_millis(350));
                }
            }
        }
    });
}

/// Takes in the server's state: the connection, the host key question, the monitor, the
/// scan and a download.
pub fn poll(s: &mut AppState) {
    let Some(m) = s.server.machine.clone() else { return };
    let status = m.status();
    poll_connection(s, &status);
    if s.server.machine.is_none() {
        return;
    }
    poll_monitor(s, &m);
    if s.server.scan_active {
        poll_scan(s, &m, &status);
    }
    if s.server.download.is_some() {
        poll_download(s, &m);
    }
    transfers::poll(s);
}

fn poll_connection(s: &mut AppState, status: &MachineStatus) {
    let who = label_of(&status.machine);
    if s.server.who != who {
        s.server.who = who;
    }
    match &status.connection {
        ConnectPhase::HostKey(check) => {
            if s.server.trust.is_none() {
                let prompt = TrustPrompt { check: check.clone(), target: status.machine.clone() };
                let changed = prompt.changed();
                s.server.trust = Some(prompt);
                s.server.connecting = true;
                if changed {
                    set_status(s, "The server’s key has changed.", true, false);
                } else {
                    set_status(s, "Choose whether to trust the server.", false, false);
                }
            }
        }
        ConnectPhase::Failed(e) => {
            if s.server.connecting {
                // Connecting failed: nothing is kept, so Connect starts afresh.
                let e = e.clone();
                let scanning = s.server.scan_active;
                close_machine(s);
                s.remote.mon.sub = e.clone();
                if scanning {
                    s.remote.storage.placeholder = Some(Placeholder { text: "No results.".into(), done: true });
                }
                set_status(s, e, true, false);
            }
        }
        ConnectPhase::Connected => {
            if s.server.connecting {
                s.server.connecting = false;
                s.server.connected = true;
                clear_secrets(s);
                if !s.server.scan_active {
                    let who = s.server.who.clone();
                    set_status(s, format!("Monitoring {who}. Scan its files when you need them."), false, false);
                    s.active_tab = ViewTab::Activity;
                }
            }
        }
        ConnectPhase::Connecting => {
            if s.server.trust.is_none() && !s.server.connected {
                s.server.connected = true;
            }
        }
        _ => {}
    }
}

fn poll_monitor(s: &mut AppState, m: &RemoteMachine) {
    if s.server.monitor_attached {
        return;
    }
    let session = m.monitor_session();
    if session.status().running {
        s.server.monitor_attached = true;
        let who = s.server.who.clone();
        s.attach_monitor_session(MachineTab::Remote, session, &who);
    }
}

// -----------------------------------------------------------------------------------------
// Scanning

/// Clears the server tab's Storage state for a new scan or a new server.
fn reset_storage(s: &mut AppState, placeholder: Option<Placeholder>) {
    let st = &mut s.remote.storage;
    if let Some(r) = st.results.take() {
        r.close();
    }
    let keep = (st.sort_key, st.sort_desc, st.map_size, st.storage_h);
    *st = StorageWs::new();
    (st.sort_key, st.sort_desc, st.map_size, st.storage_h) = keep;
    st.placeholder = placeholder;
    s.remote.storage.footer.clear();
}

/// Scan files on …: scans the server with the settings taken when connecting.
pub fn scan(s: &mut AppState) {
    let Some(m) = s.server.machine.clone().filter(|_| s.server.connected) else { return };
    if s.server.scan_active {
        return;
    }
    let opts = s.server.scan_opts.clone();
    if let Err(e) = m.start_scan(opts) {
        set_status(s, e, true, false);
        return;
    }
    reset_storage(s, Some(Placeholder { text: "Waiting for the completed report from the server…".into(), done: false }));
    if s.machine_tab == MachineTab::Remote {
        s.search_edit = TextEdit::default();
    }
    s.remote.storage.scan_started = Some(Instant::now());
    s.server.scan_active = true;
    s.server.tick = 0;
    s.remote.scanning = true;
    s.remote.scan_progress = Some(Arc::new(ScanProgress::default()));
    s.active_tab = ViewTab::Storage;
    set_status(s, "Connecting and starting the scan…", false, true);
    start_poller(s);
}

/// Cancel scan: the scan stops on the server too.
pub fn cancel_scan(s: &mut AppState) {
    let Some(m) = s.server.machine.clone() else { return };
    if !s.server.scan_active {
        return;
    }
    m.cancel_scan();
    s.remote.storage.cancelling = true;
    set_status(s, "Cancelling scan…", false, true);
}

/// The scan's percentage when the server knows how many entries to expect.
fn scan_pc(p: &crate::backend::remote::RemoteProgress) -> Option<u32> {
    (p.expected > 0).then(|| ((100 * p.entries) / p.expected).min(99) as u32)
}

/// The status line while scanning, as Go's `pollScan`.
pub fn scanning_text(sc: &ScanStatus) -> String {
    let p = &sc.progress;
    if sc.cancelling {
        "Cancelling…".into()
    } else if p.files > 0 || p.directories > 0 {
        let pc = scan_pc(p);
        format!(
            "Scanning{}\n{} files · {}",
            pc.map_or("…".to_string(), |pc| format!(" · {pc}%")),
            format_count(p.files as usize),
            format_bytes(p.bytes.max(0) as u64)
        )
    } else {
        "Waiting for the server…".into()
    }
}

/// The share of the scan done, for the side panel's bar.
pub fn scanning_pc(s: &AppState) -> Option<u32> {
    s.server.machine.as_ref()?.scan_pc()
}

fn took_text(secs: f64) -> String {
    if secs <= 0.0 {
        String::new()
    } else if secs < 10.0 {
        format!(" in {secs:.1} s")
    } else {
        format!(" in {} s", secs.round() as u64)
    }
}

/// What the status line says when a scan ended, and whether it is an error (Go's `pollScan`).
pub fn finished_text(sc: &ScanStatus) -> (String, bool) {
    let remote = sc.mode.starts_with("remote");
    if sc.cancelled {
        let t = if remote {
            "Remote scan cancelled. No completed report was downloaded."
        } else {
            "Scan cancelled. Showing what was found before cancelling."
        };
        return (t.into(), false);
    }
    if !sc.error.is_empty() {
        let mut t = sc.error.clone();
        if sc.files > 0 {
            t.push_str("\nShowing partial results.");
        }
        return (t, true);
    }
    let took = took_text(sc.seconds);
    let mut t = if sc.error_count > 0 {
        format!("Scan finished{took}. {} paths could not be read.", format_count(sc.error_count))
    } else {
        format!("Scan complete{took}.")
    };
    for n in &sc.notes {
        t.push('\n');
        t.push_str(n);
    }
    (t, false)
}

fn show_results(s: &mut AppState, tree: Arc<RemoteTree>, partial: bool) {
    let st = &mut s.remote.storage;
    let same = matches!(st.results.as_deref(), Some(ScanResults::Remote(t)) if Arc::ptr_eq(t, &tree));
    if !same {
        st.results = Some(Arc::new(ScanResults::Remote(tree)));
        st.view_id = 0;
    }
    st.partial = partial;
    st.placeholder = None;
    st::refresh_tab(s, MachineTab::Remote);
}

fn poll_scan(s: &mut AppState, m: &RemoteMachine, status: &MachineStatus) {
    let sc = &status.scan;
    if sc.cleared {
        return;
    }
    if let Some(p) = &s.remote.scan_progress {
        let pr = &sc.progress;
        p.files.store(pr.files as usize, Ordering::Relaxed);
        p.dirs.store(pr.directories as usize, Ordering::Relaxed);
        p.bytes.store(pr.bytes.max(0) as u64, Ordering::Relaxed);
        p.set_current_path(&pr.current_path);
    }
    if sc.running || matches!(sc.phase, ScanPhase::Connecting | ScanPhase::WaitingForHostKey) {
        match sc.phase {
            ScanPhase::Connecting | ScanPhase::WaitingForHostKey => {}
            _ => {
                set_status(s, scanning_text(sc), false, true);
                let mode = if sc.mode.is_empty() { sc.progress.mode.as_str() } else { sc.mode.as_str() };
                // Streamed and SFTP scans show their partial results as they grow.
                let tick = s.server.tick;
                s.server.tick += 1;
                if !mode.starts_with("remote")
                    && !mode.is_empty()
                    && tick % 3 == 0
                    && (sc.progress.files > 0 || sc.progress.directories > 0)
                    && let Some(tree) = m.tree()
                {
                    show_results(s, tree, true);
                }
            }
        }
        return;
    }
    if !matches!(sc.phase, ScanPhase::Done | ScanPhase::Failed | ScanPhase::Cancelled) {
        return;
    }
    // The scan ended.
    let first = s.remote.scanning;
    s.remote.scanning = false;
    if let Some(p) = s.remote.scan_progress.take() {
        p.done.store(true, Ordering::Relaxed);
    }
    let st = &mut s.remote.storage;
    st.cancelling = false;
    st.scan_started = None;
    let keep = sc.files > 0 || sc.error.is_empty();
    if first {
        if keep && let Some(tree) = m.tree() {
            show_results(s, tree, false);
            s.remote.storage.footer = sc.footer(|n| format_count(n as usize), |b| format_bytes(b.max(0) as u64));
        } else {
            let st = &mut s.remote.storage;
            if let Some(r) = st.results.take() {
                r.close();
            }
            st.view = None;
            st.partial = false;
            st.placeholder = Some(Placeholder { text: "No results.".into(), done: true });
            st.footer = "Ready".into();
        }
        if sc.phase == ScanPhase::Done && !sc.cancelled && sc.error.is_empty() {
            let history = &mut s.server.history;
            history.insert(
                0,
                RemoteScan {
                    machine: status.machine.clone(),
                    path: sc.root_path.clone(),
                    mode: sc.mode.clone(),
                    size: sc.size,
                    at: chrono::Utc::now().timestamp_millis(),
                    incomplete: sc.error_count > 0,
                },
            );
            history.truncate(80);
        }
        let (text, error) = finished_text(sc);
        set_status(s, text, error, false);
    }
    // A finished streamed scan moves from memory to a cache file shortly after it ends.
    if sc.on_disk && !sc.mode.starts_with("remote") {
        let f = &mut s.remote.storage.footer;
        if !f.is_empty() && f != "Ready" && !f.contains("kept on disk") {
            f.push_str(" · kept on disk to save memory");
        }
    }
    if sc.on_disk || sc.mode.starts_with("remote") || !keep {
        s.server.scan_active = false;
    }
}

/// Clear results on the server tab: the report kept on the server is closed too.
pub fn clear_results(s: &mut AppState) -> Result<(), String> {
    if let Some(m) = &s.server.machine {
        m.clear_results()?;
    }
    s.server.scan_active = false;
    Ok(())
}

// -----------------------------------------------------------------------------------------
// Searching

/// Runs a search of the server scan through the machine, which searches a report on the
/// server one query at a time, replacing a waiting one as the user types. `done` takes the
/// result on the UI thread unless a newer search replaced it.
pub fn search(
    s: &mut AppState,
    q: Query,
    done: impl FnOnce(&mut AppState, Result<QueryResult, String>, Option<Vec<TypeStat>>, f64) + Send + 'static,
) {
    let Some(m) = s.server.machine.clone() else {
        done(s, Err("No scan results yet.".into()), None, 0.0);
        return;
    };
    let seqs = s.remote.storage.search_seq_handle();
    let mine = seqs.load(Ordering::Relaxed);
    st::bg(
        s,
        "server-search",
        move || {
            let started = Instant::now();
            let want_types = q.types;
            let seq = match m.start_search(q) {
                Ok(seq) => seq,
                Err(e) => return (Err(e), None, 0.0),
            };
            let Some(r) = m.wait_search(seq, || seqs.load(Ordering::Relaxed) != mine) else {
                return (Err(String::new()), None, 0.0);
            };
            let res = match r.result {
                Some(res) if r.seq == seq => Ok(res),
                Some(_) => Err(String::new()), // replaced by a newer search
                None => Err(r.error),
            };
            let types = match (&res, want_types) {
                (Ok(res), true) if res.types.is_empty() => m.tree().and_then(|t| t.types(TYPE_LIMIT).ok()),
                _ => None,
            };
            (res, types, started.elapsed().as_secs_f64() * 1000.0)
        },
        move |s, (res, types, ms)| done(s, res, types, ms),
    );
}

// -----------------------------------------------------------------------------------------
// Opening server files

/// Opening a file of a server scan: Go's rules decide (pictures, videos and music of a scan
/// kept on the server); the copy to this computer is confirmed first.
pub fn open_item(s: &mut AppState, item: &ItemRef, action: OpenAction, folder_itself: bool) {
    let tree = match st::sw(s).results.as_deref() {
        Some(ScanResults::Remote(t)) => t.clone(),
        _ => return,
    };
    let (dir, name) = if folder_itself && item.dir { (item.id, String::new()) } else { (item.parent, item.name.clone()) };
    st::bg(
        s,
        "server-open",
        move || tree.open(dir, &name, action, false),
        move |s, res: Result<OpenStatus, String>| match res {
            Ok(o) if o.confirm == Some(ConfirmKind::Download) => {
                let here = st::local_name_lower();
                s.storage_ui.confirm = Some(StorageConfirm {
                    title: format!("Copy {} to {here}?", o.name),
                    text: format!(
                        "The file is on the server. It is copied to a temporary folder on {here} ({}) and then opened with its usual program.",
                        format_bytes(o.size)
                    ),
                    detail: o.path.clone(),
                    detail_label: "Server file".into(),
                    ok: "Copy and open".into(),
                    action: PendingAction::Download { path: o.path, name: o.name },
                });
            }
            Ok(_) => {}
            Err(e) => st::toast_error(s, e),
        },
    );
}

/// Copy and open, confirmed: copies the file over SFTP, with progress and Cancel in the
/// toast, then opens the copy.
pub fn download(s: &mut AppState, path: String, name: String) {
    let Some(m) = s.server.machine.clone() else {
        st::toast_error(s, "The connection to the server closed. Run a new scan to open its files.");
        return;
    };
    match m.start_download(&path) {
        Ok(seq) => {
            s.server.download = Some(DownloadView { seq, name: name.clone(), last_done: 0, last_at: Instant::now(), rate: None });
            download_toast(s, 0, 0);
            start_poller(s);
            if s.handle.is_none() {
                poll(s);
            }
        }
        Err(e) => st::toast_error(s, e),
    }
}

fn download_toast(s: &mut AppState, done: u64, total: u64) {
    let Some(d) = &s.server.download else { return };
    let here = st::local_name_lower();
    let mut sub = format_bytes(done);
    if total > 0 {
        sub.push_str(&format!(" of {}", format_bytes(total)));
    }
    if let Some(r) = d.rate {
        sub.push_str(&format!(" · {}/s", format_bytes(r as u64)));
    }
    let progress = (total > 0).then(|| (done as f32 / total as f32).clamp(0.0, 1.0));
    let text = format!("Copying {} to {here}…", d.name);
    st::toast_busy(s, text, progress, Some(sub), Some(("Cancel".into(), ToastAction::CancelDownload)));
}

/// Cancel in the copy's toast.
pub fn cancel_download(s: &mut AppState) {
    if let Some(m) = &s.server.machine {
        m.cancel_download();
    }
}

fn poll_download(s: &mut AppState, m: &RemoteMachine) {
    let d = m.download_status();
    let Some(view) = s.server.download.as_mut() else { return };
    if d.seq != view.seq {
        return;
    }
    if d.running {
        let now = Instant::now();
        let dt = now.duration_since(view.last_at).as_secs_f64();
        if dt > 0.4 {
            view.rate = Some(d.done.saturating_sub(view.last_done) as f64 / dt);
            view.last_done = d.done;
            view.last_at = now;
        }
        download_toast(s, d.done, d.total);
        return;
    }
    let name = view.name.clone();
    s.server.download = None;
    if d.cancelled {
        st::toast(s, format!("Copy of {name} cancelled."));
    } else if !d.error.is_empty() {
        st::toast_error(s, d.error);
    } else if let Some(local) = d.local {
        s.server.last_copy = Some(local.clone());
        let total = d.total;
        st::bg(
            s,
            "open-copy",
            // Tests copy files but never open them in a program.
            move || if cfg!(test) { Ok(()) } else { open::open_default(&local.to_string_lossy()) },
            move |s, r| match r {
                Ok(()) => st::toast(s, format!("{} {name}.", if total > 0 { "Copied and opened" } else { "Opened" })),
                Err(e) => st::toast_error(s, e),
            },
        );
    }
}

// -----------------------------------------------------------------------------------------
// Demo states for scenes

/// The form filled in, as for the connect scenes.
pub fn demo_form(s: &mut AppState) {
    s.machine_tab = MachineTab::Remote;
    s.ssh_host_edit = TextEdit::new("buildbox");
    s.ssh_user_edit = TextEdit::new("kamal");
    s.server.port_edit = TextEdit::new("2222");
}

/// The host key question for a new (or changed) key.
pub fn demo_trust(s: &mut AppState, changed: bool) {
    demo_form(s);
    let check = HostKeyCheck::demo(
        "buildbox:2222",
        "ssh-ed25519",
        "SHA256:q3F8m1oVb2r4Kc9nZpX7LwTt0yHs5uJd6eAiGkCQvMs",
        if changed { Trust::Changed } else { Trust::New },
    );
    let prompt = TrustPrompt { check, target: "kamal@buildbox:2222".into() };
    s.server.connecting = true;
    s.server.who = "kamal@buildbox:2222".into();
    if changed {
        set_status(s, "The server’s key has changed.", true, false);
    } else {
        set_status(s, "Choose whether to trust the server.", false, false);
    }
    s.server.trust = Some(prompt);
}

/// Connecting, before the key is known.
pub fn demo_connecting(s: &mut AppState) {
    demo_form(s);
    s.server.connecting = true;
    set_status(s, "Contacting server and checking its host key…", false, true);
}

/// Connected to a server whose files have not been scanned.
pub fn demo_connected(s: &mut AppState) {
    demo_form(s);
    s.server.connected = true;
    s.server.who = "kamal@buildbox:2222".into();
    s.server.scan_opts = ScanOptions { path: "/".into(), skip_virtual: true, server_report: true, server_helper: true };
    let who = s.server.who.clone();
    set_status(s, format!("Monitoring {who}. Scan its files when you need them."), false, false);
}

/// A server scan in progress.
pub fn demo_scanning(s: &mut AppState) {
    demo_connected(s);
    s.server.scan_active = true;
    s.remote.scanning = true;
    let p = Arc::new(ScanProgress::default());
    p.files.store(412_887, Ordering::Relaxed);
    p.dirs.store(38_120, Ordering::Relaxed);
    p.bytes.store(61 * 1024 * 1024 * 1024, Ordering::Relaxed);
    p.set_current_path("/var/lib/docker/overlay2/5f1c0e9b7d/diff/usr/lib/python3.12/site-packages");
    s.remote.scan_progress = Some(p);
    s.remote.storage.placeholder = Some(Placeholder { text: "Waiting for the completed report from the server…".into(), done: false });
    let sc = ScanStatus {
        running: true,
        progress: crate::backend::remote::RemoteProgress { files: 412_887, directories: 38_120, bytes: 61 << 30, ..Default::default() },
        ..Default::default()
    };
    set_status(s, scanning_text(&sc), false, true);
}

/// A finished server scan, from a tree built here (nothing is connected).
pub fn demo_results(s: &mut AppState) {
    demo_connected(s);
    let tree = RemoteTree::new("/");
    tree.with_live(|l| {
        let mut add = |parent: usize, name: &str, dir: bool, size: u64| l.add_child(parent, name.to_string(), dir, size);
        let home = add(0, "home", true, 0);
        let kamal = add(home, "kamal", true, 0);
        add(kamal, "dataset.tar.zst", false, 48_200_000_000);
        add(kamal, "holiday.mp4", false, 3_900_000_000);
        let media = add(kamal, "Photos", true, 0);
        add(media, "IMG_2041.jpg", false, 6_400_000);
        let var = add(0, "var", true, 0);
        let docker = add(var, "lib", true, 0);
        add(docker, "docker.img", false, 71_000_000_000);
        let log = add(var, "log", true, 0);
        add(log, "syslog.1", false, 2_100_000_000);
        add(log, "journal.bin", false, 4_800_000_000);
        let usr = add(0, "usr", true, 0);
        add(usr, "libLLVM.so", false, 1_200_000_000);
        add(usr, "share.pak", false, 9_600_000_000);
        add(0, "swap.img", false, 8_589_934_592);
    });
    tree.set_finished();
    let (size, files) = tree.totals();
    show_results(s, tree, false);
    let sc = ScanStatus { mode: "shell".into(), files, size, seconds: 6.4, ..Default::default() };
    s.remote.storage.footer = sc.footer(|n| format_count(n as usize), |b| format_bytes(b.max(0) as u64));
    let (text, _) = finished_text(&sc);
    set_status(s, text, false, false);
}

/// Copying a server file, with the toast's bar.
pub fn demo_download(s: &mut AppState) {
    demo_results(s);
    s.server.download = Some(DownloadView {
        seq: 1,
        name: "holiday.mp4".into(),
        last_done: 0,
        last_at: Instant::now(),
        rate: Some(38.0 * 1024.0 * 1024.0),
    });
    download_toast(s, 1_460_000_000, 3_900_000_000);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_uses_go_wording() {
        let c = |host: &str, port: &str, method: &str| Connection { host: host.into(), port: port.into(), method: method.into(), ..Default::default() };
        assert_eq!(validate(&c("", "", "auto")).unwrap_err(), "Enter a valid SSH host or config alias.");
        assert_eq!(validate(&c("a b", "", "auto")).unwrap_err(), "Enter a valid SSH host or config alias.");
        assert_eq!(validate(&c("-oProxy", "", "auto")).unwrap_err(), "Enter a valid SSH host or config alias.");
        assert_eq!(validate(&c("box", "x", "auto")).unwrap_err(), "Enter a valid SSH port.");
        assert_eq!(validate(&c("box", "70000", "auto")).unwrap_err(), "Enter a valid SSH port.");
        assert_eq!(validate(&c("box", "", "password")).unwrap_err(), "Enter an SSH password.");
        assert_eq!(validate(&c("box", "", "key")).unwrap_err(), "Enter a private key path.");
        assert!(validate(&c("box", "2222", "auto")).is_ok());
    }

    #[test]
    fn labels_drop_the_default_port() {
        assert_eq!(label_of("root@box:22"), "root@box");
        assert_eq!(label_of("root@box:2222"), "root@box:2222");
    }

    #[test]
    fn form_keeps_secrets_only_for_their_method() {
        let mut s = AppState::default();
        s.ssh_host_edit = TextEdit::new(" box ");
        s.server.password_edit = TextEdit::new("pw");
        s.server.key_file_edit = TextEdit::new("/k");
        s.server.passphrase_edit = TextEdit::new("pp");
        let c = form_connection(&s);
        assert_eq!((c.host.as_str(), c.method.as_str(), c.password.as_str(), c.key_file.as_str()), ("box", "auto", "", ""));
        s.server.method = AuthMethod::Password;
        assert_eq!(form_connection(&s).password, "pw");
        set_method(&mut s, AuthMethod::Key);
        assert!(s.server.password_edit.text.is_empty(), "switching away empties the password");
        let c = form_connection(&s);
        assert_eq!((c.key_file.as_str(), c.passphrase.as_str()), ("/k", "pp"));
        assert_eq!(form_scan_options(&s).path, "/");
    }

    #[test]
    fn scan_texts_match_go() {
        let mut sc = ScanStatus::default();
        assert_eq!(scanning_text(&sc), "Waiting for the server…");
        sc.progress.files = 1200;
        sc.progress.bytes = 2048;
        assert_eq!(scanning_text(&sc), "Scanning…\n1,200 files · 2.0 KiB");
        sc.progress.expected = 4000;
        sc.progress.entries = 1000;
        assert_eq!(scanning_text(&sc), "Scanning · 25%\n1,200 files · 2.0 KiB");
        sc.cancelling = true;
        assert_eq!(scanning_text(&sc), "Cancelling…");

        let mut done = ScanStatus { mode: "remote".into(), cancelled: true, ..Default::default() };
        assert_eq!(finished_text(&done).0, "Remote scan cancelled. No completed report was downloaded.");
        done.mode = "shell".into();
        assert_eq!(finished_text(&done).0, "Scan cancelled. Showing what was found before cancelling.");
        let failed = ScanStatus { error: "boom".into(), files: 3, ..Default::default() };
        assert_eq!(finished_text(&failed), ("boom\nShowing partial results.".into(), true));
        let ok = ScanStatus { seconds: 3.25, error_count: 2, notes: vec!["n".into()], ..Default::default() };
        assert_eq!(finished_text(&ok).0, "Scan finished in 3.2 s. 2 paths could not be read.\nn");
    }
}
