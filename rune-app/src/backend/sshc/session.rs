//! Dialing, the host-key check, authenticated sessions and command channels. Port of the
//! connection parts of scanner.go (sshConnect, fingerprint, connectVerified) and the session
//! handling of remote_helper.go.

use super::auth::{AuthPlan, auth_plan, authenticate};
use super::hosttrust::{HostKeyCheck, Trust, TrustFiles, check_trust};
use super::{Connection, HOST_KEY_CHANGED, HOST_KEY_NOT_TRUSTED, block_on_cancellable, endpoint, rt};
use bytes::Bytes;
use russh::client::{self, Handle, Msg};
use russh::keys::{PublicKey, PublicKeyBase64, PublicKeyOrCertificate};
use russh::{ChannelMsg, ChannelReadHalf, ChannelWriteHalf, Disconnect};
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, mpsc, oneshot};

/// Time allowed to open the TCP connection, as Go's dialer.
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
/// Time allowed for the SSH handshake and authentication, as Go's connection deadline.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
/// Keepalives notice a server that went away while a scan or monitor waits for output.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
/// Stderr kept per command; more is dropped.
const MAX_STDERR: usize = 1 << 20;

/// What the handler does with the server's host key.
enum KeyPolicy {
    /// Record the key and stop: nothing is authenticated.
    Capture(TrustFiles),
    /// Accept the key only if it is trusted and matches the confirmed fingerprint.
    Verify { files: TrustFiles, fingerprint: String },
}

struct Checker {
    hostname: String,
    policy: KeyPolicy,
    /// The key the server presented and how it was judged.
    found: Arc<Mutex<Option<HostKeyCheck>>>,
    /// Why a key was refused, for the error message.
    refusal: Arc<Mutex<Option<&'static str>>>,
}

fn key_blob(key: &PublicKeyOrCertificate) -> Vec<u8> {
    match key {
        PublicKeyOrCertificate::PublicKey { key, .. } => key.public_key_bytes(),
        PublicKeyOrCertificate::Certificate(cert) => {
            PublicKey::from(cert.public_key().clone()).public_key_bytes()
        }
    }
}

impl client::Handler for Checker {
    type Error = russh::Error;

    async fn check_server_key(&mut self, server_key: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        let blob = key_blob(server_key);
        let accept = match &self.policy {
            KeyPolicy::Capture(files) => {
                let trust = check_trust(&self.hostname, &blob, files);
                *self.found.lock().unwrap() = Some(HostKeyCheck::new(&self.hostname, blob, trust));
                false
            }
            KeyPolicy::Verify { files, fingerprint } => {
                let check = HostKeyCheck::new(&self.hostname, blob.clone(), check_trust(&self.hostname, &blob, files));
                let refusal = if !fingerprint.is_empty() && check.fingerprint != *fingerprint {
                    Some(HOST_KEY_CHANGED)
                } else {
                    match check.trust {
                        Trust::Known => None,
                        Trust::New => Some(HOST_KEY_NOT_TRUSTED),
                        Trust::Changed => Some(HOST_KEY_CHANGED),
                    }
                };
                *self.found.lock().unwrap() = Some(check);
                *self.refusal.lock().unwrap() = refusal;
                refusal.is_none()
            }
        };
        Ok(accept)
    }
}

fn client_config() -> Arc<client::Config> {
    Arc::new(client::Config {
        keepalive_interval: Some(KEEPALIVE_INTERVAL),
        keepalive_max: 3,
        inactivity_timeout: None,
        nodelay: true,
        window_size: 16 * 1024 * 1024,
        channel_buffer_size: 256,
        ..Default::default()
    })
}

