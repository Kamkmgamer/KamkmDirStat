//! Searches every drive of this computer without a scan, ported from `internal/driveindex`.
//!
//! Searching every drive does not need a scan. Each drive has an index of every file and
//! folder name, made once and then kept up to date:
//!
//! - On NTFS, when the app runs as administrator, the index is read straight from the
//!   master file table in seconds and then follows the drive's change journal, so it is
//!   always current, even across restarts.
//! - Otherwise the drive's folders are read like a scan, and the index is a snapshot that
//!   is read again when it gets old or on request.
//! - A background service, set up once by an administrator, keeps live indexes of every
//!   drive, so the app can search them all instantly without administrator rights.
//!
//! Indexes are saved between runs (in `%LOCALAPPDATA%\KamkmDirStat\drives`, in the Go
//! app's format). In the app they leave memory a few minutes after the last search; the
//! service keeps them.
//!
//! # API for the window
//!
//! Every function is synchronous and may be called from any thread; run [`search`] on a
//! worker thread, as it can take a moment while saved indexes are read back.
//!
//! - [`handle_service_command`]: call first thing in `main`, before any window exists.
//! - [`search`]: search every drive, with the background indexer when it runs.
//! - [`current`]: how every-drive search works now, with each drive's index, for the bar
//!   under the search filters, and the background indexer's state, setup progress and
//!   setup error. Poll it (Go polls about every second while the bar is shown).
//! - [`refresh`]: read a drive's folders again, or every drive's with `""`.
//! - [`setup_service`]: set up (also "Update background indexer") or remove the
//!   background indexer, in the background; progress shows in [`current`].
//! - [`stop`]: save this window's indexes when the app exits.

use crate::backend::search::{Query, QueryResult};
use serde::{Deserialize, Serialize};
use std::sync::atomic::AtomicBool;

#[cfg(windows)]
mod indexer;
#[cfg(not(windows))]
mod other;
#[cfg(windows)]
mod pipe;
#[cfg(windows)]
mod service;
#[cfg(all(test, windows))]
mod tests;
#[cfg(windows)]
mod usn;

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}
fn is_false(b: &bool) -> bool {
    !*b
}

/// One drive's index.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DriveState {
    /// The drive's root folder, such as `C:\`.
    pub root: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    /// "live" (follows the change journal) or "snapshot"; "" before it is known.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mode: String,
    /// "loading", "building", "ready" or "error".
    pub state: String,
    /// Files and folders in the index.
    pub entries: usize,
    /// Entries read so far while building.
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub read: i64,
    /// When the folders were last read completely (for live indexes: when the change
    /// journal was last read to the end), Unix milliseconds; 0 if never.
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub built: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

/// How every-drive search works at the moment.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Status {
    pub supported: bool,
    /// This window can read drives directly.
    pub admin: bool,
    /// "service" or "app": who answers searches.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
    /// The background indexer: "" (not set up), "running", "stopped", "starting" or
    /// "unreachable".
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub service: String,
    /// The background indexer runs an older program than this one: offer "Update
    /// background indexer".
    #[serde(default, skip_serializing_if = "is_false")]
    pub outdated: bool,
    /// Why the background indexer could not be reached.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// "install" or "remove" while the background indexer is being set up.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub setup: String,
    /// Why the last setup failed.
    #[serde(rename = "setupError", default, skip_serializing_if = "String::is_empty")]
    pub setup_err: String,
    pub drives: Vec<DriveState>,
}

/// A line sent to the background indexer.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct IndexServiceRequest {
    /// "status", "search" or "refresh".
    #[serde(default)]
    pub op: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<Query>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub root: String,
}

/// The background indexer's answer.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct IndexServiceReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<QueryResult>,
    /// Identifies the service's program file.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub build: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

#[cfg(windows)]
use service as imp;
#[cfg(not(windows))]
use other as imp;

/// Searches every drive, with the background indexer when it runs and with this window's
/// own indexes otherwise. The results of all drives are merged as one search over several
/// indexes ([`crate::backend::search::search_all`]): best match first (or largest first),
/// `q.limit` hits at most, with the totals of every match. Setting `cancel` stops it with
/// [`crate::backend::search::CANCELLED`]. The first search starts indexing every drive;
/// drives still being indexed for the first time give what has been read so far.
#[allow(dead_code)] // public API the UI wires up later
pub fn search(q: &Query, cancel: Option<&AtomicBool>) -> Result<QueryResult, String> {
    imp::search(q, cancel)
}

/// How every-drive search works now: who answers, each drive's index and the background
/// indexer's state. On Windows it may take up to three seconds when the background indexer
/// does not answer.
#[allow(dead_code)] // public API the UI wires up later
pub fn current() -> Status {
    imp::current()
}

/// Reads drive `root` (such as `C:\`) again, or every drive with `""`. Live indexes are
/// always current, so this only matters for snapshots.
#[allow(dead_code)] // public API the UI wires up later
pub fn refresh(root: &str) -> Result<(), String> {
    imp::refresh(root)
}

/// Sets the background indexer up (`install`: also used to update it), or removes it, in
/// the background. Windows asks for administrator approval unless this window already
/// has it. Progress is [`Status::setup`] and a failure [`Status::setup_err`] in
/// [`current`]. Fails at once only when a setup is already running.
#[allow(dead_code)] // public API the UI wires up later
pub fn setup_service(install: bool) -> Result<(), String> {
    imp::setup_service(install)
}

/// Saves this window's indexes when it closes, waiting up to ten seconds.
#[allow(dead_code)] // public API the UI wires up later
pub fn stop() {
    imp::stop()
}

/// Runs the background indexer or its setup when the program was started for that
/// (`--index-service [--user SID]`, `--install-index-service SID`,
/// `--uninstall-index-service`), exiting the process when done, and reports whether it was.
/// `args` are the arguments after the program name. Call it first thing in `main`.
pub fn handle_service_command(args: &[String]) -> bool {
    imp::handle_service_command(args)
}
