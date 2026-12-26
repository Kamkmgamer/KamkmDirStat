//! A pure-Rust SSH client (russh) with the Go app's connection, authentication and host
//! trust rules, exposed as a blocking API that plain threads can call.
//!
//! The usual flow, as in the Go app's connect dialog:
//!
//! 1. [`resolve`] asks OpenSSH (`ssh -G`, no shell) for the host, user, port, identity files,
//!    `IdentitiesOnly` and `IdentityAgent` that `~/.ssh/config` gives the host or alias.
//! 2. [`host_key_status`] connects only far enough to read the server's host key and says
//!    whether it is [`Trust::Known`], [`Trust::New`] or [`Trust::Changed`], with its SHA256
//!    fingerprint. Nothing is authenticated and no credential or agent is used.
//! 3. For a new or changed key the user chooses: [`trust_host_key`] with `always = false`
//!    ("Trust once") trusts the key in memory for this run; `always = true` ("Always trust")
//!    also saves it, with the host name hashed like `ssh-keygen -H`, in `known_hosts` beside
//!    the app settings.
//! 4. [`Session::connect`] connects and authenticates. It checks the host key first and fails
//!    with [`HOST_KEY_NOT_TRUSTED`] or [`HOST_KEY_CHANGED`] before any password is sent or any
//!    agent signs, unless the key is trusted (in the app's file, `~/.ssh/known_hosts`, or
//!    trusted once this run) and matches [`Connection::fingerprint`] when that is set.
//! 5. A [`Session`] is a cheap clonable handle. [`Session::exec`] runs commands, several at
//!    once if needed, each an [`ExecChannel`] with blocking `Read` (stdout) and `Write`
//!    (stdin); [`Session::sftp`] opens an [`Sftp`] client. [`Session::close`] from any thread
//!    ends the connection and everything running on it.
//!
//! All functions block the calling thread on an internal tokio runtime. Never call them from
//! inside an async task (they would panic); call them from plain threads, as the UI does for
//! all long-running work.

// The UI is wired to this module in a later round; until then nothing calls it.
#![allow(dead_code, unused_imports)]

mod auth;
mod config;
mod hosttrust;
mod session;
mod sftp;

#[cfg(test)]
mod tests;

pub use config::{endpoint, resolve, resolve_with_config};
pub use hosttrust::{HostKeyCheck, Trust, trusted_hosts_path};
pub use session::{
    ExecCanceller, ExecChannel, ExecStatus, ExecStdin, ExecStdout, Output, Session, SshPtyChannel,
    SshPtyWriter,
};
pub use sftp::{FileKind, RemoteEntry, RemoteStat, Sftp};

use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;

/// The error [`Session::connect`] gives for a server whose key the user has not trusted.
pub const HOST_KEY_NOT_TRUSTED: &str = "Verify the host key before connecting.";
/// The error [`Session::connect`] gives when the server's key differs from the trusted one.
pub const HOST_KEY_CHANGED: &str =
    "Server host key changed. Connect again and verify the new fingerprint.";
/// The error of a connection or transfer stopped through its cancel flag.
pub const CANCELLED: &str = "Cancelled.";

/// What the user entered to reach a server, as in the Go app. [`resolve`] fills the
/// SSH config fields (`identity_files`, `identities_only`, `agent_path`) and replaces an
/// alias in `host` with the real host name.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Connection {
    /// One SSH-config jump host. Its credentials are resolved independently.
    pub jump: Option<Box<Connection>>,
    pub host: String,
    /// Empty means 22.
    pub port: String,
    pub user: String,
    /// "password", "key", or "auto"/"agent"/"" for the SSH agent plus the config's identity
    /// files. An empty method with a password or key file means that method.
    pub method: String,
    pub password: String,
    /// A private key file for the "key" method; `passphrase` decrypts it.
    pub key_file: String,
    pub passphrase: String,
    /// The SHA256 fingerprint the user confirmed (`SHA256:...`). When set, the server must
    /// present this key, even if another key is trusted for it.
    pub fingerprint: String,
    /// IdentityFile entries from the SSH config, tried after the agent's keys.
    pub identity_files: Vec<String>,
    /// IdentitiesOnly: use only agent keys whose public key matches an identity file.
    pub identities_only: bool,
    /// IdentityAgent: an agent socket or Windows pipe, "none" to use no agent, or empty
    /// for `SSH_AUTH_SOCK` (and on Windows then the OpenSSH agent pipe).
    pub agent_path: String,
}

impl std::fmt::Debug for Connection {
    // Never print secrets in logs or test failures.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("method", &self.method)
            .field("password", &if self.password.is_empty() { "" } else { "***" })
            .field("key_file", &self.key_file)
            .field("passphrase", &if self.passphrase.is_empty() { "" } else { "***" })
            .field("fingerprint", &self.fingerprint)
            .field("identity_files", &self.identity_files)
            .field("identities_only", &self.identities_only)
            .field("agent_path", &self.agent_path)
            .finish()
    }
}

/// Connects only far enough to read the server's host key and tells whether it is trusted
/// in the app's `known_hosts`, in `~/.ssh/known_hosts`, or once during this run. It sends no
/// credentials and uses no agent.
pub fn host_key_status(c: &Connection) -> Result<HostKeyCheck, String> {
    host_key_status_cancellable(c, None)
}

/// [`host_key_status`] that gives up with [`CANCELLED`] once `cancel` is set.
pub fn host_key_status_cancellable(
    c: &Connection,
    cancel: Option<&AtomicBool>,
) -> Result<HostKeyCheck, String> {
    session::host_key_status_with(c, &hosttrust::TrustFiles::default_files(), cancel)
}

/// Trusts the key a [`host_key_status`] check found. `always = false` ("Trust once")
/// remembers it in memory until the app exits; `always = true` ("Always trust") also makes it
/// the only key trusted for that server in the app's `known_hosts`, replacing older lines for
/// the server atomically. `~/.ssh/known_hosts` is never written.
pub fn trust_host_key(check: &HostKeyCheck, always: bool) -> Result<(), String> {
    hosttrust::trust_host_key_in(check, always, &hosttrust::TrustFiles::default_files())
}

/// The runtime that drives every connection. Two worker threads are plenty: the work is
/// network-bound, and blocking calls run their own futures on the calling thread.
pub(crate) fn rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("sshc")
            .enable_all()
            .build()
            .expect("start the SSH runtime")
    })
}

/// Runs `fut` on the calling thread, stopping with [`CANCELLED`] once `cancel` is set.
fn block_on_cancellable<T>(
    cancel: Option<&AtomicBool>,
    fut: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    use std::sync::atomic::Ordering;
    let Some(flag) = cancel else {
        return rt().block_on(fut);
    };
    rt().block_on(async {
        let watch = async {
            loop {
                if flag.load(Ordering::Relaxed) {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        };
        tokio::select! {
            r = fut => r,
            _ = watch => Err(CANCELLED.to_string()),
        }
    })
}