/// Opens the TCP connection and runs the SSH handshake with `checker`.
async fn dial(c: &Connection, checker: Checker) -> Result<Handle<Checker>, String> {
    let address = endpoint(c)?;
    if c.user.trim().is_empty() {
        return Err("Enter an SSH username.".into());
    }
    if let Some(hop) = &c.jump {
        let files = match &checker.policy {
            KeyPolicy::Capture(f) | KeyPolicy::Verify { files: f, .. } => f.clone(),
        };
        let refusal = Arc::new(Mutex::new(None));
        let gate = Checker {
            hostname: endpoint(hop)?,
            policy: KeyPolicy::Verify { files, fingerprint: String::new() },
            found: Arc::new(Mutex::new(None)),
            refusal: refusal.clone(),
        };
        let plan = auth_plan(hop).await?;
        let mut gateway = direct(&gate.hostname.clone(), gate).await.map_err(|e| {
            let message = refusal.lock().unwrap().map(str::to_string).unwrap_or(e);
            format!("Jump host {}: {message}", hop.host)
        })?;
        authenticate(&mut gateway, &hop.user, plan).await.map_err(|e| format!("Jump host authentication: {e}"))?;
        let channel = gateway
            .channel_open_direct_tcpip(
                c.host.trim_matches(['[', ']']),
                c.port.parse::<u16>().unwrap_or(22) as u32,
                "127.0.0.1",
                0,
            )
            .await
            .map_err(|e| format!("Jump host forwarding: {e}"))?;
        // The channel owns a sender for the authenticated gateway's event loop.
        return client::connect_stream(client_config(), channel.into_stream(), checker)
            .await
            .map_err(|e| e.to_string());
    }
    direct(&address, checker).await
}

async fn direct(address: &str, checker: Checker) -> Result<Handle<Checker>, String> {
    let tcp = tokio::time::timeout(DIAL_TIMEOUT, tokio::net::TcpStream::connect(address))
        .await
        .map_err(|_| format!("connect: dial tcp {address}: i/o timeout"))?
        .map_err(|e| format!("connect: dial tcp {address}: {e}"))?;
    let _ = tcp.set_nodelay(true);
    client::connect_stream(client_config(), tcp, checker)
        .await
        .map_err(|e| e.to_string())
}

pub(crate) fn host_key_status_with(
    c: &Connection,
    files: &TrustFiles,
    cancel: Option<&AtomicBool>,
) -> Result<HostKeyCheck, String> {
    let hostname = endpoint(c)?;
    let found = Arc::new(Mutex::new(None));
    let checker = Checker {
        hostname,
        policy: KeyPolicy::Capture(files.clone()),
        found: found.clone(),
        refusal: Arc::new(Mutex::new(None)),
    };
    let result = block_on_cancellable(cancel, async {
        match tokio::time::timeout(HANDSHAKE_TIMEOUT + DIAL_TIMEOUT, dial(c, checker)).await {
            Ok(Ok(handle)) => {
                // Not reached: the key is always refused. Close politely all the same.
                let _ = handle.disconnect(Disconnect::ByApplication, "", "").await;
                Ok(())
            }
            Ok(Err(e)) => Err(e),
            Err(_) => Err("SSH connection: the server did not answer in time".into()),
        }
    });
    if let Some(check) = found.lock().unwrap().take() {
        return Ok(check);
    }
    match result {
        Err(e) => Err(e),
        Ok(()) => Err("the server did not present a host key".into()),
    }
}

struct SessionInner {
    handle: Arc<Handle<Checker>>,
    host_key: HostKeyCheck,
    hostname: String,
    user: String,
}

/// An authenticated SSH connection. Clones share the connection; it closes when the last
/// clone is dropped or [`Session::close`] is called. All methods block and are safe to call
/// from any plain thread.
#[derive(Clone)]
pub struct Session {
    inner: Arc<SessionInner>,
}

impl Drop for SessionInner {
    fn drop(&mut self) {
        let handle = self.handle.clone();
        rt().spawn(async move {
            let _ = handle.disconnect(Disconnect::ByApplication, "", "").await;
        });
    }
}

impl Session {
    /// Connects and authenticates (see the module docs). Pass a resolved connection; this
    /// does not read the SSH config itself.
    pub fn connect(c: &Connection) -> Result<Session, String> {
        Self::connect_cancellable(c, None)
    }

    /// [`Session::connect`] that gives up with [`super::CANCELLED`] once `cancel` is set.
    pub fn connect_cancellable(c: &Connection, cancel: Option<&AtomicBool>) -> Result<Session, String> {
        connect_with(c, &TrustFiles::default_files(), cancel)
    }

    /// The server's host key, as checked when connecting.
    pub fn host_key(&self) -> &HostKeyCheck {
        &self.inner.host_key
    }

