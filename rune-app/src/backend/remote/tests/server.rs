//! An in-process SSH server for the scan tests (the Go tests' `execServer` and
//! `latencyFixture`): password login, exec requests answered by canned replies or, on Unix,
//! by the local `/bin/sh` with a chosen PATH, and a normally read-only SFTP server for a local folder
//! with an optional delay per folder listing and a limit on open channels.

use crate::backend::sshc::{self, Connection, Session};
use russh::keys::{Algorithm, PrivateKey};
use russh::server::{self, Auth, Msg, Session as ServerSession};
use russh::{Channel, ChannelId, ChannelMsg, ChannelOpenFailure};
use russh_sftp::protocol::{Attrs, Data, File as SftpFile, FileAttributes, Handle, Name, OpenFlags, Status, StatusCode, Version};
use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

pub fn rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap())
}

/// A canned answer to a command.
#[derive(Clone, Default)]
pub struct Reply {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub code: u32,
    /// Keep the channel open after the output until the client closes it.
    pub hang: bool,
    /// Answers each line read on stdin (an interactive report program).
    pub respond: Option<Arc<dyn Fn(&str) -> Vec<u8> + Send + Sync>>,
}

pub type Fixture = Arc<dyn Fn(&str) -> Option<Reply> + Send + Sync>;

#[derive(Clone, Default)]
pub enum Exec {
    /// Exec requests are refused (an SFTP-only account).
    #[default]
    Refuse,
    Fixture(Fixture),
    /// `/bin/sh -c` with PATH and extra environment variables.
    #[cfg(unix)]
    Shell { path: String, env: Vec<(String, String)> },
}

#[derive(Clone, Default)]
pub struct Opts {
    /// The folder served over SFTP as "/" (use "/" to serve real paths).
    pub root: Option<PathBuf>,
    pub writable: bool,
    pub exec: Exec,
    /// Delay of every folder listing.
    pub list_delay: Duration,
    /// Session channels allowed at once (0: no limit).
    pub max_channels: usize,
}

pub struct TestServer {
    pub port: u16,
    pub fingerprint: String,
}

impl TestServer {
    /// The connection as the user enters it.
    pub fn conn(&self) -> Connection {
        Connection {
            host: "127.0.0.1".into(),
            port: self.port.to_string(),
            user: "test".into(),
            method: "password".into(),
            password: "test".into(),
            ..Default::default()
        }
    }

    /// A session, with the server's key trusted once (nothing is written).
    pub fn session(&self) -> Session {
        let c = self.conn();
        let check = sshc::host_key_status(&c).unwrap();
        assert_eq!(check.fingerprint, self.fingerprint);
        sshc::trust_host_key(&check, false).unwrap();
        Session::connect(&Connection { fingerprint: check.fingerprint, ..c }).unwrap()
    }
}

pub fn start(opts: Opts) -> TestServer {
    let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let fingerprint = {
        use russh::keys::PublicKeyBase64;
        use sha2::{Digest, Sha256};
        let sum = Sha256::digest(key.public_key().public_key_bytes());
        format!("SHA256:{}", data_encoding::BASE64_NOPAD.encode(&sum))
    };
    let config = Arc::new(server::Config {
        keys: vec![key],
        auth_rejection_time: Duration::from_millis(1),
        auth_rejection_time_initial: Some(Duration::ZERO),
        ..Default::default()
    });
    let listener = rt().block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
    let port = listener.local_addr().unwrap().port();
    let opts = Arc::new(opts);
    rt().spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let handler = Handler { opts: opts.clone(), channels: HashMap::new(), active: Arc::new(AtomicUsize::new(0)) };
            let config = config.clone();
            tokio::spawn(async move {
                if let Ok(running) = server::run_stream(config, socket, handler).await {
                    let _ = running.await;
                }
            });
        }
    });
    TestServer { port, fingerprint }
}

/// Counts an open channel until dropped.
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

struct Handler {
    opts: Arc<Opts>,
    channels: HashMap<ChannelId, (Channel<Msg>, Slot)>,
    active: Arc<AtomicUsize>,
}

