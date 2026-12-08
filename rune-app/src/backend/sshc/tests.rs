//! End-to-end tests against an in-process russh server, ports of auth_test.go and the host
//! trust parts of hosttrust_test.go, plus exec and SFTP round trips.

use super::hosttrust::{TrustFiles, hash_hostname, remember_host_key};
use super::session::{connect_with, host_key_status_with};
use super::*;
use russh::keys::{Algorithm, PrivateKey, PublicKeyBase64, ssh_key::LineEnding};
use russh::server::{self, Auth, Msg, Session as ServerSession};
use russh::{Channel, ChannelId, ChannelMsg};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

// ---------- fixtures ----------

fn temp_dir(name: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let d = std::env::temp_dir().join(format!(
        "sshc-{name}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn new_key() -> PrivateKey {
    PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap()
}

/// Trust files of their own, so tests never read or write the user's known_hosts.
fn trust_files(dir: &Path) -> TrustFiles {
    TrustFiles { app: dir.join("known_hosts"), others: vec![] }
}

#[derive(Default)]
struct ServerOpts {
    password: Option<String>,
    /// Public keys (wire format) allowed to log in.
    keys: Vec<Vec<u8>>,
    /// The folder served over SFTP as "/".
    root: Option<PathBuf>,
}

struct TestServer {
    port: u16,
    host_key: PrivateKey,
    /// Authentication requests received, of any method.
    auth_attempts: Arc<AtomicUsize>,
}

impl TestServer {
    fn conn(&self) -> Connection {
        Connection {
            host: "127.0.0.1".into(),
            port: self.port.to_string(),
            user: "test".into(),
            ..Default::default()
        }
    }

    fn fingerprint(&self) -> String {
        super::hosttrust::fingerprint_sha256(&self.host_key.public_key().public_key_bytes())
    }
}

fn start_server(opts: ServerOpts) -> TestServer {
    start_server_with_key(opts, new_key())
}

fn start_server_with_key(opts: ServerOpts, host_key: PrivateKey) -> TestServer {
    let config = Arc::new(server::Config {
        keys: vec![host_key.clone()],
        auth_rejection_time: Duration::from_millis(1),
        auth_rejection_time_initial: Some(Duration::ZERO),
        ..Default::default()
    });
    let listener = rt().block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
    let port = listener.local_addr().unwrap().port();
    let opts = Arc::new(opts);
    let auth_attempts = Arc::new(AtomicUsize::new(0));
    let attempts = auth_attempts.clone();
    rt().spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let handler = TestHandler {
                opts: opts.clone(),
                channels: HashMap::new(),
                attempts: attempts.clone(),
            };
            let config = config.clone();
            tokio::spawn(async move {
                if let Ok(running) = server::run_stream(config, socket, handler).await {
                    let _ = running.await;
                }
            });
        }
    });
    TestServer { port, host_key, auth_attempts }
}

struct TestHandler {
    opts: Arc<ServerOpts>,
    channels: HashMap<ChannelId, Channel<Msg>>,
    attempts: Arc<AtomicUsize>,
}

impl server::Handler for TestHandler {
    type Error = russh::Error;