    /// The `host:port` connected to.
    pub fn hostname(&self) -> &str {
        &self.inner.hostname
    }

    /// The user logged in as.
    pub fn user(&self) -> &str {
        &self.inner.user
    }

    /// Whether the connection has ended.
    pub fn is_closed(&self) -> bool {
        self.inner.handle.is_closed()
    }

    /// Ends the connection, and with it every command and SFTP client on it. Readers see
    /// end of file and blocked calls return errors. Callable from any thread.
    pub fn close(&self) {
        let _ = rt().block_on(self.inner.handle.disconnect(Disconnect::ByApplication, "", ""));
    }

    pub(crate) async fn open_channel(&self) -> Result<russh::Channel<Msg>, String> {
        self.inner
            .handle
            .channel_open_session()
            .await
            .map_err(|e| format!("ssh: could not open a session: {e}"))
    }

    /// Starts `command` on the server. Several commands may run at once on one session, as
    /// far as the server allows (OpenSSH's MaxSessions defaults to 10).
    pub fn exec(&self, command: &str) -> Result<ExecChannel, String> {
        rt().block_on(async {
            let channel = self.open_channel().await?;
            let (read, write) = channel.split();
            let shared = Arc::new(ExecShared {
                state: Mutex::new(ExecState::default()),
                done: Condvar::new(),
                cancel: Notify::new(),
                cancelled: AtomicBool::new(false),
                writer: write,
            });
            let (tx, rx) = mpsc::channel(64);
            let (reply_tx, reply_rx) = oneshot::channel();
            rt().spawn(pump(read, shared.clone(), tx, reply_tx));
            if let Err(e) = shared.writer.exec(true, command.as_bytes().to_vec()).await {
                shared.cancel();
                return Err(format!("ssh: could not start the command: {e}"));
            }
            match tokio::time::timeout(HANDSHAKE_TIMEOUT, reply_rx).await {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => {
                    shared.cancel();
                    return Err("ssh: command failed".into());
                }
                Ok(Err(_)) => return Err("ssh: the server closed the session".into()),
                Err(_) => {
                    shared.cancel();
                    return Err("ssh: the server did not start the command in time".into());
                }
            }
            let guard = Arc::new(ExecGuard(shared.clone(), self.clone()));
            Ok(ExecChannel {
                stdout: Some(ExecStdout { rx, buf: Bytes::new(), _guard: guard.clone() }),
                stdin: Some(ExecStdin { shared: shared.clone(), closed: false, _guard: guard.clone() }),
                shared,
                _guard: guard,
            })
        })
    }

    /// Opens an interactive PTY shell (`xterm-256color`) on the remote server.
    pub fn shell_pty(&self, cols: u32, rows: u32) -> Result<SshPtyChannel, String> {
        rt().block_on(async {
            let channel = self.open_channel().await?;
            let (read, write) = channel.split();
            let shared = Arc::new(ExecShared {
                state: Mutex::new(ExecState::default()),
                done: Condvar::new(),
                cancel: Notify::new(),
                cancelled: AtomicBool::new(false),
                writer: write,
            });
            let (tx, rx) = mpsc::channel(128);
            let (reply_tx, reply_rx) = oneshot::channel();
            rt().spawn(pump(read, shared.clone(), tx, reply_tx));
            if let Err(e) = shared
                .writer
                .request_pty(false, "xterm-256color", cols.max(2), rows.max(1), 0, 0, &[])
                .await
            {
                shared.cancel();
                return Err(format!("ssh: could not allocate a PTY: {e}"));
            }
            if let Err(e) = shared.writer.request_shell(true).await {
                shared.cancel();
                return Err(format!("ssh: could not start an interactive shell: {e}"));
            }
            match tokio::time::timeout(HANDSHAKE_TIMEOUT, reply_rx).await {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => {
                    shared.cancel();
                    return Err("ssh: remote shell request was refused".into());
                }
                Ok(Err(_)) => return Err("ssh: the server closed the shell session".into()),
                Err(_) => {
                    shared.cancel();
                    return Err("ssh: the server did not start the shell in time".into());
                }
            }
            let guard = Arc::new(ExecGuard(shared.clone(), self.clone()));
            Ok(SshPtyChannel {
                stdout: ExecStdout { rx, buf: Bytes::new(), _guard: guard.clone() },
                shared,
                _guard: guard,
            })
        })
    }