impl server::Handler for Handler {
    type Error = russh::Error;

    async fn auth_password(&mut self, _user: &str, password: &str) -> Result<Auth, Self::Error> {
        Ok(if password == "test" { Auth::Accept } else { Auth::reject() })
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: server::ChannelOpenHandle,
        _session: &mut ServerSession,
    ) -> Result<(), Self::Error> {
        let limit = self.opts.max_channels;
        if limit > 0 && self.active.load(Ordering::SeqCst) >= limit {
            reply.reject(ChannelOpenFailure::AdministrativelyProhibited).await;
            return Ok(());
        }
        self.active.fetch_add(1, Ordering::SeqCst);
        self.channels.insert(channel.id(), (channel, Slot(self.active.clone())));
        reply.accept().await;
        Ok(())
    }

    async fn exec_request(&mut self, id: ChannelId, data: &[u8], session: &mut ServerSession) -> Result<(), Self::Error> {
        let command = String::from_utf8_lossy(data).into_owned();
        let Some((channel, slot)) = self.channels.remove(&id) else {
            return Ok(());
        };
        match self.opts.exec.clone() {
            Exec::Refuse => {
                session.channel_failure(id)?;
            }
            Exec::Fixture(f) => {
                session.channel_success(id)?;
                tokio::spawn(async move {
                    run_fixture(channel, f(&command)).await;
                    drop(slot);
                });
            }
            #[cfg(unix)]
            Exec::Shell { path, env } => {
                session.channel_success(id)?;
                tokio::spawn(async move {
                    run_shell(channel, command, path, env).await;
                    drop(slot);
                });
            }
        }
        Ok(())
    }

    async fn subsystem_request(&mut self, id: ChannelId, name: &str, session: &mut ServerSession) -> Result<(), Self::Error> {
        match (name, &self.opts.root, self.channels.remove(&id)) {
            ("sftp", Some(root), Some((channel, slot))) => {
                session.channel_success(id)?;
                let s = SftpServer {
                    writable: self.opts.writable,
                    root: root.clone(),
                    handles: HashMap::new(),
                    next: 0,
                    delay: self.opts.list_delay,
                    _slot: slot,
                };
                russh_sftp::server::run(channel.into_stream(), s).await;
            }
            _ => {
                // Refuse and close the channel. sshc's `Session::sftp` does not wait for the
                // reply to the subsystem request, so on a channel left open it would wait
                // for russh-sftp's init timeout (about 10 s) before failing.
                session.channel_failure(id)?;
                session.close(id)?;
            }
        }
        Ok(())
    }
}

async fn run_fixture(channel: Channel<Msg>, reply: Option<Reply>) {
    let (mut read, write) = channel.split();
    let Some(reply) = reply else {
        let _ = write.extended_data_bytes(1, &b"sh: not found\n"[..]).await;
        let _ = write.exit_status(127).await;
        let _ = write.eof().await;
        let _ = write.close().await;
        return;
    };
    if !reply.stdout.is_empty() {
        let _ = write.data_bytes(reply.stdout.clone()).await;
    }
    if !reply.stderr.is_empty() {
        let _ = write.extended_data_bytes(1, reply.stderr.clone()).await;
    }
    if let Some(respond) = &reply.respond {
        let mut pending = Vec::new();
        loop {
            match read.wait().await {
                Some(ChannelMsg::Data { data }) => {
                    pending.extend_from_slice(&data);
                    while let Some(i) = pending.iter().position(|&b| b == b'\n') {
                        let line: Vec<u8> = pending.drain(..=i).collect();
                        let out = respond(String::from_utf8_lossy(&line).trim());
                        if !out.is_empty() && write.data_bytes(out).await.is_err() {
                            return;
                        }
                    }
                }
                Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => break,
                _ => {}
            }
        }
    } else if reply.hang {
        while let Some(msg) = read.wait().await {
            if matches!(msg, ChannelMsg::Close) {
                return;
            }
        }
        return;
    }
    let _ = write.exit_status(reply.code).await;
    let _ = write.eof().await;
    let _ = write.close().await;
}