    async fn auth_password(&mut self, _user: &str, password: &str) -> Result<Auth, Self::Error> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        Ok(if self.opts.password.as_deref() == Some(password) { Auth::Accept } else { Auth::reject() })
    }

    async fn auth_publickey_offered(
        &mut self,
        _user: &str,
        offer: server::PublicKeyOffer<'_>,
    ) -> Result<Auth, Self::Error> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let blob = offer.public_key.public_key_bytes();
        Ok(if self.opts.keys.contains(&blob) { Auth::Accept } else { Auth::reject() })
    }

    async fn auth_publickey(&mut self, _user: &str, key: server::VerifiedPublicKey<'_>) -> Result<Auth, Self::Error> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let blob = key.public_key.public_key_bytes();
        Ok(if self.opts.keys.contains(&blob) { Auth::Accept } else { Auth::reject() })
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: server::ChannelOpenHandle,
        _session: &mut ServerSession,
    ) -> Result<(), Self::Error> {
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn exec_request(&mut self, id: ChannelId, data: &[u8], session: &mut ServerSession) -> Result<(), Self::Error> {
        let command = String::from_utf8_lossy(data).into_owned();
        let Some(channel) = self.channels.remove(&id) else {
            return Ok(());
        };
        if command == "refuse" {
            session.channel_failure(id)?;
            return Ok(());
        }
        session.channel_success(id)?;
        tokio::spawn(run_command(channel, command));
        Ok(())
    }

    async fn subsystem_request(&mut self, id: ChannelId, name: &str, session: &mut ServerSession) -> Result<(), Self::Error> {
        match (name, &self.opts.root, self.channels.remove(&id)) {
            ("sftp", Some(root), Some(channel)) => {
                session.channel_success(id)?;
                russh_sftp::server::run(channel.into_stream(), SftpServer::new(root.clone())).await;
            }
            _ => session.channel_failure(id)?,
        }
        Ok(())
    }
}

const BIG: usize = 4 << 20;

/// The commands the test server knows.
async fn run_command(mut ch: Channel<Msg>, command: String) {
    let mut code = 0;
    match command.as_str() {
        "echo hello" => {
            let _ = ch.data(&b"hello\n"[..]).await;
        }
        "cat" => loop {
            match ch.wait().await {
                Some(ChannelMsg::Data { data }) => {
                    let _ = ch.data(&data[..]).await;
                }
                Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => break,
                _ => {}
            }
        },
        "fail" => {
            let _ = ch.extended_data(1, &b"boom\n"[..]).await;
            code = 3;
        }
        "big" => {
            let chunk: Vec<u8> = (0..32768u32).map(|i| (i % 251) as u8).collect();
            for _ in 0..BIG / chunk.len() {
                if ch.data(&chunk[..]).await.is_err() {
                    return;
                }
            }
        }
        "sleep" => {
            while let Some(msg) = ch.wait().await {
                if matches!(msg, ChannelMsg::Close) {
                    break;
                }
            }
            return;
        }
        _ => {
            let _ = ch.extended_data(1, &b"not found\n"[..]).await;
            code = 127;
        }
    }
    let _ = ch.exit_status(code).await;
    let _ = ch.eof().await;
    let _ = ch.close().await;
}

/// A read-only SFTP server for a local folder.
struct SftpServer {
    root: PathBuf,
    handles: HashMap<String, Open>,
    next: u64,
}

enum Open {
    Dir(Option<Vec<russh_sftp::protocol::File>>),
    File(std::fs::File),
}

impl SftpServer {
    fn new(root: PathBuf) -> Self {
        SftpServer { root, handles: HashMap::new(), next: 0 }
    }

    fn local(&self, path: &str) -> PathBuf {
        let mut p = self.root.clone();
        for part in path.split('/').filter(|s| !s.is_empty() && *s != ".") {
            p.push(part);
        }
        p
    }

    fn add(&mut self, open: Open) -> String {
        self.next += 1;
        let h = self.next.to_string();
        self.handles.insert(h.clone(), open);
        h
    }
}

use russh_sftp::protocol::{Attrs, Data, File as SftpFile, FileAttributes, Handle, Name, OpenFlags, Status, StatusCode, Version};