    /// Runs `command` to the end, feeding it `stdin` if given, and returns its output.
    pub fn run(&self, command: &str, stdin: Option<&[u8]>) -> Result<Output, String> {
        let mut ch = self.exec(command)?;
        let mut input = ch.take_stdin();
        let feeder = stdin.map(|data| {
            let data = data.to_vec();
            let mut input = input.take();
            std::thread::spawn(move || {
                if let Some(w) = input.as_mut() {
                    let _ = w.write_all(&data);
                    w.close();
                }
            })
        });
        drop(input); // no stdin: close it at once
        let mut stdout = Vec::new();
        ch.read_to_end(&mut stdout).map_err(|e| e.to_string())?;
        if let Some(f) = feeder {
            let _ = f.join();
        }
        let status = ch.wait();
        Ok(Output { stdout, stderr: ch.stderr(), status })
    }
}

pub(crate) fn connect_with(c: &Connection, files: &TrustFiles, cancel: Option<&AtomicBool>) -> Result<Session, String> {
    let hostname = endpoint(c)?;
    let found = Arc::new(Mutex::new(None));
    let refusal = Arc::new(Mutex::new(None));
    let checker = Checker {
        hostname: hostname.clone(),
        policy: KeyPolicy::Verify { files: files.clone(), fingerprint: c.fingerprint.clone() },
        found: found.clone(),
        refusal: refusal.clone(),
    };
    let user = c.user.clone();
    let session = block_on_cancellable(cancel, async {
        // Keys are loaded and the agent asked for its key list before connecting, so a
        // missing password or key fails at once; nothing is offered to the server yet.
        let plan: AuthPlan = auth_plan(c).await?;
        let work = async {
            let mut handle = dial(c, checker).await.map_err(|e| {
                match *refusal.lock().unwrap() {
                    Some(r) => r.to_string(),
                    None => e,
                }
            })?;
            authenticate(&mut handle, &user, plan)
                .await
                .map_err(|e| format!("SSH connection: {e}"))?;
            Ok::<_, String>(handle)
        };
        match tokio::time::timeout(HANDSHAKE_TIMEOUT + DIAL_TIMEOUT, work).await {
            Ok(r) => r,
            Err(_) => Err("SSH connection: the server did not answer in time".into()),
        }
    })?;
    let host_key = found.lock().unwrap().take().ok_or("the server did not present a host key")?;
    Ok(Session {
        inner: Arc::new(SessionInner { handle: Arc::new(session), host_key, hostname, user }),
    })
}

/// How a command ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecStatus {
    /// The exit code, if the server sent one.
    pub code: Option<u32>,
    /// The signal that ended it, such as "KILL", if any.
    pub signal: Option<String>,
}

impl ExecStatus {
    /// Whether the command exited with code 0.
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// What [`Session::run`] returns.
#[derive(Debug, Clone, Default)]
pub struct Output {
    pub stdout: Vec<u8>,
    pub stderr: String,
    pub status: ExecStatus,
}

#[derive(Default)]
struct ExecState {
    stderr: Vec<u8>,
    status: ExecStatus,
    finished: bool,
}

struct ExecShared {
    state: Mutex<ExecState>,
    done: Condvar,
    cancel: Notify,
    cancelled: AtomicBool,
    writer: ChannelWriteHalf<Msg>,
}

impl ExecShared {
    /// Stops reading and asks the server to close the channel. Does not block.
    fn cancel(self: &Arc<Self>) {
        if self.cancelled.swap(true, Ordering::SeqCst) {
            return;
        }
        self.cancel.notify_one();
        let me = self.clone();
        rt().spawn(async move {
            let _ = me.writer.close().await;
        });
    }

