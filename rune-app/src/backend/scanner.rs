//! Local scans, ported from `local_scan.go`, `local_scan_{windows,unix}.go` and
//! `local_walk_{windows,unix}.go`.
//!
//! Local scans read this computer's drives directly. Sizes are file sizes, as in Explorer
//! and WinDirStat. Links, junctions and mounted volumes are not followed, so nothing is
//! counted twice through them, but hard-linked files are counted at each of their names by
//! the folder walk. Whole NTFS drives are read from their master file table instead when
//! Windows allows it (administrator rights), which also counts each hard-linked file once.

use crate::backend::fslist::{self, Entry, Kind};
use crate::backend::ntfs::{self, NtfsError, add_mft_to_tree};
use crate::backend::tree::ScanTree;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

/// At most this many error messages are kept; the rest are only counted.
pub const MAX_REPORTED_ERRORS: usize = 200;

/// Live progress of a scan, shared with the UI. The scanner updates it from its worker
/// threads; the UI reads it at any time. [`ScanProgress::cancel`] stops a scan promptly.
#[derive(Debug, Default)]
pub struct ScanProgress {
    exclusions: Option<regex::RegexSet>,
    pub files: AtomicUsize,
    pub dirs: AtomicUsize,
    pub bytes: AtomicU64,
    /// Number of errors so far (folders that could not be listed).
    pub errors: AtomicUsize,
    /// Used space of the chosen drives, for a progress bar; 0 when unknown (folders).
    pub expected_bytes: AtomicU64,
    pub cancelled: AtomicBool,
    pub done: AtomicBool,
    current: Mutex<String>,
    messages: Mutex<Vec<String>>,
}

/// A copy of [`ScanProgress`] at one moment.
#[allow(dead_code)] // public API the UI wires up later
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProgressSnapshot {
    pub files: usize,
    pub dirs: usize,
    pub bytes: u64,
    pub expected_bytes: u64,
    pub errors: usize,
    pub current_path: String,
    pub cancelled: bool,
    pub done: bool,
}

impl ScanProgress {
    /// A bare glob matches a single name anywhere. A path glob matches the full path.
    pub fn filtered(patterns: &str) -> Result<Self, String> {
        let mut rules = Vec::new();
        for glob in patterns.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            if glob.len() > 512 || rules.len() >= 100 {
                return Err("Use up to 100 exclusions of at most 512 bytes each.".into());
            }
            let body = regex::escape(&glob.replace('\\', "/")).replace(r"\*", ".*").replace(r"\?", ".");
            rules.push(format!("^{body}$"));
        }
        let exclusions = if rules.is_empty() {
            None
        } else {
            Some(
                regex::RegexSetBuilder::new(rules)
                    .case_insensitive(cfg!(windows))
                    .build()
                    .map_err(|e| e.to_string())?,
            )
        };
        Ok(Self { exclusions, ..Default::default() })
    }

    fn apply_exclusions(&self, path: &str, entries: &mut Vec<Entry>) {
        if let Some(rules) = &self.exclusions {
            let dir = path.replace('\\', "/");
            let dir = dir.trim_end_matches('/');
            entries.retain(|e| {
                let name = e.name.to_string_lossy();
                !rules.is_match(&name) && !rules.is_match(format!("{dir}/{name}").as_str())
            });
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    /// Files, folders, bytes and errors so far.
    #[allow(dead_code)] // the app reads `snapshot_full`
    pub fn snapshot(&self) -> (usize, usize, u64, usize) {
        (
            self.files.load(Ordering::Relaxed),
            self.dirs.load(Ordering::Relaxed),
            self.bytes.load(Ordering::Relaxed),
            self.errors.load(Ordering::Relaxed),
        )
    }

    /// Everything the progress line shows.
    #[allow(dead_code)] // public API the UI wires up later
    pub fn snapshot_full(&self) -> ProgressSnapshot {
        ProgressSnapshot {
            files: self.files.load(Ordering::Relaxed),
            dirs: self.dirs.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
            expected_bytes: self.expected_bytes.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
            current_path: self.current_path(),
            cancelled: self.is_cancelled(),
            done: self.done.load(Ordering::Relaxed),
        }
    }

    /// The folder being listed, or what the scan is doing.
    #[allow(dead_code)] // public API the UI wires up later
    pub fn current_path(&self) -> String {
        self.current.lock().map(|s| s.clone()).unwrap_or_default()
    }

    pub fn set_current_path(&self, path: &str) {
        if let Ok(mut s) = self.current.lock() {
            s.clear();
            s.push_str(path);
        }
    }

    /// Updates the current path without blocking if another thread holds the lock.
    pub fn try_set_current_path(&self, path: &str) {
        if let Ok(mut s) = self.current.try_lock() {
            s.clear();
            s.push_str(path);
        }
    }

    /// Counts an error and keeps its message if fewer than [`MAX_REPORTED_ERRORS`] are kept.
    pub fn add_error(&self, message: String) {
        self.errors.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut m) = self.messages.lock() {
            if m.len() < MAX_REPORTED_ERRORS {
                m.push(message);
            }
        }
    }

    /// The kept error messages, in the order they happened.
    pub fn error_messages(&self) -> Vec<String> {
        self.messages.lock().map(|m| m.clone()).unwrap_or_default()
    }
}

