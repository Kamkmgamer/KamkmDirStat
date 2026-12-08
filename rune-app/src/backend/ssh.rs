//! The SSH connection form's scan switches. Everything the app does on a server goes
//! through the pure-Rust SSH client ([`crate::backend::sshc`]) and the per-server
//! connection manager [`crate::backend::remote::RemoteMachine`]; the system `ssh` command is
//! only used by [`crate::backend::sshc::resolve`] to read the SSH config (`ssh -G`).

/// The scan settings of the SSH server form that are not text fields.
#[derive(Debug, Clone, Default)]
pub struct SshConfig {
    pub host: String,
    pub user: String,
    pub remote_path: String,
    /// "Stay on this file system".
    pub stay_on_fs: bool,
    /// "Fast server scan".
    pub fast_helper: bool,
}

impl SshConfig {
    /// user@host, or the host alone, as entered.
    pub fn target_spec(&self) -> String {
        let (host, user) = (self.host.trim(), self.user.trim());
        if user.is_empty() { host.to_string() } else { format!("{user}@{host}") }
    }

    /// The history key of the server as entered, before the SSH config resolves it.
    pub fn machine_key(&self) -> String {
        crate::backend::history::remote_key(self.user.trim(), self.host.trim(), "")
    }
}
