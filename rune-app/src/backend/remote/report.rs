//! The report kept on the server (port of `remote_report.go`). The Python script
//! (`remote_report.py`, embedded unchanged) or the native helper scans on the server and
//! keeps the detailed tree there. Only progress, the completed overview, and the folder
//! views and searches the user asks for cross the network.
//!
//! The protocol: a header line `SSE2 gzip` (after any login banner; anything else means the
//! program cannot scan here), then frames of a 4-byte big-endian length and gzip-compressed
//! JSON: `progress` messages, then `done` with the root view, errors and features (or
//! `error`). Afterwards each request is one JSON line on stdin, `{"type":"view","id":N}` or
//! `{"type":"search","query":{...}}`, answered by one `view`, `search` or `error` frame.

use super::tree::RemoteTree;
use super::util::{Counting, Deadline, Header, Hook, read_header_default, shell_quote};
use super::{CancelToken, ProgressFn, RemoteProgress, SCAN_CANCELLED, ScanOptions, ScanResult};
use crate::backend::dirview::View;
use crate::backend::monitor_proto::{FrameEncoding, read_frame};
use crate::backend::search::{Query, QueryResult};
use crate::backend::sshc::Session;
use crate::backend::tree_disk::ITEM_GONE;
use crate::backend::tree_store::{StoreItem, posix_join};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::io::{BufReader, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The server report script, sent unchanged to `python3 -c`.
pub const REMOTE_REPORT_SCRIPT: &str = include_str!("../../../../remote_report.py");

/// Header prefix of the report programs.
pub(crate) const REPORT_HEADER_PREFIX: &str = "SSE2 ";

/// How long a folder view may take before the connection is given up.
const VIEW_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a server search may take (indexing millions of files in Python takes a while).
const SEARCH_TIMEOUT: Duration = Duration::from_secs(120);
/// Folder views kept for when the connection has closed.
const CACHE_LIMIT: usize = 32;

/// The command that runs the Python report on `root`, or reports `SSE2 unavailable` when
/// the server has no Python 3.
pub fn remote_report_command(root: &str, one_file_system: bool) -> String {
    format!(
        "if command -v python3 >/dev/null 2>&1; then exec python3 -u -c {} {} {}; else printf 'SSE2 unavailable\\n'; fi",
        shell_quote(REMOTE_REPORT_SCRIPT),
        shell_quote(root),
        if one_file_system { "1" } else { "0" }
    )
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct ReportMessage {
    #[serde(rename = "type")]
    pub kind: String,
    pub error: String,
    pub view: View,
    pub search: QueryResult,
    pub progress: RemoteProgress,
    pub errors: Vec<String>,
    #[serde(rename = "errorCount")]
    pub error_count: usize,
    pub features: Vec<String>,
}

/// Reads one frame and returns the message and the bytes it took on the wire.
pub(crate) fn read_report_message<R: Read>(src: &mut R) -> Result<(ReportMessage, u64), String> {
    let mut counting = Counting { inner: src, count: 0 };
    let data = read_frame(&mut counting, FrameEncoding::Gzip);
    let n = counting.count;
    let data = data?;
    let mut value: serde_json::Value = serde_json::from_slice(&data).map_err(|e| e.to_string())?;
    nulls_to_lists(&mut value);
    let message: ReportMessage = serde_json::from_value(value).map_err(|e| e.to_string())?;
    Ok((message, n))
}

/// The list fields of the report messages. The native helper is written in Go, which sends
/// an empty list as `null` (`"errors":null` when nothing failed); Go reads that back as an
/// empty list, so this does too.
const LIST_FIELDS: [&str; 9] = ["errors", "features", "trail", "entries", "c", "hits", "types", "match", "exts"];

fn nulls_to_lists(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(map) => {
            for (k, item) in map.iter_mut() {
                if item.is_null() && LIST_FIELDS.contains(&k.as_str()) {
                    *item = serde_json::Value::Array(Vec::new());
                } else {
                    nulls_to_lists(item);
                }
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(nulls_to_lists),
        _ => {}
    }
}

/// The connection to a running report program: its stdout, its stdin, and a function that
/// closes the connection, which unblocks a stalled read or write.
pub struct ReportTransport {
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn Write + Send>,
    pub abort: Arc<dyn Fn() + Send + Sync>,
}

impl ReportTransport {
    /// Starts `command` on its own channel of `session`.
    pub fn exec(session: &Session, command: &str) -> Option<ReportTransport> {
        let mut ch = session.exec(command).ok()?;
        let reader = ch.take_stdout()?;
        let writer = ch.take_stdin()?;
        let canceller = ch.canceller();
        Some(ReportTransport { reader: Box::new(reader), writer: Box::new(writer), abort: Arc::new(move || canceller.cancel()) })
    }
}

struct Io {
    input: Box<dyn Write + Send>,
    output: BufReader<Box<dyn Read + Send>>,
    cache: HashMap<usize, View>,
    order: VecDeque<usize>,
}

/// A finished scan kept on the server. Requests are answered one at a time. Once the
/// connection closes (it failed, timed out, or [`RemoteReport::close`]), the overview and
/// the last folders viewed stay available.
pub struct RemoteReport {
    io: Mutex<Io>,
    closed: Arc<AtomicBool>,
    abort: Arc<dyn Fn() + Send + Sync>,
    /// What the scanner on the server can do besides folder views ("search").
    features: Vec<String>,
    received: AtomicU64,
    session: Option<Session>,
}

#[derive(Serialize)]
struct ViewRequest {
    #[serde(rename = "type")]
    kind: &'static str,
    id: usize,
}

#[derive(Serialize)]
struct SearchRequest<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    query: &'a Query,
}

impl RemoteReport {
    fn new(t: ReportTransport, output: BufReader<Box<dyn Read + Send>>, root: View, features: Vec<String>, received: u64, session: Option<Session>) -> RemoteReport {
        let mut cache = HashMap::new();
        cache.insert(0, root);
        RemoteReport {
            io: Mutex::new(Io { input: t.writer, output, cache, order: VecDeque::new() }),
            closed: Arc::new(AtomicBool::new(false)),
            abort: t.abort,
            features,
            received: AtomicU64::new(received),
            session,
        }
    }

    /// Closes the connection to the server program. Cached views stay available.
    pub fn close(&self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            (self.abort)();
        }
    }

    /// Whether the connection to the server program has closed.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Bytes received from the server so far.
    pub fn received(&self) -> u64 {
        self.received.load(Ordering::Relaxed)
    }

    /// The features the server program announced.
    pub fn features(&self) -> &[String] {
        &self.features
    }

    /// The SSH session the report runs on (for downloads), if any.
    pub fn session(&self) -> Option<Session> {
        self.session.clone()
    }

    fn timer(&self, d: Duration) -> Deadline {
        let closed = self.closed.clone();
        let abort = self.abort.clone();
        // Closing the channel unblocks both a stalled write and a stalled read.
        Deadline::new(d, move || {
            if !closed.swap(true, Ordering::SeqCst) {
                abort();
            }
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Io> {
        self.io.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One folder, from the cache or the server.
    pub fn view(&self, id: usize) -> Result<View, String> {
        let mut io = self.lock();
        if let Some(v) = io.cache.get(&id) {
            return Ok(v.clone());
        }
        if self.is_closed() {
            return Err("The remote report connection closed. Run a new scan to open more folders.".into());
        }
        let mut request = serde_json::to_vec(&ViewRequest { kind: "view", id }).map_err(|e| e.to_string())?;
        request.push(b'\n');
        let _timer = self.timer(VIEW_TIMEOUT);
        if let Err(e) = io.input.write_all(&request).and_then(|_| io.input.flush()) {
            self.close();
            return Err(format!("requesting folder report: {e}"));
        }
        let read = read_report_message(&mut io.output);
        let message = match read {
            Ok((m, n)) => {
                self.received.fetch_add(n, Ordering::Relaxed);
                m
            }
            Err(e) => {
                self.close();
                return Err(format!("reading folder report: {e}"));
            }
        };
        if message.kind == "error" {
            return Err(message.error);
        }
        if message.kind != "view" || message.view.id != id {
            self.close();
            return Err("The remote machine returned an invalid folder report.".into());
        }
        // Keep recently requested folders available if the connection later closes.
        if io.order.len() >= CACHE_LIMIT {
            if let Some(old) = io.order.pop_front() {
                io.cache.remove(&old);
            }
        }
        io.order.push_back(id);
        io.cache.insert(id, message.view.clone());
        Ok(message.view)
    }

    /// Folder `id` or the entry `name` in it. Folders with more than 500 entries list only
    /// the largest, so a missing name is taken to be a file.
    pub fn item(&self, id: usize, name: &str) -> Result<StoreItem, String> {
        if name == "." || name == ".." || name.contains(['/', '\0']) {
            return Err(ITEM_GONE.into());
        }
        let v = self.view(id)?;
        let mut it = StoreItem {
            name: String::new(),
            path: String::new(),
            dir: true,
            size: v.size,
            files: 0,
            trail: v.trail.iter().map(|c| c.name.clone()).collect(),
        };
        if !name.is_empty() {
            it.trail.push(name.to_string());
            it.dir = false;
            it.size = 0;
            if let Some(e) = v.entries.iter().find(|e| e.name == name) {
                it.dir = e.directory;
                it.size = e.size;
                it.files = e.files.max(1);
            }
        }
        it.name = it.trail.last().cloned().unwrap_or_default();
        it.path = posix_join(&it.trail);
        Ok(it)
    }

    /// Asks the server to search its scan. The server indexes the scan the first time,
    /// which takes a few seconds for millions of files with the Python report.
    pub fn search(&self, q: &Query) -> Result<QueryResult, String> {
        if !self.features.iter().any(|f| f == "search") {
            // Only a build whose embedded fast scanner was not rebuilt has one without search.
            return Err("The fast server scanner built into this copy of the app is out of date and cannot search. Rebuild it with go run ./tools/buildhelper and rebuild the app, or turn off Fast server scan and scan again.".into());
        }
        let mut io = self.lock();
        if self.is_closed() {
            return Err("The remote report connection closed. Run a new scan to search it.".into());
        }
        let mut request = serde_json::to_vec(&SearchRequest { kind: "search", query: q }).map_err(|e| e.to_string())?;
        if request.len() > 3500 {
            return Err("The search is too long.".into());
        }
        request.push(b'\n');
        let _timer = self.timer(SEARCH_TIMEOUT);
        if let Err(e) = io.input.write_all(&request).and_then(|_| io.input.flush()) {
            self.close();
            return Err(format!("sending search: {e}"));
        }
        let message = match read_report_message(&mut io.output) {
            Ok((m, n)) => {
                self.received.fetch_add(n, Ordering::Relaxed);
                m
            }
            Err(e) => {
                self.close();
                return Err(format!("reading search results: {e}"));
            }
        };
        if message.kind == "error" {
            return Err(message.error);
        }
        if message.kind != "search" {
            self.close();
            return Err("The remote machine returned invalid search results.".into());
        }
        Ok(message.search)
    }
}

impl Drop for RemoteReport {
    fn drop(&mut self) {
        self.close();
    }
}

/// Runs a report program, the Python script or the native helper, and reads its report.
/// Returns the program's header line, and handled=false if the header was not "gzip", which
/// means this program cannot scan here. On success the report is published in `tree`.
pub(crate) fn run_remote_report(
    t: ReportTransport,
    session: Option<Session>,
    tree: &RemoteTree,
    result: &mut ScanResult,
    report: Option<ProgressFn>,
    cancel: &CancelToken,
) -> (String, bool, Result<(), String>) {
    let abort = t.abort.clone();
    let mut output: BufReader<Box<dyn Read + Send>> = BufReader::with_capacity(64 << 10, t.reader);
    let line = match read_header_default(&mut output, REPORT_HEADER_PREFIX, abort.clone(), cancel) {
        Header::Cancelled => return (String::new(), true, Err(SCAN_CANCELLED.into())),
        Header::Timeout => {
            abort();
            return (String::new(), false, Ok(()));
        }
        Header::Line(l) => l,
    };
    if line != "gzip" {
        abort();
        return (line, false, Ok(()));
    }
    result.mode = "remote".into();
    let hook = {
        let abort = abort.clone();
        Hook::new(cancel, move || abort())
    };
    let mut received = 0u64;
    let fail = |e: String| {
        abort();
        e
    };
    loop {
        let message = match read_report_message(&mut output) {
            Ok((m, n)) => {
                received += n;
                m
            }
            Err(e) => {
                if cancel.is_cancelled() {
                    return (line, true, Err(fail(SCAN_CANCELLED.into())));
                }
                return (line, true, Err(fail(format!("reading completed remote report: {e}"))));
            }
        };
        match message.kind.as_str() {
            "progress" => {
                if let Some(report) = report {
                    report(&message.progress);
                }
            }
            "error" => return (line, true, Err(fail(message.error))),
            "done" => {
                drop(hook);
                if cancel.is_cancelled() {
                    return (line, true, Err(fail(SCAN_CANCELLED.into())));
                }
                if message.view.id != 0 || message.view.trail.len() != 1 {
                    return (line, true, Err(fail("The remote machine returned an invalid overview.".into())));
                }
                result.files = message.view.files;
                result.errors = message.errors;
                result.error_count = message.error_count;
                let (size, files, incomplete) = (message.view.size, message.view.files, message.view.incomplete);
                let remote = RemoteReport::new(
                    ReportTransport { reader: Box::new(std::io::empty()), writer: t.writer, abort: t.abort },
                    output,
                    message.view,
                    message.features,
                    received,
                    session,
                );
                tree.set_report(Arc::new(remote), size, files, incomplete);
                if let Some(report) = report {
                    report(&message.progress);
                }
                return (line, true, Ok(()));
            }
            _ => return (line, true, Err(fail("The remote machine returned an invalid report message.".into()))),
        }
    }
}

/// Scans with the Python report. handled=false means the server cannot run it (no
/// Python 3, no usable find), so the streamed find scan runs instead.
pub(crate) fn remote_report_scan(
    session: &Session,
    opts: &ScanOptions,
    tree: &RemoteTree,
    result: &mut ScanResult,
    report: Option<ProgressFn>,
    cancel: &CancelToken,
) -> (bool, Result<(), String>) {
    let command = remote_report_command(tree.root_path(), opts.skip_virtual);
    let Some(t) = ReportTransport::exec(session, &command) else {
        return (false, Ok(()));
    };
    let (_, handled, r) = run_remote_report(t, Some(session.clone()), tree, result, report, cancel);
    (handled, r)
}