/// How a local scan read the drives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanMode {
    /// Folders were listed ("local" in the Go app).
    Local,
    /// At least one whole NTFS drive was read from its file table ("local-ntfs").
    LocalNtfs,
}

impl ScanMode {
    /// The part of the footer after the size, worded as in the Go app's footer, such as
    /// "(file sizes) · read from the NTFS file table".
    pub fn footer_note(self) -> String {
        match self {
            ScanMode::LocalNtfs => "(file sizes) · read from the NTFS file table".to_string(),
            ScanMode::Local => format!("(file sizes) · scanned on {}", local_root_name().to_lowercase()),
        }
    }
}

/// What a finished local scan found.
#[allow(dead_code)] // public API the UI wires up later
#[derive(Debug)]
pub struct LocalScanResult {
    /// The finalized tree. Its `source_note` is [`ScanMode::footer_note`].
    pub tree: ScanTree,
    pub mode: ScanMode,
    /// The folders that were scanned, after nested and repeated ones were merged.
    pub roots: Vec<String>,
    pub files: usize,
    /// How many folders could not be listed; those are marked incomplete.
    pub error_count: usize,
    /// Up to [`MAX_REPORTED_ERRORS`] messages, "path: reason".
    pub errors: Vec<String>,
    /// Remarks for the user, such as how to get the faster NTFS scan.
    pub notes: Vec<String>,
}

/// Why a local scan did not finish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanError {
    /// [`ScanProgress::cancel`] was called.
    Cancelled,
    /// The chosen paths were not usable; the message is for the user.
    Invalid(String),
}

impl std::fmt::Display for ScanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ScanError::Cancelled => f.write_str("Scan cancelled."),
            ScanError::Invalid(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for ScanError {}

/// Whether whole NTFS drives may be read directly. Tests turn it off to compare.
static DIRECT_NTFS: AtomicBool = AtomicBool::new(true);

/// Allows or forbids reading NTFS drives directly (on by default).
#[allow(dead_code)] // public API the UI wires up later
pub fn set_direct_ntfs(enabled: bool) {
    DIRECT_NTFS.store(enabled, Ordering::Relaxed);
}

/// The top of the report when several drives or folders are scanned.
pub fn local_root_name() -> &'static str {
    if cfg!(windows) {
        "This PC"
    } else if cfg!(target_os = "macos") {
        "This Mac"
    } else {
        "This computer"
    }
}

/// Cleans a path lexically, like Go's `filepath.Clean`: one separator between names, no
/// `.` names, `..` resolved where possible, no trailing separator except at a root.
pub(crate) fn clean_path(p: &str) -> String {
    let sep = std::path::MAIN_SEPARATOR;
    let path = Path::new(p);
    let mut prefix = String::new();
    let mut rooted = false;
    let mut names: Vec<String> = Vec::new();
    for c in path.components() {
        match c {
            Component::Prefix(pre) => prefix = pre.as_os_str().to_string_lossy().into_owned(),
            Component::RootDir => rooted = true,
            Component::CurDir => {}
            Component::ParentDir => {
                if names.last().is_some_and(|n| n != "..") {
                    names.pop();
                } else if !rooted {
                    names.push("..".into());
                }
            }
            Component::Normal(n) => names.push(n.to_string_lossy().into_owned()),
        }
    }
    let mut out = prefix;
    if rooted {
        out.push(sep);
    }
    out.push_str(&names.join(&sep.to_string()));
    if out.is_empty() {
        out.push('.');
    }
    out
}

fn same_name(a: &str, b: &str) -> bool {
    if cfg!(windows) { a.to_lowercase() == b.to_lowercase() } else { a == b }
}

/// Whether the clean path `p` is strictly inside the clean path `parent`.
fn is_inside(p: &str, parent: &str) -> bool {
    let pc: Vec<_> = Path::new(p).components().collect();
    let qc: Vec<_> = Path::new(parent).components().collect();
    pc.len() > qc.len()
        && qc.iter().zip(&pc).all(|(a, b)| {
            same_name(&a.as_os_str().to_string_lossy(), &b.as_os_str().to_string_lossy())
        })
}

