//! Everything the app does on an SSH server: scanning it, keeping or browsing the results,
//! searching them, copying a media file from it, and monitoring it. Port of `scanner.go`,
//! `shellscan.go`, `remote_report.go` (with `remote_report.py`), `remote_helper.go` (with the
//! native helper in `helperbin/`), `open.go`'s `downloadRemote`, the remote half of
//! `monitor.go`, and the per-server parts of `machine.go`/`job.go`.
//!
//! # The flow
//!
//! The UI makes one [`RemoteMachine`] per server ([`RemoteMachine::new`] with an
//! [`sshc::Connection`]) and calls [`RemoteMachine::start_scan`] and/or
//! [`RemoteMachine::start_monitor`]. Each runs on its own thread:
//!
//! 1. *Resolving*: `ssh -G` fills in the SSH config ([`sshc::resolve`]).
//! 2. *Checking host key*: [`sshc::host_key_status`]. A [`sshc::Trust::New`] or
//!    [`sshc::Trust::Changed`] key stops the flow at [`ConnectPhase::HostKey`]; the UI asks
//!    (Trust once / Always trust, or warns about a changed key) and calls
//!    [`RemoteMachine::trust_host_key`], which resumes what was waiting, or
//!    [`RemoteMachine::reject_host_key`].
//! 3. *Connecting*: [`sshc::Session::connect`] pinned to the confirmed fingerprint. The
//!    session is shared: the scan, the report kept on the server, downloads and the monitor
//!    each use their own channel of it.
//! 4. *Scanning*, with [`RemoteProgress`] in [`ScanStatus::progress`], then done, error or
//!    cancelled. Poll [`RemoteMachine::status`]; [`RemoteMachine::cancel_scan`] stops it and
//!    really stops the command on the server.
//!
//! # Scan methods, in Go's order
//!
//! With "Fast server scan" ([`ScanOptions::server_helper`], only with
//! [`ScanOptions::server_report`]) the native Linux helper is stored once per version in
//! `~/.cache/kamkmdirstat` and keeps the detailed results on the server (mode
//! `remote-native`). Otherwise, or when it cannot run, `remote_report.py` does the same with
//! Python 3 (mode `remote`). Without a server report, or when neither can run, a `find`
//! script streams every entry back compressed (mode `shell`); without a shell, the folders
//! are listed over SFTP, several at once (mode `sftp`).
//!
//! # Results
//!
//! A scan fills a [`RemoteTree`], the remote counterpart of
//! [`crate::backend::tree_store::TreeStore`] with the same method shapes (`view`, `trail`,
//! `path`, `item`, `search`, `types`, `totals`, `close`). While a `shell`/`sftp` scan runs it
//! is a live in-memory tree the UI can browse; when it ends it moves to a `TreeStore` cache
//! file, as Go's `releaseMemory` does. A server report keeps only the overview and the last
//! 32 folders requested; everything else is asked of the server on demand. Deleting is never
//! offered for servers ([`DELETE_NOT_ALLOWED`]).
//!
//! All functions block; call them from plain threads, never from async code.

// The UI is wired to this module in a later round; until then parts of it are unused.
#![allow(dead_code, unused_imports)]

mod download;
mod findscan;
mod helper;
mod machine;
mod report;
mod scanner;
mod sftpscan;
mod tree;
mod util;

#[cfg(test)]
pub(crate) mod tests;

pub use download::{download_remote, local_file_name, opened_dir};
pub use findscan::find_script;
pub use helper::{helper_available, helper_uploads};
pub use machine::{ConnectPhase, MachineStatus, RemoteMachine, ScanPhase, ScanStatus, mode_note};
pub use report::{RemoteReport, ReportTransport, remote_report_command};
pub use scanner::{clean_remote_path, scan_into};
pub use tree::{RemoteTree, ResultsKind};

use crate::backend::sshc;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Errors kept per scan; more are only counted.
pub const MAX_REPORTED_ERRORS: usize = 200;
/// How long a program started on a server may take to send its header (wire.HeaderTimeout).
pub const HEADER_TIMEOUT: Duration = Duration::from_secs(20);
/// The error of a scan stopped with its cancel token.
pub const SCAN_CANCELLED: &str = "Scan cancelled.";
/// Go's answer when deleting is asked for on a server.
pub const DELETE_NOT_ALLOWED: &str = "Files on a server cannot be deleted from here.";

fn is_zero(v: &u64) -> bool {
    *v == 0
}
fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

/// Progress of a scan, in Go's `ScanProgress` JSON shape (the server programs send it).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RemoteProgress {
    pub files: u64,
    pub directories: u64,
    pub bytes: i64,
    #[serde(rename = "currentPath")]
    pub current_path: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub mode: String,
    /// Every listed entry.
    #[serde(skip_serializing_if = "is_zero")]
    pub entries: u64,
    /// The file system's used inode count when a whole file system is scanned, else 0.
    #[serde(skip_serializing_if = "is_zero")]
    pub expected: u64,
    /// Used space, for an estimate (local scans only; kept for the shape).
    #[serde(rename = "expectedBytes", skip_serializing_if = "is_zero_i64")]
    pub expected_bytes: i64,
}

/// What to scan on the server and how (the scan fields of Go's `Connection`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanOptions {
    /// An absolute path; empty means "/".
    pub path: String,
    /// Stay on one file system, like `du -x` ("Stay on this file system"). Over SFTP, which
    /// cannot see mount points, it skips /proc, /sys and /dev when scanning /.
    pub skip_virtual: bool,
    /// Keep the detailed results on the server (Python report or the native helper).
    pub server_report: bool,
    /// "Fast server scan": allow storing the native scanner in `~/.cache/kamkmdirstat` on
    /// Linux servers. Used only with `server_report`.
    pub server_helper: bool,
}

/// How a scan went (Go's `ScanResult` without the tree).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanResult {
    /// "remote-native", "remote", "shell" or "sftp"; empty if nothing ran.
    pub mode: String,
    pub files: u64,
    /// The first [`MAX_REPORTED_ERRORS`] problems.
    pub errors: Vec<String>,
    pub error_count: usize,
    /// Folders left out (/proc, /sys, /dev over SFTP).
    pub skipped: Vec<String>,
    pub notes: Vec<String>,
}

impl ScanResult {
    pub(crate) fn add_error(&mut self, message: String) {
        self.error_count += 1;
        if self.errors.len() < MAX_REPORTED_ERRORS {
            self.errors.push(message);
        }
    }
}

/// Receives progress while a scan runs. Called on the scanning thread.
pub type ProgressFn<'a> = &'a (dyn Fn(&RemoteProgress) + Send + Sync);

pub use crate::backend::monitor::CancelToken;