    fn finished(&self) -> bool {
        self.state.lock().map(|s| s.finished).unwrap_or(true)
    }
}

/// Cancels the command when the channel and its stdout and stdin are all dropped before it
/// ended, so no command is left running on the server. It also keeps the session open while
/// any of them is in use.
struct ExecGuard(Arc<ExecShared>, #[allow(dead_code)] Session);

impl Drop for ExecGuard {
    fn drop(&mut self) {
        if !self.0.finished() {
            self.0.cancel();
        }
    }
}

/// Moves channel messages to the reader, the stderr buffer and the exit status.
async fn pump(
    mut read: ChannelReadHalf,
    shared: Arc<ExecShared>,
    tx: mpsc::Sender<Bytes>,
    reply: oneshot::Sender<bool>,
) {
    let mut tx = Some(tx);
    let mut reply = Some(reply);
    loop {
        let msg = tokio::select! {
            _ = shared.cancel.notified() => break,
            m = read.wait() => m,
        };
        let Some(msg) = msg else { break };
        match msg {
            ChannelMsg::Success => {
                if let Some(r) = reply.take() {
                    let _ = r.send(true);
                }
            }
            ChannelMsg::Failure => {
                if let Some(r) = reply.take() {
                    let _ = r.send(false);
                }
            }
            ChannelMsg::Data { data } => {
                if let Some(sender) = &tx {
                    tokio::select! {
                        _ = shared.cancel.notified() => break,
                        r = sender.send(data) => if r.is_err() {
                            tx = None; // the reader is gone; discard the rest
                        },
                    }
                }
            }
            ChannelMsg::ExtendedData { data, ext: 1 } => {
                let mut s = shared.state.lock().unwrap();
                let room = MAX_STDERR.saturating_sub(s.stderr.len());
                s.stderr.extend_from_slice(&data[..data.len().min(room)]);
            }
            ChannelMsg::ExitStatus { exit_status } => {
                shared.state.lock().unwrap().status.code = Some(exit_status);
            }
            ChannelMsg::ExitSignal { signal_name, .. } => {
                shared.state.lock().unwrap().status.signal = Some(format!("{signal_name:?}"));
            }
            ChannelMsg::Eof => tx = None,
            ChannelMsg::Close => break,
            _ => {}
        }
    }
    drop(tx);
    drop(reply);
    let mut s = shared.state.lock().unwrap();
    s.finished = true;
    shared.done.notify_all();
}

/// A running command. `Read` reads its stdout and `Write` writes its stdin, or take them
/// with [`take_stdout`](Self::take_stdout) / [`take_stdin`](Self::take_stdin) to use them
/// on other threads. The command is cancelled if the channel, stdout and stdin are all
/// dropped before it ends.
pub struct ExecChannel {
    stdout: Option<ExecStdout>,
    stdin: Option<ExecStdin>,
    shared: Arc<ExecShared>,
    _guard: Arc<ExecGuard>,
}

impl ExecChannel {
    /// Takes stdout, to read on another thread. Reading the channel then gives end of file.
    pub fn take_stdout(&mut self) -> Option<ExecStdout> {
        self.stdout.take()
    }

    /// Takes stdin, to write on another thread. Writing the channel then fails.
    pub fn take_stdin(&mut self) -> Option<ExecStdin> {
        self.stdin.take()
    }

    /// Sends end of file on stdin.
    pub fn close_stdin(&mut self) {
        if let Some(mut w) = self.stdin.take() {
            w.close();
        }
    }

    /// The stderr received so far (all of it after [`wait`](Self::wait)), up to 1 MiB.
    pub fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.shared.state.lock().unwrap().stderr).into_owned()
    }

    /// Closes stdin, discards unread stdout still held by the channel, and waits for the
    /// command to end. If stdout was taken, read it to the end first (or cancel).
    pub fn wait(&mut self) -> ExecStatus {
        self.close_stdin();
        if let Some(mut out) = self.stdout.take() {
            let _ = io::copy(&mut out, &mut io::sink());
        }
        let mut s = self.shared.state.lock().unwrap();
        while !s.finished {
            s = self.shared.done.wait(s).unwrap();
        }
        s.status.clone()
    }

    /// [`wait`](Self::wait), then the exit code (None when the server sent none).
    pub fn exit_status(&mut self) -> Option<u32> {
        self.wait().code
    }

    /// Whether the channel has closed.
    pub fn is_finished(&self) -> bool {
        self.shared.finished()
    }