/// Checks the folders chosen for a local scan and removes any that are inside another
/// chosen folder, or repeat one. The result is sorted, case-insensitively.
pub fn clean_local_paths<P: AsRef<Path>>(paths: &[P]) -> Result<Vec<String>, String> {
    let mut roots = Vec::new();
    for p in paths {
        let raw = p.as_ref().to_string_lossy();
        let p = raw.trim();
        if p.is_empty() {
            continue;
        }
        if p.contains(['\0', '\r', '\n']) || !Path::new(p).is_absolute() {
            return Err(format!("Enter a full folder path, such as C:\\Users: {p:?}"));
        }
        let p = clean_path(p);
        match std::fs::metadata(&p) {
            Err(e) => return Err(format!("open {p}: {}", fslist::error_message(&e))),
            Ok(info) if !info.is_dir() => return Err(format!("{p} is not a folder.")),
            Ok(_) => roots.push(p),
        }
    }
    if roots.is_empty() {
        return Err("Choose at least one drive or folder to scan.".into());
    }
    roots.sort_by_key(|r| r.to_lowercase());
    let mut kept: Vec<String> = Vec::new();
    for r in roots {
        if !kept.iter().any(|k| r.to_lowercase() == k.to_lowercase() || is_inside(&r, k)) {
            kept.push(r);
        }
    }
    Ok(kept)
}

/// The used space when `path` is the root of a drive (Windows) or the top of a mounted file
/// system (elsewhere), and 0 otherwise.
pub fn volume_used_bytes(path: &str) -> u64 {
    #[cfg(windows)]
    {
        use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        use windows::core::PCWSTR;
        let mut comps = Path::new(path).components();
        let is_root = match (comps.next(), comps.next(), comps.next()) {
            (Some(Component::Prefix(pre)), Some(Component::RootDir), None) => {
                format!("{}\\", pre.as_os_str().to_string_lossy()) == path
            }
            _ => false,
        };
        if !is_root {
            return 0;
        }
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let (mut total, mut total_free) = (0u64, 0u64);
        let ok = unsafe {
            GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), None, Some(&mut total), Some(&mut total_free))
        };
        if ok.is_err() || total < total_free {
            return 0;
        }
        total - total_free
    }
    #[cfg(not(windows))]
    {
        let p = Path::new(path);
        let parent = p.parent().unwrap_or(p);
        if path != "/" && fslist::device_of(p) == fslist::device_of(parent) {
            return 0;
        }
        match crate::backend::drives::fs_space(p) {
            Some((total, free)) => total.saturating_sub(free),
            None => 0,
        }
    }
}

/// Scans the chosen drives or folders. Nested and repeated folders are merged first, so
/// nothing is counted twice. Several roots sit under one "This PC" node. Progress, the
/// current path and errors are reported through `progress`; calling
/// [`ScanProgress::cancel`] makes the scan stop promptly and return
/// [`ScanError::Cancelled`]. `progress.done` is set when the scan returns either way.
pub fn scan_local<P: AsRef<Path>>(paths: &[P], progress: &ScanProgress) -> Result<LocalScanResult, ScanError> {
    let result = scan_local_inner(paths, progress);
    progress.done.store(true, Ordering::Relaxed);
    result
}

fn scan_local_inner<P: AsRef<Path>>(paths: &[P], progress: &ScanProgress) -> Result<LocalScanResult, ScanError> {
    let roots = clean_local_paths(paths).map_err(ScanError::Invalid)?;
    let mut tree;
    let mut starts: Vec<(usize, String)> = Vec::new();
    if roots.len() == 1 {
        tree = ScanTree::new_root(roots[0].clone(), roots[0].clone(), true);
        starts.push((tree.root, roots[0].clone()));
    } else {
        tree = ScanTree::new_root(local_root_name().to_string(), String::new(), true);
        let top = tree.root;
        for r in &roots {
            let id = tree.add_node(top, r.clone(), r.clone(), 0, true, false);
            starts.push((id, r.clone()));
        }
    }
    let expected: u64 = roots.iter().map(|r| volume_used_bytes(r)).sum();
    progress.expected_bytes.store(expected, Ordering::Relaxed);

    let tree = Mutex::new(tree);
    let mut notes = Vec::new();
    let (mut used_ntfs, mut need_admin) = (false, false);
    for (node, path) in &starts {
        if progress.is_cancelled() {
            break;
        }
        let (handled, damaged, err) = if progress.exclusions.is_none() && DIRECT_NTFS.load(Ordering::Relaxed) {
            scan_ntfs_root(path, *node, &tree, progress)
        } else {
            (false, 0, Some(NtfsError::NotNtfs))
        };
        if handled {
            if err.is_some() {
                break; // cancelled
            }
            used_ntfs = true;
            if damaged > 0 {
                notes.push(format!("{damaged} damaged file records on {path} were skipped."));
            }
            continue;
        }
        match &err {
            Some(NtfsError::NeedsAdmin) => need_admin = true,
            Some(NtfsError::NotNtfs) | None => {}
            Some(e) => notes.push(format!(
                "Could not read the NTFS file table of {path} ({e}), so its folders were listed instead."
            )),
        }
        walk(&tree, progress, *node, path);
    }
    if progress.is_cancelled() {
        return Err(ScanError::Cancelled);
    }
    if need_admin {
        notes.push("Run KamkmDirStat as administrator to read NTFS drives directly, which is much faster.".into());
    }
    let mode = if used_ntfs { ScanMode::LocalNtfs } else { ScanMode::Local };
    let mut tree = tree.into_inner().unwrap_or_else(|e| e.into_inner());
    tree.finalize();
    tree.source_note = mode.footer_note();
    Ok(LocalScanResult {
        tree,
        mode,
        roots,
        files: progress.files.load(Ordering::Relaxed),
        error_count: progress.errors.load(Ordering::Relaxed),
        errors: progress.error_messages(),
        notes,
    })
}