fn io_status(e: std::io::Error) -> StatusCode {
    if e.kind() == std::io::ErrorKind::NotFound { StatusCode::NoSuchFile } else { StatusCode::Failure }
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

    async fn open(&mut self, id: u32, filename: String, _flags: OpenFlags, _attrs: FileAttributes) -> Result<Handle, StatusCode> {
        let f = std::fs::File::open(self.local(&filename)).map_err(io_status)?;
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

/// Checks the server's key and trusts it once, as the dialog's "Trust once".
fn trust_once(c: &Connection, files: &TrustFiles) -> HostKeyCheck {
    let check = host_key_status_with(c, files, None).unwrap();
    hosttrust::trust_host_key_in(&check, false, files).unwrap();
    check
}

// ---------- tests ----------

#[test]
fn password_authentication_after_host_key_check() {
    let server = start_server(ServerOpts { password: Some("s3cret".into()), ..Default::default() });
    let dir = temp_dir("password");
    let files = trust_files(&dir);
    let c = Connection { method: "password".into(), password: "s3cret".into(), ..server.conn() };

    let check = host_key_status_with(&c, &files, None).unwrap();
    assert_eq!(check.trust, Trust::New);
    assert_eq!(check.fingerprint, server.fingerprint());
    assert_eq!(check.key_type, "ssh-ed25519");
    assert_eq!(check.hostname, format!("127.0.0.1:{}", server.port));

    // Nothing is sent to a server whose key is not trusted.
    let err = connect_with(&c, &files, None).err().unwrap();
    assert_eq!(err, HOST_KEY_NOT_TRUSTED);
    assert_eq!(server.auth_attempts.load(Ordering::SeqCst), 0, "a credential was sent before the host key was trusted");

    hosttrust::trust_host_key_in(&check, false, &files).unwrap();
    assert_eq!(host_key_status_with(&c, &files, None).unwrap().trust, Trust::Known, "trusted once this run");
    assert!(!files.app.exists(), "Trust once writes nothing");
    let session = connect_with(&c, &files, None).unwrap();
    assert_eq!(session.host_key().fingerprint, server.fingerprint());
    let out = session.run("echo hello", None).unwrap();
    assert_eq!(out.stdout, b"hello\n");
    assert!(out.status.success());

    let wrong = Connection { password: "nope".into(), ..c.clone() };
    let err = connect_with(&wrong, &files, None).err().unwrap();
    assert!(err.starts_with("SSH connection: ") && err.contains("unable to authenticate"), "{err}");
    let empty = Connection { password: String::new(), ..c.clone() };
    assert_eq!(connect_with(&empty, &files, None).err().unwrap(), "Enter an SSH password.");
    // An empty method with a password means password authentication.
    let implicit = Connection { method: String::new(), ..c.clone() };
    connect_with(&implicit, &files, None).unwrap();
}

#[test]
fn private_key_with_passphrase_and_identity_files() {
    let user_key = new_key();
    let server = start_server(ServerOpts { keys: vec![user_key.public_key().public_key_bytes()], ..Default::default() });
    let dir = temp_dir("keys");
    let files = trust_files(&dir);
    let base = server.conn();
    trust_once(&base, &files);

    let encrypted = dir.join("id_encrypted");
    let enc = user_key.encrypt(&mut rand::rng(), "pass phrase").unwrap();
    std::fs::write(&encrypted, enc.to_openssh(LineEnding::LF).unwrap().as_bytes()).unwrap();
    let plain = dir.join("id_plain");
    std::fs::write(&plain, user_key.to_openssh(LineEnding::LF).unwrap().as_bytes()).unwrap();
    let path = |p: &Path| p.to_string_lossy().into_owned();

    let key = Connection { method: "key".into(), key_file: path(&encrypted), passphrase: "pass phrase".into(), ..base.clone() };
    let session = connect_with(&key, &files, None).unwrap();
    assert_eq!(session.run("echo hello", None).unwrap().stdout, b"hello\n");

    let no_pass = Connection { passphrase: String::new(), ..key.clone() };
    let err = connect_with(&no_pass, &files, None).err().unwrap();
    assert!(err.starts_with("read private key: "), "{err}");
    let wrong_pass = Connection { passphrase: "wrong".into(), ..key.clone() };
    assert!(connect_with(&wrong_pass, &files, None).err().unwrap().starts_with("read private key: "));
    let missing = Connection { key_file: String::new(), ..key.clone() };
    assert_eq!(connect_with(&missing, &files, None).err().unwrap(), "Enter a private key path.");

    // Agent-free key authentication with the SSH config's identity files.
    let auto = Connection {
        method: "auto".into(),
        agent_path: "none".into(),
        identity_files: vec![path(&dir.join("does-not-exist")), path(&plain)],
        ..base.clone()
    };
    connect_with(&auto, &files, None).unwrap();
    let only = Connection { identities_only: true, ..auto.clone() };
    connect_with(&only, &files, None).unwrap();

    // An encrypted identity file cannot be used without the agent.
    let enc_only = Connection { identity_files: vec![path(&encrypted)], ..auto.clone() };
    let err = connect_with(&enc_only, &files, None).err().unwrap();
    assert!(
        err.starts_with("No usable SSH key found. Add your encrypted key to ssh-agent or select Private key and enter its passphrase: "),
        "{err}"
    );
    let nothing = Connection { identity_files: vec![], ..auto.clone() };
    assert_eq!(
        connect_with(&nothing, &files, None).err().unwrap(),
        "No usable SSH key found in the agent or SSH config. Add a key or select Private key."
    );

    // A key the server does not accept.
    let other = dir.join("id_other");
    std::fs::write(&other, new_key().to_openssh(LineEnding::LF).unwrap().as_bytes()).unwrap();
    let rejected = Connection { identity_files: vec![path(&other)], ..auto };
    let err = connect_with(&rejected, &files, None).err().unwrap();
    assert!(err.contains("unable to authenticate"), "{err}");
}

/// Starts an SSH agent holding `key` and returns its address.
fn start_agent(key: &PrivateKey) -> String {
    #[cfg(unix)]
    let address = {
        let path = temp_dir("agent").join("agent.sock");
        let listener = rt().block_on(async { tokio::net::UnixListener::bind(&path) }).unwrap();
        let stream = futures::stream::unfold(listener, |l| async move {
            let r = l.accept().await.map(|(s, _)| s);
            Some((r, l))
        });
        rt().spawn(russh::keys::agent::server::serve(Box::pin(stream), ()));
        path.to_string_lossy().into_owned()
    };
    #[cfg(windows)]
    let address = {
        use tokio::net::windows::named_pipe::ServerOptions;
        static N: AtomicUsize = AtomicUsize::new(0);
        let name = format!(r"\\.\pipe\sshc-test-agent-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst));
        let first = rt()
            .block_on(async { ServerOptions::new().first_pipe_instance(true).create(&name) })
            .unwrap();
        let stream = futures::stream::unfold((first, name.clone()), |(server, name)| async move {
            let r = server.connect().await.map(|_| server);
            let next = ServerOptions::new().create(&name).ok()?;
            Some((r, (next, name)))
        });
        rt().spawn(russh::keys::agent::server::serve(Box::pin(stream), ()));
        name
    };
    let key = key.clone();
    let addr = address.clone();
    rt().block_on(async move {
        let mut client = super::auth::dial_agent(&addr).await.unwrap();
        client.add_identity(&key, &[]).await.unwrap();
    });
    address
}

/// Port of TestAgentAuthentication.
#[test]
fn agent_authentication() {
    let user_key = new_key();
    let server = start_server(ServerOpts { keys: vec![user_key.public_key().public_key_bytes()], ..Default::default() });
    let dir = temp_dir("agent-auth");
    let files = trust_files(&dir);
    let agent = start_agent(&user_key);
    let c = Connection { method: "auto".into(), agent_path: agent.clone(), ..server.conn() };

    // No agent key is offered before the host key is trusted.
    assert_eq!(connect_with(&c, &files, None).err().unwrap(), HOST_KEY_NOT_TRUSTED);
    assert_eq!(server.auth_attempts.load(Ordering::SeqCst), 0);

    trust_once(&c, &files);
    let session = connect_with(&c, &files, None).unwrap();
    assert_eq!(session.run("echo hello", None).unwrap().stdout, b"hello\n");

    // IdentitiesOnly must reject unrelated agent keys.
    let only = Connection { identities_only: true, ..c.clone() };
    let err = connect_with(&only, &files, None).err().unwrap();
    assert!(err.contains("No usable SSH key"), "{err}");

    // ...and keep the agent key that matches an identity file's public key.
    let pub_file = dir.join("id_agent");
    std::fs::write(dir.join("id_agent.pub"), user_key.public_key().to_openssh().unwrap()).unwrap();
    let matching = Connection { identity_files: vec![pub_file.to_string_lossy().into_owned()], ..only };
    connect_with(&matching, &files, None).unwrap();

    // A missing agent is reported.
    #[cfg(windows)]
    let missing = r"\\.\pipe\sshc-test-no-such-agent".to_string();
    #[cfg(unix)]
    let missing = dir.join("no-agent.sock").to_string_lossy().into_owned();
    let none = Connection { agent_path: missing, ..c };
    let err = connect_with(&none, &files, None).err().unwrap();
    assert!(err.starts_with("No usable SSH key found. Start ssh-agent and add a key, or select a private key: "), "{err}");
}

#[test]
fn host_key_known_new_changed_and_always_trust() {
    let dir = temp_dir("hostkeys");
    let files = trust_files(&dir);
    let server = start_server(ServerOpts { password: Some("pw".into()), ..Default::default() });
    let c = Connection { method: "password".into(), password: "pw".into(), ..server.conn() };
    let hostname = format!("127.0.0.1:{}", server.port);

    // Another key trusted for this server makes it Changed, and connecting is refused.
    remember_host_key(&files.app, &hostname, &new_key().public_key().public_key_bytes()).unwrap();
    let check = host_key_status_with(&c, &files, None).unwrap();
    assert_eq!(check.trust, Trust::Changed);
    assert_eq!(connect_with(&c, &files, None).err().unwrap(), HOST_KEY_CHANGED);
    assert_eq!(server.auth_attempts.load(Ordering::SeqCst), 0);

    // Always trust replaces the old line for this server, hashed.
    let keep = "other.example ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIH+GY76UXGRQ5bgFKUaeEVnYwuBa1xDA1kRD1WbPgz+2";
    let mut text = std::fs::read_to_string(&files.app).unwrap();
    text.push_str(keep);
    text.push('\n');
    std::fs::write(&files.app, text).unwrap();
    hosttrust::trust_host_key_in(&check, true, &files).unwrap();
    let saved = std::fs::read_to_string(&files.app).unwrap();
    let lines: Vec<&str> = saved.lines().collect();
    assert_eq!(lines.len(), 2, "{saved}");
    assert!(lines.contains(&keep), "other servers' lines are kept");
    let mine = lines.iter().find(|l| **l != keep).unwrap();
    assert!(mine.starts_with("|1|") && !mine.contains("127.0.0.1"), "host names must be saved hashed: {mine}");
    let blob = server.host_key.public_key().public_key_bytes();
    assert!(mine.ends_with(&format!(" ssh-ed25519 {}", data_encoding::BASE64.encode(&blob))));
    let only_file = TrustFiles { app: files.app.clone(), others: vec![] };
    assert_eq!(super::hosttrust::check_host_key(&hostname, &blob, &[only_file.app.clone()]), Trust::Known);
    assert_eq!(host_key_status_with(&c, &files, None).unwrap().trust, Trust::Known);
    connect_with(&c, &files, None).unwrap();

    // A confirmed fingerprint must match even when the key is trusted.
    let pinned = Connection { fingerprint: "SHA256:not-this-one".into(), ..c.clone() };
    assert_eq!(connect_with(&pinned, &files, None).err().unwrap(), HOST_KEY_CHANGED);
    let pinned = Connection { fingerprint: server.fingerprint(), ..c.clone() };
    connect_with(&pinned, &files, None).unwrap();
}

#[test]
fn user_known_hosts_hashed_and_revoked() {
    let dir = temp_dir("userhosts");
    let server = start_server(ServerOpts { password: Some("pw".into()), ..Default::default() });
    let c = Connection { method: "password".into(), password: "pw".into(), ..server.conn() };
    let blob = server.host_key.public_key().public_key_bytes();
    let b64 = data_encoding::BASE64.encode(&blob);
    let user_file = dir.join("user_known_hosts");
    let files = TrustFiles { app: dir.join("app_known_hosts"), others: vec![user_file.clone()] };

    // A hashed entry in ~/.ssh/known_hosts, as ssh-keygen -H writes, is trusted.
    let hashed = hash_hostname(&format!("[127.0.0.1]:{}", server.port));
    std::fs::write(&user_file, format!("{hashed} ssh-ed25519 {b64}\n")).unwrap();
    assert_eq!(host_key_status_with(&c, &files, None).unwrap().trust, Trust::Known);
    connect_with(&c, &files, None).unwrap();
    assert!(!files.app.exists(), "the user's file is read, the app's is not written");

    // So is a plain one; a revoked key never is.
    std::fs::write(&user_file, format!("[127.0.0.1]:{} ssh-ed25519 {b64}\n", server.port)).unwrap();
    assert_eq!(host_key_status_with(&c, &files, None).unwrap().trust, Trust::Known);
    std::fs::write(&user_file, format!("[127.0.0.1]:{} ssh-ed25519 {b64}\n@revoked * ssh-ed25519 {b64}\n", server.port)).unwrap();
    assert_eq!(host_key_status_with(&c, &files, None).unwrap().trust, Trust::Changed);
    assert_eq!(connect_with(&c, &files, None).err().unwrap(), HOST_KEY_CHANGED);
}

fn password_session(server: &TestServer, dir: &Path) -> Session {
    let files = trust_files(dir);
    let c = Connection { method: "password".into(), password: "pw".into(), ..server.conn() };
    trust_once(&c, &files);
    connect_with(&c, &files, None).unwrap()
}

#[test]
fn exec_round_trips() {
    let server = start_server(ServerOpts { password: Some("pw".into()), ..Default::default() });
    let dir = temp_dir("exec");
    let session = password_session(&server, &dir);

    // stdin to stdout through the server, with stdout read on another thread.
    let mut ch = session.exec("cat").unwrap();
    let mut out = ch.take_stdout().unwrap();
    let reader = std::thread::spawn(move || {
        let mut v = Vec::new();
        out.read_to_end(&mut v).unwrap();
        v
    });
    let input: Vec<u8> = (0..200_000u32).map(|i| (i % 253) as u8).collect();
    ch.write_all(&input).unwrap();
    ch.close_stdin();
    assert_eq!(reader.join().unwrap(), input);
    assert_eq!(ch.wait(), ExecStatus { code: Some(0), signal: None });

    // stderr and the exit code.
    let out = session.run("fail", None).unwrap();
    assert_eq!(out.stderr, "boom\n");
    assert_eq!(out.status.code, Some(3));
    assert!(!out.status.success());
    let out = session.run("cat", Some(b"fed")).unwrap();
    assert_eq!(out.stdout, b"fed");
    assert_eq!(session.exec("refuse").err().unwrap(), "ssh: command failed");

    // Several channels at once on one session.
    let threads: Vec<_> = (0..4)
        .map(|i| {
            let s = session.clone();
            std::thread::spawn(move || {
                let mut ch = s.exec("cat").unwrap();
                let msg = format!("channel {i} ").repeat(5000);
                let mut stdout = ch.take_stdout().unwrap();
                let mut stdin = ch.take_stdin().unwrap();
                let data = msg.clone();
                let writer = std::thread::spawn(move || {
                    stdin.write_all(data.as_bytes()).unwrap();
                    stdin.close();
                });
                let mut got = String::new();
                stdout.read_to_string(&mut got).unwrap();
                writer.join().unwrap();
                assert_eq!(got, msg);
                ch.exit_status()
            })
        })
        .collect();
    for t in threads {
        assert_eq!(t.join().unwrap(), Some(0));
    }

    // A large output arrives whole.
    let mut ch = session.exec("big").unwrap();
    let mut v = Vec::new();
    ch.read_to_end(&mut v).unwrap();
    assert_eq!(v.len(), BIG);
    assert!(v.iter().take(32768).enumerate().all(|(i, b)| *b == (i % 251) as u8));
    assert_eq!(ch.exit_status(), Some(0));

    // A running command keeps the connection open after the last session handle is gone.
    let mut ch = {
        let s = session.clone();
        let ch = s.exec("cat").unwrap();
        drop(s);
        ch
    };
    let lone = password_session(&server, &dir);
    let mut lone_ch = lone.exec("cat").unwrap();
    drop(lone);
    lone_ch.write_all(b"still here").unwrap();
    lone_ch.close_stdin();
    let mut got = Vec::new();
    lone_ch.read_to_end(&mut got).unwrap();
    assert_eq!(got, b"still here");
    assert_eq!(lone_ch.exit_status(), Some(0));
    ch.close();
    ch.wait();

    // Cancelling from another thread ends a blocked read.
    let mut ch = session.exec("sleep").unwrap();
    let mut stdout = ch.take_stdout().unwrap();
    let cancel = ch.canceller();
    let reader = std::thread::spawn(move || {
        let mut v = Vec::new();
        stdout.read_to_end(&mut v).map(|_| v.len())
    });
    std::thread::sleep(Duration::from_millis(100));
    let started = Instant::now();
    cancel.cancel();
    assert_eq!(reader.join().unwrap().unwrap(), 0);
    assert!(started.elapsed() < Duration::from_secs(5));
    let status = ch.wait();
    assert_eq!(status.code, None);

    // Closing the session ends everything on it.
    let mut ch = session.exec("sleep").unwrap();
    let s2 = session.clone();
    let closer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        s2.close();
    });
    let mut v = Vec::new();
    let _ = ch.read_to_end(&mut v);
    closer.join().unwrap();
    ch.wait();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !session.is_closed() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(session.is_closed());
    assert!(session.exec("echo hello").is_err());
}

#[test]
fn sftp_listing_and_download() {
    let root = temp_dir("sftp-root");
    std::fs::write(root.join("a.txt"), b"hello sftp").unwrap();
    std::fs::create_dir(root.join("sub")).unwrap();
    let big: Vec<u8> = (0..(1_500_000u32)).map(|i| (i * 7 % 256) as u8).collect();
    std::fs::write(root.join("b.bin"), &big).unwrap();
    let server = start_server(ServerOpts { password: Some("pw".into()), root: Some(root.clone()), ..Default::default() });
    let dir = temp_dir("sftp");
    let session = password_session(&server, &dir);

    let sftp = session.sftp().unwrap();
    let mut entries = sftp.read_dir("/").unwrap();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let names: Vec<_> = entries.iter().map(|e| (e.name.as_str(), e.kind)).collect();
    assert_eq!(names, vec![("a.txt", FileKind::File), ("b.bin", FileKind::File), ("sub", FileKind::Dir)]);
    assert_eq!(entries[0].size, 10);
    assert_eq!(entries[1].size, big.len() as u64);
    assert!(entries[0].mtime.unwrap() > 1_600_000_000);
    assert_eq!(entries[2].mode & 0o170000, 0o040000);

    let st = sftp.lstat("/a.txt").unwrap();
    assert_eq!((st.size, st.kind), (10, FileKind::File));
    assert_eq!(sftp.stat("/sub").unwrap().kind, FileKind::Dir);
    assert!(sftp.lstat("/missing").is_err());

    // Two SFTP channels at once.
    let second = session.sftp().unwrap();
    assert_eq!(second.read_dir("/sub").unwrap().len(), 0);

    let local = dir.join("b.copy");
    let mut calls = Vec::new();
    let n = sftp
        .download("/b.bin", &local, &mut |done, total| calls.push((done, total)), &AtomicBool::new(false))
        .unwrap();
    assert_eq!(n, big.len() as u64);
    assert_eq!(std::fs::read(&local).unwrap(), big);
    assert_eq!(calls.last(), Some(&(big.len() as u64, big.len() as u64)));
    assert!(calls.windows(2).all(|w| w[0].0 <= w[1].0));

    let cancelled = dir.join("cancelled.copy");
    let err = sftp
        .download("/b.bin", &cancelled, &mut |_, _| {}, &AtomicBool::new(true))
        .unwrap_err();
    assert_eq!(err, CANCELLED);
    assert!(!cancelled.exists(), "a cancelled download leaves no partial file");
    assert!(sftp.download("/missing", &dir.join("x"), &mut |_, _| {}, &AtomicBool::new(false)).is_err());
}

/// A server that refuses the SFTP subsystem but leaves the channel open: `sftp()` must fail
/// on the refusal, not after russh-sftp's init timeout.
#[test]
fn sftp_refused_fails_fast() {
    let server = start_server(ServerOpts { password: Some("pw".into()), ..Default::default() });
    let dir = temp_dir("sftp-refused");
    let session = password_session(&server, &dir);
    let started = std::time::Instant::now();
    let err = session.sftp().err().expect("SFTP is refused");
    assert_eq!(err, super::sftp::SFTP_REFUSED);
    assert!(started.elapsed() < std::time::Duration::from_secs(3), "took {:?}", started.elapsed());
    // The session still works afterwards.
    assert_eq!(session.run("echo hello", None).unwrap().stdout, b"hello
");
}

#[test]
fn connection_errors() {
    let dir = temp_dir("errors");
    let files = trust_files(&dir);
    let c = Connection { host: "127.0.0.1".into(), port: "1".into(), user: "u".into(), ..Default::default() };
    let err = host_key_status_with(&c, &files, None).unwrap_err();
    assert!(err.starts_with("connect: "), "{err}");
    let no_user = Connection { user: String::new(), ..c.clone() };
    assert_eq!(host_key_status_with(&no_user, &files, None).unwrap_err(), "Enter an SSH username.");
    let bad = Connection { host: String::new(), ..c.clone() };
    assert_eq!(host_key_status_with(&bad, &files, None).unwrap_err(), "Enter a valid host name or IP address.");

    // A connection attempt stops once cancelled: a listener that never answers.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let silent = Connection { port: port.to_string(), ..c };
    let flag = Arc::new(AtomicBool::new(false));
    let f = flag.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        f.store(true, Ordering::SeqCst);
    });
    let started = Instant::now();
    assert_eq!(host_key_status_with(&silent, &files, Some(&flag)).unwrap_err(), CANCELLED);
    assert!(started.elapsed() < Duration::from_secs(5));
    drop(listener);
}