    /// A handle that cancels the command from any thread.
    pub fn canceller(&self) -> ExecCanceller {
        ExecCanceller(self.shared.clone())
    }

    /// Cancels the command: the channel is closed and readers see end of file.
    pub fn close(&self) {
        self.shared.cancel();
    }
}

impl Read for ExecChannel {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.stdout.as_mut() {
            Some(out) => out.read(buf),
            None => Ok(0),
        }
    }
}

impl Write for ExecChannel {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.stdin.as_mut() {
            Some(w) => w.write(buf),
            None => Err(io::Error::new(io::ErrorKind::BrokenPipe, "stdin is closed")),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Cancels a command from any thread; see [`ExecChannel::close`].
#[derive(Clone)]
pub struct ExecCanceller(Arc<ExecShared>);

impl ExecCanceller {
    pub fn cancel(&self) {
        self.0.cancel();
    }
}

/// A command's stdout. Reads block until data arrives; end of file when the command closes
/// its output, the channel closes, or the command is cancelled.
pub struct ExecStdout {
    rx: mpsc::Receiver<Bytes>,
    buf: Bytes,
    _guard: Arc<ExecGuard>,
}

impl Read for ExecStdout {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        while self.buf.is_empty() {
            match self.rx.blocking_recv() {
                Some(b) => self.buf = b,
                None => return Ok(0),
            }
        }
        let n = out.len().min(self.buf.len());
        out[..n].copy_from_slice(&self.buf[..n]);
        let _ = self.buf.split_to(n);
        Ok(n)
    }
}

/// A command's stdin. Dropping it sends end of file.
pub struct ExecStdin {
    shared: Arc<ExecShared>,
    closed: bool,
    _guard: Arc<ExecGuard>,
}

impl ExecStdin {
    /// Sends end of file.
    pub fn close(&mut self) {
        if !std::mem::replace(&mut self.closed, true) {
            let _ = rt().block_on(self.shared.writer.eof());
        }
    }
}

impl Write for ExecStdin {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.closed || self.shared.cancelled.load(Ordering::SeqCst) {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "stdin is closed"));
        }
        rt().block_on(self.shared.writer.data(buf))
            .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, e.to_string()))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for ExecStdin {
    fn drop(&mut self) {
        if !std::mem::replace(&mut self.closed, true) {
            let shared = self.shared.clone();
            rt().spawn(async move {
                let _ = shared.writer.eof().await;
            });
        }
    }
}

/// Interactive remote PTY shell backed by an authenticated [`Session`].
pub struct SshPtyChannel {
    stdout: ExecStdout,
    shared: Arc<ExecShared>,
    _guard: Arc<ExecGuard>,
}

impl SshPtyChannel {
    /// Splits off the blocking stdout reader so a background thread can pump output
    /// while the UI thread writes input and resize requests without contending.
    pub fn split(self) -> (ExecStdout, SshPtyWriter) {
        (
            self.stdout,
            SshPtyWriter {
                shared: self.shared,
                _guard: self._guard,
            },
        )
    }
}

/// Thread-safe handle for writing bytes, resizing, and closing an [`SshPtyChannel`].
#[derive(Clone)]
pub struct SshPtyWriter {
    shared: Arc<ExecShared>,
    _guard: Arc<ExecGuard>,
}

impl SshPtyWriter {
    pub fn write_all(&self, data: &[u8]) -> io::Result<()> {
        if self.shared.cancelled.load(Ordering::SeqCst) {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "ssh shell closed"));
        }
        let shared = self.shared.clone();
        let bytes = data.to_vec();
        rt().spawn(async move {
            let _ = shared.writer.data(&bytes[..]).await;
        });
        Ok(())
    }

    pub fn resize(&self, cols: u32, rows: u32) {
        if self.shared.cancelled.load(Ordering::SeqCst) {
            return;
        }
        let shared = self.shared.clone();
        rt().spawn(async move {
            let _ = shared.writer.window_change(cols.max(2), rows.max(1), 0, 0).await;
        });
    }

    pub fn close(&self) {
        self.shared.cancel();
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.shared.state.lock().ok().and_then(|s| s.status.code.map(|c| c as i32))
    }
}