/// Scans one or more local paths (drives or a folder) and returns the finalized tree. A
/// thin wrapper over [`scan_local`] for existing callers: notes and errors are dropped.
#[cfg_attr(not(test), allow(dead_code))] // the app calls `scan_local`
pub fn scan_local_paths(paths: &[PathBuf], progress: Arc<ScanProgress>) -> Result<ScanTree, String> {
    scan_local(paths, &progress).map(|r| r.tree).map_err(|e| e.to_string())
}

/// Reads an NTFS drive's file table into `node`. It reports handled=false, with the reason,
/// when the drive cannot be read directly and its folders should be listed; handled=true
/// with an error means the read was cancelled.
fn scan_ntfs_root(
    path: &str,
    node: usize,
    tree: &Mutex<ScanTree>,
    progress: &ScanProgress,
) -> (bool, usize, Option<NtfsError>) {
    let file = match ntfs::open_volume(path) {
        Ok(f) => f,
        Err(e) => return (false, 0, Some(e)),
    };
    let volume = match ntfs::Volume::open(&file) {
        Ok(v) => v,
        Err(e) => return (false, 0, Some(e)),
    };
    progress.set_current_path(&format!("Reading the NTFS file table of {path}"));
    // The running totals count the whole table while it is read.
    let seen = Mutex::new((0i64, 0i64));
    let on_progress = |_records: i64, f: i64, b: i64| {
        let mut s = seen.lock().unwrap();
        if f > s.0 {
            progress.files.fetch_add((f - s.0) as usize, Ordering::Relaxed);
            s.0 = f;
        }
        if b > s.1 {
            progress.bytes.fetch_add((b - s.1) as u64, Ordering::Relaxed);
            s.1 = b;
        }
    };
    let cancelled = || progress.is_cancelled();
    let read = volume.read(&cancelled, Some(&on_progress));
    let (seen_files, seen_bytes) = *seen.lock().unwrap();
    let idx = match read {
        Ok(idx) => idx,
        Err(e) => {
            progress.files.fetch_sub(seen_files as usize, Ordering::Relaxed);
            progress.bytes.fetch_sub(seen_bytes as u64, Ordering::Relaxed);
            if progress.is_cancelled() {
                return (true, 0, Some(NtfsError::Cancelled));
            }
            return (false, 0, Some(e));
        }
    };
    let mut t = tree.lock().unwrap_or_else(|e| e.into_inner());
    let before_nodes = t.len();
    let added = add_mft_to_tree(&idx, &mut t, node, ntfs::ROOT_RECORD);
    let after_nodes = t.len();
    let new_dirs = after_nodes - before_nodes - added;
    let size: u64 = (before_nodes..after_nodes)
        .filter(|&i| !t.is_dir(i))
        .map(|i| t.size(i))
        .sum();
    drop(t);
    // Replace the running totals, which counted the whole table, with what was added.
    progress.files.fetch_add(added.wrapping_sub(seen_files as usize), Ordering::Relaxed);
    progress.bytes.fetch_add(size.wrapping_sub(seen_bytes as u64), Ordering::Relaxed);
    progress.dirs.fetch_add(new_dirs + 1, Ordering::Relaxed);
    (true, idx.damaged, None)
}

/// Records one folder's entries under `node` and returns the new subfolder `(node_id, path)`
/// pairs in the order of their entries. A listing error marks the folder incomplete.
fn add_entries(
    tree: &Mutex<ScanTree>,
    progress: &ScanProgress,
    node: usize,
    dir: &str,
    entries: &mut [Entry],
    err: Option<io::Error>,
) -> Vec<(usize, String)> {
    let incomplete = err.is_some();
    if let Some(e) = err {
        progress.add_error(format!("{dir}: {}", fslist::error_message(&e)));
    }
    let sep = std::path::MAIN_SEPARATOR;
    let mut dir_paths: Vec<String> = Vec::new();
    let mut name_bytes = 0usize;
    for e in entries.iter() {
        let name = e.name.to_string_lossy();
        name_bytes += name.len();
        if e.kind == Kind::Dir {
            dir_paths.push(ntfs::join_path(dir, sep, &name));
        }
    }
    let (mut files, mut size) = (0usize, 0u64);
    let mut subs = Vec::with_capacity(dir_paths.len());
    {
        let mut t = tree.lock().unwrap_or_else(|e| e.into_inner());
        if incomplete {
            t.set_incomplete(node, true);
        }
        t.reserve(entries.len(), name_bytes);
        let mut dir_iter = dir_paths.into_iter();
        for e in entries.iter() {
            let name = e.name.to_string_lossy();
            if e.kind == Kind::Dir {
                let sub_path = dir_iter.next().unwrap_or_default();
                let id = t.add_node_str(node, &name, "", 0, true, false);
                subs.push((id, sub_path));
            } else {
                t.add_node_str(node, &name, "", e.size, false, false);
                files += 1;
                size += e.size;
            }
        }
    }
    progress.dirs.fetch_add(1, Ordering::Relaxed);
    progress.files.fetch_add(files, Ordering::Relaxed);
    progress.bytes.fetch_add(size, Ordering::Relaxed);
    subs
}