#[cfg(unix)]
async fn run_shell(channel: Channel<Msg>, command: String, path: String, env: Vec<(String, String)>) {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    let (mut read, write) = channel.split();
    let child = tokio::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(&command)
        .env_clear()
        .env("PATH", &path)
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(_) => {
            let _ = write.exit_status(127).await;
            let _ = write.close().await;
            return;
        }
    };
    let mut stdin = child.stdin.take();
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let mut out_w = write.make_writer();
    let mut err_w = write.make_writer_ext(Some(1));
    let out_task = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut stdout, &mut out_w).await;
        let _ = out_w.shutdown().await;
    });
    let err_task = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut stderr, &mut err_w).await;
    });
    let mut client_open = true;
    let status = loop {
        tokio::select! {
            st = child.wait() => break st.ok(),
            msg = read.wait(), if client_open => match msg {
                Some(ChannelMsg::Data { data }) => {
                    if let Some(s) = stdin.as_mut() {
                        let _ = s.write_all(&data).await;
                    }
                }
                Some(ChannelMsg::Eof) => stdin = None,
                Some(ChannelMsg::Close) | None => {
                    client_open = false;
                    stdin = None;
                    let _ = child.start_kill();
                }
                _ => {}
            },
        }
    };
    let _ = out_task.await;
    let _ = err_task.await;
    let code = status.and_then(|s| s.code()).map(|c| c as u32).unwrap_or(1);
    let _ = write.exit_status(code).await;
    let _ = write.eof().await;
    let _ = write.close().await;
}

/// Writes are opt-in and only support creating new entries.
struct SftpServer {
    writable: bool,
    root: PathBuf,
    handles: HashMap<String, Open>,
    next: u64,
    delay: Duration,
    _slot: Slot,
}

enum Open {
    Dir(Option<Vec<SftpFile>>),
    File(std::fs::File),
}

impl SftpServer {
    fn local(&self, path: &str) -> PathBuf {
        let mut p = self.root.clone();
        for part in path.split('/').filter(|s| !s.is_empty() && *s != ".") {
            p.push(part);
        }
        p
    }

    fn destination(&self, name: &str) -> Result<PathBuf, StatusCode> {
        if !self.writable {
            return Err(StatusCode::PermissionDenied);
        }
        let relative = crate::backend::archive::normalize_entry_path(name.trim_start_matches('/'))
            .map_err(|_| StatusCode::PermissionDenied)?;
        let file = self.root.join(relative);
        let parent = file.parent().ok_or(StatusCode::PermissionDenied)?.canonicalize().map_err(io_status)?;
        if !parent.starts_with(self.root.canonicalize().map_err(io_status)?) {
            return Err(StatusCode::PermissionDenied);
        }
        Ok(file)
    }

    fn add(&mut self, open: Open) -> String {
        self.next += 1;
        let h = self.next.to_string();
        self.handles.insert(h.clone(), open);
        h
    }
}

fn io_status(e: std::io::Error) -> StatusCode {
    if e.kind() == std::io::ErrorKind::NotFound { StatusCode::NoSuchFile } else { StatusCode::PermissionDenied }
}

impl russh_sftp::server::Handler for SftpServer {
    type Error = StatusCode;

    fn unimplemented(&self) -> StatusCode {
        StatusCode::OpUnsupported
    }

    async fn init(&mut self, _version: u32, _ext: HashMap<String, String>) -> Result<Version, StatusCode> {
        Ok(Version::new())
    }

    async fn realpath(&mut self, id: u32, path: String) -> Result<Name, StatusCode> {
        let path = if path.starts_with('/') { path } else { format!("/{path}") };
        Ok(Name { id, files: vec![SftpFile::dummy(path)] })
    }

    async fn opendir(&mut self, id: u32, path: String) -> Result<Handle, StatusCode> {
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        let mut files = Vec::new();
        for e in std::fs::read_dir(self.local(&path)).map_err(io_status)? {
            let e = e.map_err(io_status)?;
            let meta = std::fs::symlink_metadata(e.path()).map_err(io_status)?;
            let name = e.file_name().to_string_lossy().into_owned();
            files.push(SftpFile { filename: name.clone(), longname: name, attrs: FileAttributes::from(&meta) });
        }
        let handle = self.add(Open::Dir(Some(files)));
        Ok(Handle { id, handle: handle.into() })
    }