/// Connects to a real server through the same path the window uses. Skipped unless
/// SSE_LIVE_HOST names an SSH host or config alias. It trusts the host key it is shown (once,
/// in memory), so only point it at a server you already trust. Run with
/// `cargo test sshc::tests::live -- --ignored --nocapture`.
#[test]
#[ignore]
fn live() {
    let Ok(host) = std::env::var("SSE_LIVE_HOST") else {
        eprintln!("set SSE_LIVE_HOST to connect to a real server");
        return;
    };
    let root = std::env::var("SSE_LIVE_PATH").unwrap_or_else(|_| "/".into());
    let c = resolve(&Connection { host, method: "auto".into(), ..Default::default() }).unwrap();
    let check = host_key_status(&c).unwrap();
    eprintln!("host key {} {} ({})", check.key_type, check.fingerprint, check.trust.as_str());
    trust_host_key(&check, false).unwrap();
    let c = Connection { fingerprint: check.fingerprint.clone(), ..c };
    let started = Instant::now();
    let session = Session::connect(&c).unwrap();
    eprintln!("connected in {:?}", started.elapsed());
    let out = session.run("uname -a", None).unwrap();
    eprintln!("uname: {} (exit {:?})", String::from_utf8_lossy(&out.stdout).trim(), out.status.code);
    let sftp = session.sftp().unwrap();
    let entries = sftp.read_dir(&root).unwrap();
    eprintln!("{} entries in {root}", entries.len());
    for e in entries.iter().take(12) {
        eprintln!("  {:<28} {:>12} {:?}", e.name, e.size, e.kind);
    }
    session.close();
}