/// Runs `visit` on a pool of workers that take the newest job first, which keeps the number
/// of waiting folders small. `visit` returns the jobs it finds.
fn run_pool<J: Send>(first: J, workers: usize, visit: &(dyn Fn(J) -> Vec<J> + Sync)) {
    struct State<J> {
        stack: Vec<J>,
        active: usize,
        waiting: usize,
    }
    /// Marks a job finished even if `visit` panics, so the other workers do not wait forever.
    struct Finish<'a, J> {
        state: &'a Mutex<State<J>>,
        cond: &'a Condvar,
        more: Vec<J>,
    }
    impl<J> Drop for Finish<'_, J> {
        fn drop(&mut self) {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let pushed = self.more.len();
            g.stack.append(&mut self.more);
            g.active -= 1;
            let notify_all = g.waiting > 0 && (pushed > 1 || g.active == 0);
            let notify_one = g.waiting > 0 && pushed == 1 && !notify_all;
            drop(g);
            if notify_all {
                self.cond.notify_all();
            } else if notify_one {
                self.cond.notify_one();
            }
        }
    }
    let state = Mutex::new(State { stack: vec![first], active: 0, waiting: 0 });
    let cond = Condvar::new();
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let job = {
                        let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(j) = g.stack.pop() {
                                g.active += 1;
                                break Some(j);
                            }
                            if g.active == 0 {
                                break None;
                            }
                            g.waiting += 1;
                            g = cond.wait(g).unwrap_or_else(|e| e.into_inner());
                            g.waiting -= 1;
                        }
                    };
                    let Some(job) = job else {
                        cond.notify_all();
                        return;
                    };
                    let mut finish = Finish { state: &state, cond: &cond, more: Vec::new() };
                    finish.more = visit(job);
                }
            });
        }
    });
}

/// Lists the folders beneath `root_path` into `root`.
#[cfg(windows)]
fn walk(tree: &Mutex<ScanTree>, progress: &ScanProgress, root: usize, root_path: &str) {
    // Opening each folder by its full path makes Windows look up every folder along the
    // way. This walk opens each folder relative to its parent's open handle instead, and
    // reads its entries in large batches, which roughly halves the time. A folder is opened
    // only when a worker takes it, so few handles are open at once: each parent stays open
    // until all of its subfolders have been opened.
    use std::cell::{Cell, RefCell};
    use std::ffi::OsString;

    struct Job {
        parent: Option<Arc<fslist::DirHandle>>, // None for the scan root
        name: OsString,                         // relative to parent, or the root's NT path
        path: String,                           // for messages and the tree
        node: usize,
    }
    thread_local! {
        static BUFFER: RefCell<fslist::Buffer> = RefCell::new(fslist::Buffer::new());
        static PATH_TICK: Cell<u32> = const { Cell::new(0) };
    }
    let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(8).clamp(8, 16);
    let first = Job {
        parent: None,
        name: fslist::nt_root(root_path).into(),
        path: root_path.to_string(),
        node: root,
    };
    run_pool(first, workers, &|job: Job| {
        if progress.is_cancelled() {
            return Vec::new();
        }
        let opened = fslist::open_relative(job.parent.as_ref(), &job.name);
        drop(job.parent);
        let h = match opened {
            Ok(h) => h,
            Err(e) => {
                add_entries(tree, progress, job.node, &job.path, &mut [], Some(e));
                return Vec::new();
            }
        };
        let tick = PATH_TICK.with(|c| {
            let v = c.get();
            c.set(v.wrapping_add(1));
            v
        });
        if tick & 63 == 0 {
            progress.try_set_current_path(&job.path);
        }
        let (mut entries, err) = BUFFER.with(|b| fslist::read(&h, &mut b.borrow_mut()));
        progress.apply_exclusions(&job.path, &mut entries);
        let subs = add_entries(tree, progress, job.node, &job.path, &mut entries, err);
        if subs.is_empty() {
            return Vec::new();
        }
        let parent = Arc::new(h);
        entries
            .into_iter()
            .filter(|e| e.kind == Kind::Dir)
            .zip(subs)
            .map(|(e, (node, path))| Job { parent: Some(parent.clone()), name: e.name, path, node })
            .collect()
    });
}