    async fn readdir(&mut self, id: u32, handle: russh_sftp::protocol::SftpHandle) -> Result<Name, StatusCode> {
        let key = String::from_utf8_lossy(handle.as_bytes()).into_owned();
        match self.handles.get_mut(&key) {
            Some(Open::Dir(files)) => match files.take() {
                Some(files) => Ok(Name { id, files }),
                None => Err(StatusCode::Eof),
            },
            _ => Err(StatusCode::Failure),
        }
    }

    async fn close(&mut self, id: u32, handle: russh_sftp::protocol::SftpHandle) -> Result<Status, StatusCode> {
        self.handles.remove(&*String::from_utf8_lossy(handle.as_bytes()));
        Ok(Status { id, status_code: StatusCode::Ok, error_message: "Ok".into(), language_tag: "en-US".into() })
    }

    async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, StatusCode> {
        let meta = std::fs::symlink_metadata(self.local(&path)).map_err(io_status)?;
        Ok(Attrs { id, attrs: FileAttributes::from(&meta) })
    }

    async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, StatusCode> {
        let meta = std::fs::metadata(self.local(&path)).map_err(io_status)?;
        Ok(Attrs { id, attrs: FileAttributes::from(&meta) })
    }

    async fn mkdir(&mut self, id: u32, path: String, _attrs: FileAttributes) -> Result<Status, StatusCode> {
        std::fs::create_dir(self.destination(&path)?).map_err(io_status)?;
        Ok(Status { id, status_code: StatusCode::Ok, error_message: "Ok".into(), language_tag: "en-US".into() })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: russh_sftp::protocol::SftpHandle,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, StatusCode> {
        use std::io::{Seek, Write};
        let Some(Open::File(f)) = self.handles.get_mut(&*String::from_utf8_lossy(handle.as_bytes())) else {
            return Err(StatusCode::Failure);
        };
        f.seek(std::io::SeekFrom::Start(offset)).map_err(io_status)?;
        f.write_all(&data).map_err(io_status)?;
        Ok(Status { id, status_code: StatusCode::Ok, error_message: "Ok".into(), language_tag: "en-US".into() })
    }

    async fn open(
        &mut self,
        id: u32,
        filename: String,
        flags: OpenFlags,
        _attrs: FileAttributes,
    ) -> Result<Handle, StatusCode> {
        let f = if flags.contains(OpenFlags::WRITE) {
            if !flags.contains(OpenFlags::CREATE | OpenFlags::EXCLUDE) {
                return Err(StatusCode::PermissionDenied);
            }
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(self.destination(&filename)?)
                .map_err(io_status)?
        } else {
            std::fs::File::open(self.local(&filename)).map_err(io_status)?
        };
        let handle = self.add(Open::File(f));
        Ok(Handle { id, handle: handle.into() })
    }

    async fn fstat(&mut self, id: u32, handle: russh_sftp::protocol::SftpHandle) -> Result<Attrs, StatusCode> {
        match self.handles.get(&*String::from_utf8_lossy(handle.as_bytes())) {
            Some(Open::File(f)) => Ok(Attrs { id, attrs: FileAttributes::from(&f.metadata().map_err(io_status)?) }),
            _ => Err(StatusCode::Failure),
        }
    }

    async fn read(&mut self, id: u32, handle: russh_sftp::protocol::SftpHandle, offset: u64, len: u32) -> Result<Data, StatusCode> {
        use std::io::Seek;
        let Some(Open::File(f)) = self.handles.get_mut(&*String::from_utf8_lossy(handle.as_bytes())) else {
            return Err(StatusCode::Failure);
        };
        f.seek(std::io::SeekFrom::Start(offset)).map_err(io_status)?;
        let mut data = vec![0u8; len as usize];
        let n = f.read(&mut data).map_err(io_status)?;
        if n == 0 {
            return Err(StatusCode::Eof);
        }
        data.truncate(n);
        Ok(Data { id, data })
    }
}