/// Lists the folders beneath `root_path` into `root`, with up to [`fslist::WORKERS`]
/// folders at a time, without crossing into other mounted file systems.
#[cfg(not(windows))]
fn walk(tree: &Mutex<ScanTree>, progress: &ScanProgress, root: usize, root_path: &str) {
    use std::cell::Cell;

    struct Job {
        path: PathBuf,
        display: String,
        node: usize,
    }
    thread_local! {
        static PATH_TICK: Cell<u32> = const { Cell::new(0) };
    }
    let device = fslist::device_of(Path::new(root_path));
    let first = Job { path: PathBuf::from(root_path), display: root_path.to_string(), node: root };
    run_pool(first, fslist::WORKERS, &|job: Job| {
        if progress.is_cancelled() {
            return Vec::new();
        }
        let tick = PATH_TICK.with(|c| {
            let v = c.get();
            c.set(v.wrapping_add(1));
            v
        });
        if tick & 63 == 0 {
            progress.try_set_current_path(&job.display);
        }
        let (mut entries, err) = fslist::list(&job.path, device);
        progress.apply_exclusions(&job.display, &mut entries);
        let subs = add_entries(tree, progress, job.node, &job.display, &mut entries, err);
        entries
            .into_iter()
            .filter(|e| e.kind == Kind::Dir)
            .zip(subs)
            .map(|(e, (node, display))| Job { path: job.path.join(&e.name), display, node })
            .collect()
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::fslist::{TempDir, symlink_dir};
    use std::time::{Duration, Instant};

    fn write(root: &Path, rel: &str, size: usize) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, vec![0u8; size]).unwrap();
    }

    /// Ported from `localFixture`: four files in nested folders, an empty folder and a link
    /// back to the top, which must not be followed.
    fn local_fixture() -> (TempDir, u64, usize) {
        let dir = TempDir::new("scan");
        let root = &dir.0;
        write(root, "big/data.bin", 300_000);
        write(root, "big/nested/more.bin", 70_000);
        write(root, "big/nested/deeper/x/y.bin", 1234);
        write(root, "small.txt", 10);
        std::fs::create_dir_all(root.join("empty")).unwrap();
        let _ = symlink_dir(root, &root.join("loop"));
        #[cfg(windows)]
        {
            // Junctions need no special rights, unlike symbolic links.
            let _ = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(root.join("junction"))
                .arg(root)
                .output();
        }
        (dir, 300_000 + 70_000 + 1234 + 10, 4)
    }

    fn root_string(dir: &TempDir) -> String {
        clean_path(&dir.0.to_string_lossy())
    }

    #[test]
    fn single_folder() {
        let (dir, want, files) = local_fixture();
        let progress = ScanProgress::default();
        let r = scan_local(&[dir.0.clone()], &progress).unwrap();
        let root = r.tree.root;
        assert_eq!((r.tree.size(root), r.tree.files(root), r.files, r.mode, r.error_count), (want, files, files, ScanMode::Local, 0));
        assert_eq!(r.tree.name(root), root_string(&dir));
        let snap = progress.snapshot_full();
        assert_eq!((snap.files, snap.bytes, snap.dirs, snap.done), (files, want, 6, true));
        assert_eq!(snap.expected_bytes, 0, "a folder has no expected total");
        let view = r.tree.build_view(root);
        assert_eq!((view.entries[0].name.as_str(), view.entries[0].size), ("big", 371_234));
        for e in &view.entries {
            assert!(e.name != "loop" && e.name != "junction", "link {} was listed", e.name);
        }
        let y = (0..r.tree.len()).find(|&i| r.tree.name(i) == "y.bin").unwrap();
        let want_path = dir.0.join("big").join("nested").join("deeper").join("x").join("y.bin");
        assert_eq!(PathBuf::from(r.tree.path_of(y)), want_path);
        assert_eq!(r.tree.source_note, ScanMode::Local.footer_note());
    }

    #[cfg(windows)]
    #[test]
    fn junction_is_not_followed() {
        let (dir, want, _) = local_fixture();
        assert!(dir.0.join("junction").exists(), "mklink /J did not make the junction");
        let r = scan_local(&[dir.0.clone()], &ScanProgress::default()).unwrap();
        assert_eq!(r.tree.size(r.tree.root), want);
    }

    #[test]
    fn several_roots() {
        let (a, size_a, files_a) = local_fixture();
        let (b, size_b, files_b) = local_fixture();
        // A folder inside one already chosen is dropped rather than counted twice.
        let paths = [b.0.clone(), a.0.clone(), a.0.join("big")];
        let roots = clean_local_paths(&paths).unwrap();
        assert_eq!(roots.len(), 2, "nested folder not removed: {roots:?}");
        let r = scan_local(&paths, &ScanProgress::default()).unwrap();
        let root = r.tree.root;
        assert_eq!(r.tree.name(root), local_root_name());
        let first_child = r.tree.children(root).next().unwrap();
        assert_eq!((r.tree.child_count(root), r.tree.size(root), r.tree.files(root)), (2, size_a + size_b, files_a + files_b));
        let trail = r.tree.trail(first_child);
        assert_eq!(trail.len(), 2);
        assert_eq!(trail[0].name, local_root_name());
    }

    #[test]
    fn cancelled_before_start() {
        let (dir, _, _) = local_fixture();
        let progress = ScanProgress::default();
        progress.cancel();
        assert_eq!(scan_local(&[dir.0.clone()], &progress).unwrap_err(), ScanError::Cancelled);
        assert!(progress.done.load(Ordering::Relaxed));
        assert_eq!(scan_local_paths(&[dir.0.clone()], Arc::new(progress)).unwrap_err(), "Scan cancelled.");
    }

    #[test]
    fn cancel_stops_promptly() {
        let dir = TempDir::new("cancel");
        for i in 0..400 {
            for j in 0..10 {
                std::fs::create_dir_all(dir.0.join(format!("d{i}")).join(format!("e{j}"))).unwrap();
            }
        }
        // A fast machine can walk the whole fixture before this thread gets to cancel, so a
        // run that walked every folder is tried again; the cancel must stop one of them early.
        for _ in 0..10 {
            let progress = Arc::new(ScanProgress::default());
            let p = progress.clone();
            let path = dir.0.clone();
            let worker = std::thread::spawn(move || scan_local(&[path], &p));
            // Spin rather than yield: a yielded thread can wait for a core until the scan's
            // workers have walked everything.
            while progress.dirs.load(Ordering::Relaxed) == 0 && !progress.done.load(Ordering::Relaxed) {
                std::hint::spin_loop();
            }
            let start = Instant::now();
            progress.cancel();
            let res = worker.join().unwrap();
            assert!(start.elapsed() < Duration::from_secs(2), "took {:?} to stop", start.elapsed());
            if progress.dirs.load(Ordering::Relaxed) == 4401 {
                // The cancel came after the last folder: the result may be either.
                assert!(matches!(res, Ok(_) | Err(ScanError::Cancelled)));
                continue;
            }
            assert_eq!(res.unwrap_err(), ScanError::Cancelled);
            return;
        }
        panic!("every scan walked every folder: the cancel never stopped one early");
    }

    #[test]
    fn clean_local_paths_rejects_bad_input() {
        let missing = std::env::temp_dir().join("kds-surely-missing-folder-x");
        for paths in [vec![], vec![PathBuf::from("")], vec![PathBuf::from("relative/path")], vec![missing]] {
            assert!(clean_local_paths(&paths).is_err(), "{paths:?} accepted");
        }
        assert_eq!(clean_local_paths::<PathBuf>(&[]).unwrap_err(), "Choose at least one drive or folder to scan.");
        let (dir, _, _) = local_fixture();
        let file = dir.0.join("small.txt");
        assert_eq!(clean_local_paths(&[&file]).unwrap_err(), format!("{} is not a folder.", file.display()));
    }

    #[test]
    fn clean_local_paths_merges_repeats() {
        let (dir, _, _) = local_fixture();
        let root = root_string(&dir);
        let sep = std::path::MAIN_SEPARATOR;
        let mut variants = vec![format!("  {root}  "), format!("{root}{sep}"), format!("{root}{sep}big{sep}..")];
        if cfg!(windows) {
            variants.push(root.to_uppercase());
        }
        assert_eq!(clean_local_paths(&variants).unwrap(), vec![root]);
    }

    #[test]
    fn clean_path_like_go() {
        if cfg!(windows) {
            assert_eq!(clean_path(r"C:\"), r"C:\");
            assert_eq!(clean_path(r"C:\Users\"), r"C:\Users");
            assert_eq!(clean_path(r"C:/Users//me/./x/.."), r"C:\Users\me");
            assert_eq!(clean_path(r"C:\.."), r"C:\");
            assert!(is_inside(r"C:\Users\me", r"c:\users"));
            assert!(is_inside(r"C:\Users", r"C:\"));
            assert!(!is_inside(r"C:\Users2", r"C:\Users"));
        } else {
            assert_eq!(clean_path("/"), "/");
            assert_eq!(clean_path("/home//me/./x/../"), "/home/me");
            assert_eq!(clean_path("/.."), "/");
            assert!(is_inside("/home/me", "/home"));
            assert!(is_inside("/home", "/"));
            assert!(!is_inside("/home2", "/home"));
            assert!(!is_inside("/Home/me", "/home"));
        }
    }

    #[cfg(windows)]
    #[test]
    fn file_names_are_lossy_but_walk_keeps_original_directory_names() {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;

        let progress = ScanProgress::default();
        let tree = Mutex::new(ScanTree::new_root("root".into(), "root".into(), true));
        let raw = OsString::from_wide(&[0x03bb, 0xd800]);
        let mut entries = [
            Entry { name: raw.clone(), kind: Kind::File, size: 7 },
            Entry { name: raw.clone(), kind: Kind::Dir, size: 0 },
        ];
        let subs = add_entries(&tree, &progress, 0, "root", &mut entries, None);
        assert_eq!(entries[1].name, raw);
        let tree = tree.into_inner().unwrap();
        assert_eq!(tree.name(1), "\u{3bb}\u{fffd}");
        assert_eq!(tree.name(subs[0].0), tree.name(1));
    }

    #[test]
    fn errors_mark_incomplete_and_are_capped() {
        let progress = ScanProgress::default();
        let tree = Mutex::new(ScanTree::new_root("root".into(), "root".into(), true));
        let sub_entry = Entry { name: "sub".into(), kind: Kind::Dir, size: 0 };
        let sub = add_entries(&tree, &progress, 0, "root", &mut [sub_entry], None)[0].0;
        let denied = io::Error::from_raw_os_error(if cfg!(windows) { 5 } else { 13 });
        assert!(add_entries(&tree, &progress, sub, "root/sub", &mut [], Some(denied)).is_empty());
        for i in 0..250 {
            progress.add_error(format!("e{i}"));
        }
        let mut t = tree.into_inner().unwrap();
        t.finalize();
        assert!(t.incomplete(sub) && t.incomplete(0));
        assert_eq!(progress.errors.load(Ordering::Relaxed), 251);
        let messages = progress.error_messages();
        assert_eq!(messages.len(), MAX_REPORTED_ERRORS);
        assert!(!messages[0].contains("os error"), "{}", messages[0]);
        if cfg!(windows) {
            assert_eq!(messages[0], "root/sub: Access is denied.");
        } else {
            assert_eq!(messages[0], "root/sub: Permission denied");
        }
    }

    /// A folder this user cannot open is marked incomplete and reported.
    #[cfg(unix)]
    #[test]
    fn unreadable_folder() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, _, _) = local_fixture();
        let locked = dir.0.join("big").join("nested");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let r = scan_local(&[dir.0.clone()], &ScanProgress::default());
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        let r = r.unwrap();
        if r.error_count == 0 {
            return; // running as root
        }
        assert_eq!(r.error_count, 1);
        assert!(r.errors[0].ends_with(": permission denied") && r.errors[0].contains(": open "), "{}", r.errors[0]);
        assert!(r.tree.incomplete(r.tree.root));
        assert_eq!(r.tree.size(r.tree.root), 300_010);
    }

    /// Folders and other file systems are listed; without administrator rights a whole NTFS
    /// drive cannot be opened directly and the scan falls back to listing its folders.
    #[test]
    fn ntfs_fallback() {
        let (dir, _, _) = local_fixture();
        let tree = Mutex::new(ScanTree::new_root("x".into(), "x".into(), true));
        let (handled, _, err) = scan_ntfs_root(&root_string(&dir), 0, &tree, &ScanProgress::default());
        assert!(!handled);
        assert_eq!(err, Some(NtfsError::NotNtfs));
        #[cfg(windows)]
        {
            let system = format!("{}\\", std::env::var("SystemDrive").unwrap_or("C:".into()));
            match ntfs::open_volume(&system) {
                Err(e) if !crate::backend::drives::is_elevated() => {
                    assert_eq!(e, NtfsError::NeedsAdmin);
                    assert_eq!(e.to_string(), "reading an NTFS drive directly needs administrator rights");
                }
                other => eprintln!("elevated: {:?}", other.map(|_| ())),
            }
            assert!(volume_used_bytes(&system) > 0);
            assert_eq!(volume_used_bytes(&root_string(&dir)), 0);
        }
        #[cfg(unix)]
        assert!(volume_used_bytes("/") > 0);
    }

    #[test]
    fn footer_notes() {
        assert_eq!(ScanMode::LocalNtfs.footer_note(), "(file sizes) · read from the NTFS file table");
        if cfg!(windows) {
            assert_eq!(ScanMode::Local.footer_note(), "(file sizes) · scanned on this pc");
        }
    }

    /// Times the folder walk on a generated tree: `cargo test bench_folder_walk -- --ignored
    /// --nocapture`. KAMKM_BENCH_DIRS and KAMKM_BENCH_FILES set its shape.
    #[test]
    #[ignore]
    fn bench_folder_walk() {
        let env = |k: &str, d: usize| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
        let (dirs, per) = (env("KAMKM_BENCH_DIRS", 2000), env("KAMKM_BENCH_FILES", 25));
        let dir = TempDir::new("bench");
        let start = Instant::now();
        for d in 0..dirs {
            let sub = dir.0.join(format!("group{}", d % 40)).join(format!("folder{d}"));
            std::fs::create_dir_all(&sub).unwrap();
            for f in 0..per {
                std::fs::write(sub.join(format!("file{f}.dat")), vec![0u8; (d * 31 + f * 7) % 4000]).unwrap();
            }
        }
        eprintln!("made {} folders and {} files in {:?}", dirs + 40, dirs * per, start.elapsed());
        for run in 0..3 {
            let progress = ScanProgress::default();
            let start = Instant::now();
            let r = scan_local(&[dir.0.clone()], &progress).unwrap();
            eprintln!(
                "run {run}: {:?} for {} files, {} folders, {} bytes",
                start.elapsed(),
                r.files,
                progress.dirs.load(Ordering::Relaxed),
                r.tree.size(r.tree.root)
            );
            assert_eq!(r.files, dirs * per);
        }
    }
}
