//! Clean up, ported from `cleanup.go`, `cleanup_windows.go` and `cleanup_other.go`.
//!
//! Clean up lists space in this computer's scan that programs download or build again, such
//! as dependency folders, build output, package and browser caches, downloaded models, agent
//! worktrees without changes, Docker's build cache and the Recycle Bin, and clears what the
//! user picks. Nothing is removed until the user confirms, and only inside the scanned
//! folders. What is removed drops out of the scan's views as well.
//!
//! # How the UI uses it
//!
//! 1. On the UI thread, with the finished scan: [`plan_cleanup`] matches the tree against the
//!    rules (fast, no other programs are asked). Or call [`analyze_cleanup`], which does both
//!    steps at once.
//! 2. On a worker thread: [`finish_cleanup`] asks git, Docker and the Recycle Bin and returns
//!    the [`CleanupReport`] (groups, items, paths, notes, Recommended selection).
//! 3. After the user chose and confirmed: [`CleanupReport::selection`] (UI thread), then
//!    [`run_cleanup`] on a worker thread with a shared [`CleanupProgress`] that reports
//!    progress and can be cancelled.
//! 4. Back on the UI thread: [`apply_removed`] takes what is gone out of the scan.
//!
//! Every removal goes through [`check_removable_path`]: never a drive, never a scanned
//! folder, never anything outside the scan, never through a link or junction, and never on a
//! server.

// The UI wires this API in a later round; until then parts of it are unused.
#![allow(dead_code)]

use crate::backend::tree::ScanTree;
use rayon::prelude::*;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[allow(unused_imports)]
pub use crate::backend::cleanup_rules::{
    DOCKER_DOWN_NOTE, DockerFindings, start_docker, CLEAN_PATH_LIMIT, CleanGroup, CleanItem, CleanPath, CleanTarget, CleanupPlan, TargetKind,
    WorktreeCandidate, docker_bytes, plan_cleanup, worktree_git_dir,
};
use crate::backend::cleanup_rules::{
    DOCKER_CONTAINERS_ID, docker_items, installer_item, recycle_bin_item, worktree_busy_default, worktree_entries,
};

#[cfg(windows)]
#[path = "cleanup_windows.rs"]
pub(crate) mod platform;
#[cfg(not(windows))]
#[path = "cleanup_other.rs"]
pub(crate) mod platform;

/// The message for anything asked of a scan of a server.
pub const REMOTE_REFUSED: &str = "Files on a server cannot be deleted from here.";

// ---------------------------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------------------------

const IS_WINDOWS: bool = cfg!(windows);

/// The path separator of this computer.
pub const SEP: char = if cfg!(windows) { '\\' } else { '/' };

fn is_sep_byte(b: u8) -> bool {
    b == b'/' || (IS_WINDOWS && b == b'\\')
}

fn is_sep_char(c: char) -> bool {
    c == '/' || (IS_WINDOWS && c == '\\')
}

fn unc_len(b: &[u8]) -> usize {
    match b.iter().position(|&c| is_sep_byte(c)) {
        None => b.len(),
        Some(0) => 0,
        Some(h) => {
            let rest = &b[h + 1..];
            h + 1 + rest.iter().position(|&c| is_sep_byte(c)).unwrap_or(rest.len())
        }
    }
}

/// Length of the volume name at the start of `p` (`C:`, `\\host\share`, `\\?\C:`), as Go's
/// `filepath.VolumeName`. Always 0 outside Windows.
fn volume_len(p: &str) -> usize {
    if !IS_WINDOWS {
        return 0;
    }
    let b = p.as_bytes();
    if b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
        return 2;
    }
    if b.len() < 3 || !is_sep_byte(b[0]) || !is_sep_byte(b[1]) || is_sep_byte(b[2]) {
        return 0;
    }
    if b.len() >= 4 && (b[2] == b'?' || b[2] == b'.') && is_sep_byte(b[3]) {
        let rest = &b[4..];
        if rest.len() >= 2 && rest[1] == b':' && rest[0].is_ascii_alphabetic() {
            return 6;
        }
        if rest.len() >= 4 && rest[..3].eq_ignore_ascii_case(b"UNC") && is_sep_byte(rest[3]) {
            return 8 + unc_len(&b[8..]);
        }
        return 4 + rest.iter().position(|&c| is_sep_byte(c)).unwrap_or(rest.len());
    }
    2 + unc_len(&b[2..])
}

/// Cleans a path without a volume name, as Go's `filepath.Clean` does.
fn clean_rest(rest: &str) -> String {
    let rooted = rest.chars().next().is_some_and(is_sep_char);
    let mut out: Vec<&str> = Vec::new();
    for seg in rest.split(is_sep_char) {
        match seg {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|s| *s != "..") {
                    out.pop();
                } else if !rooted {
                    out.push("..");
                }
            }
            s => out.push(s),
        }
    }
    let mut s = String::with_capacity(rest.len());
    if rooted {
        s.push(SEP);
    }
    for (i, seg) in out.iter().enumerate() {
        if i > 0 {
            s.push(SEP);
        }
        s.push_str(seg);
    }
    if s.is_empty() {
        s.push('.');
    }
    s
}

/// The shortest lexically equal path, as Go's `filepath.Clean`: no `.` or `..` segments, no
/// doubled or trailing separators, and backslashes on Windows.
pub fn clean_path(p: &str) -> String {
    let vl = volume_len(p);
    let vol = if IS_WINDOWS { p[..vl].replace('/', "\\") } else { String::new() };
    let rest = &p[vl..];
    if rest.is_empty() {
        let b = p.as_bytes();
        if vl > 1 && is_sep_byte(b[0]) && is_sep_byte(b[1]) {
            return vol;
        }
        return vol + ".";
    }
    vol + &clean_rest(rest)
}

/// The folder holding `p`, as Go's `filepath.Dir`.
pub fn dir_of(p: &str) -> String {
    let vl = volume_len(p);
    let b = p.as_bytes();
    let mut i = p.len();
    while i > vl && !is_sep_byte(b[i - 1]) {
        i -= 1;
    }
    let d = clean_rest(&p[vl..i]);
    if d == "." && vl > 2 {
        return p[..vl].to_string();
    }
    format!("{}{}", &p[..vl], d)
}

/// Joins `name` to the folder `dir` and cleans the result.
pub fn join_path(dir: &str, name: &str) -> String {
    clean_path(&format!("{dir}{SEP}{name}"))
}

pub fn is_abs(p: &str) -> bool {
    !p.is_empty() && Path::new(p).is_absolute()
}

/// Whether `p` is the top of a drive (`C:\`, `/`).
pub fn is_drive_root(p: &str) -> bool {
    dir_of(p) == p
}

/// Whether two paths name the same place: exactly on Linux, ignoring case elsewhere.
pub fn same_path(a: &str, b: &str) -> bool {
    let (a, b) = (clean_path(a), clean_path(b));
    if cfg!(target_os = "linux") {
        a == b
    } else if a.is_ascii() && b.is_ascii() {
        a.eq_ignore_ascii_case(&b)
    } else {
        a == b || a.to_lowercase() == b.to_lowercase()
    }
}

/// Whether two names in a folder are the same: exactly on Linux, ignoring case elsewhere.
pub fn same_name(a: &str, b: &str) -> bool {
    if cfg!(target_os = "linux") {
        a == b
    } else if a.is_ascii() && b.is_ascii() {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b || a.to_lowercase() == b.to_lowercase()
    }
}

fn rel_eq(a: &str, b: &str) -> bool {
    if IS_WINDOWS {
        if a.is_ascii() && b.is_ascii() {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b || a.to_lowercase() == b.to_lowercase()
        }
    } else {
        a == b
    }
}

/// The volume name and the segments of a clean path.
fn split_segments(p: &str) -> (String, Vec<String>) {
    let c = clean_path(p);
    let vl = volume_len(&c);
    let segs = c[vl..].split(SEP).filter(|s| !s.is_empty() && *s != ".").map(str::to_string).collect();
    (c[..vl].to_string(), segs)
}

/// Whether `p` is strictly inside the folder `parent` (both full paths), as `isInside` in
/// the Go app.
pub fn is_inside(p: &str, parent: &str) -> bool {
    if is_abs(p) != is_abs(parent) {
        return false;
    }
    let (pv, ps) = split_segments(p);
    let (rv, rs) = split_segments(parent);
    if !rel_eq(&pv, &rv) || ps.len() <= rs.len() {
        return false;
    }
    rs.iter().zip(&ps).all(|(a, b)| rel_eq(a, b))
}

/// The scanned folders of a tree: its root, or each drive under "This PC".
pub fn scan_roots(tree: &ScanTree) -> Vec<String> {
    if tree.root >= tree.len() {
        return Vec::new();
    }
    let root_path = tree.path_of(tree.root);
    if is_abs(&root_path) && !root_path.contains('\0') {
        return vec![clean_path(&root_path)];
    }
    tree.children(tree.root)
        .filter(|&c| tree.is_dir(c))
        .map(|c| tree.path_of(c))
        .filter(|p| is_abs(p))
        .map(|p| clean_path(&p))
        .collect()
}

/// Whether `p` exists, without following a link at its end.
pub(crate) fn exists_no_follow(p: &str) -> bool {
    fs::symlink_metadata(p).is_ok()
}

/// Checks that a node of a finished scan of this computer may be removed. See
/// [`check_removable_path`].
pub fn check_removable(tree: &ScanTree, id: usize) -> Result<(), String> {
    if !tree.is_local {
        return Err(REMOTE_REFUSED.into());
    }
    if id >= tree.len() || tree.deleted(id) {
        return Err("That item is not in the scan results.".into());
    }
    let path = tree.path_of(id);
    if path.is_empty() {
        return Err("Choose a file or folder inside the scan to delete.".into());
    }
    check_removable_path(&scan_roots(tree), &clean_path(&path))
}

/// Refuses anything outside the scanned folders, the scanned folders and drives themselves,
/// and anything reached through a link or junction, whose target is not ours.
pub fn check_removable_path(roots: &[String], p: &str) -> Result<(), String> {
    check_removable_path_cached(roots, p, None)
}

/// Like [`check_removable_path`], optionally reusing a set of already-verified non-link
/// ancestor directories across multi-item batches to avoid O(items * depth) metadata syscalls.
pub(crate) fn check_removable_path_cached(
    roots: &[String],
    p: &str,
    mut verified_dirs: Option<&mut std::collections::HashSet<PathBuf>>,
) -> Result<(), String> {
    if p.is_empty() || !is_abs(p) || clean_path(p) != p {
        return Err(format!("\"{p}\" is not a full path."));
    }
    if is_drive_root(p) {
        return Err(format!("{p} is a whole drive and is never removed."));
    }
    let mut root: Option<&str> = None;
    for r in roots {
        if same_path(r, p) {
            return Err(format!("{p} is a scanned folder and is never removed."));
        }
        if is_inside(p, r) {
            root = Some(r);
        }
    }
    let Some(root) = root else {
        return Err(format!("{p} is outside the scanned folders and was left alone."));
    };
    // No folder on the way down may be a link: it could lead anywhere.
    let (_, root_segs) = split_segments(root);
    let (_, dir_segs) = split_segments(&dir_of(p));
    let mut cur = PathBuf::from(clean_path(root));
    for seg in dir_segs.iter().skip(root_segs.len()) {
        if seg == ".." {
            return Err(format!("\"{p}\" is not a plain path."));
        }
        cur.push(seg);
        if verified_dirs.as_deref().is_some_and(|set| set.contains(&cur)) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&cur) else {
            return Err(format!("{p} is no longer there."));
        };
        if !meta.is_dir() || platform::is_link(&cur, &meta) {
            return Err(format!("{p} is reached through a link and was left alone."));
        }
        if let Some(set) = verified_dirs.as_deref_mut() {
            set.insert(cur.clone());
        }
    }
    if !exists_no_follow(p) {
        return Err(format!("{p} is no longer there."));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Text
// ---------------------------------------------------------------------------------------------

/// "1 folder", "3 folders".
pub fn count_text(n: usize, one: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{n} {one}s") }
}

/// The first non-empty line of a program's output, or `err`.
pub fn first_line(out: &str, err: &str) -> String {
    out.lines().map(str::trim).find(|l| !l.is_empty()).map(str::to_string).unwrap_or_else(|| err.to_string())
}

/// An OS error's text without Rust's " (os error N)" suffix, as Go prints it.
pub(crate) fn os_error_text(e: &io::Error) -> String {
    let s = e.to_string();
    match s.rfind(" (os error ") {
        Some(i) if s.ends_with(')') => s[..i].to_string(),
        _ => s,
    }
}

// ---------------------------------------------------------------------------------------------
// Other programs, the Recycle Bin and the Trash
// ---------------------------------------------------------------------------------------------

/// What a program printed.
#[derive(Debug, Clone, Default)]
pub struct CommandOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
    /// "exit status N" when it failed.
    pub status: String,
}

impl CommandOutput {
    /// The first line of what it printed, or its exit status.
    pub fn first_line(&self) -> String {
        first_line(&format!("{}\n{}", self.stdout, self.stderr), &self.status)
    }
}

/// Runs other programs (git, docker, a tool's clean command). Tests replace it so that
/// nothing on the machine is touched.
pub trait CommandRunner: Send + Sync {
    /// The full path of a program found in PATH.
    fn look_path(&self, program: &str) -> Option<String>;
    /// Runs a program without a window and waits for it, at most `timeout` and until
    /// `cancel` is set. `Err` means it could not run or did not finish.
    fn run(&self, program: &str, args: &[String], timeout: Duration, cancel: &AtomicBool) -> Result<CommandOutput, String>;
}

/// Runs programs for real.
pub struct SystemRunner;

fn is_executable(p: &Path) -> bool {
    let Ok(meta) = fs::metadata(p) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Finds a program in PATH, as Go's `exec.LookPath` (the current folder is not searched).
pub fn look_path(program: &str) -> Option<String> {
    let p = Path::new(program);
    if p.is_absolute() || p.components().count() > 1 {
        return is_executable(p).then(|| program.to_string());
    }
    let path = std::env::var_os("PATH")?;
    let exts: Vec<String> = if IS_WINDOWS && p.extension().is_none() {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
            .split(';')
            .filter(|e| !e.is_empty())
            .map(|e| e.to_ascii_lowercase())
            .collect()
    } else {
        vec![String::new()]
    };
    for dir in std::env::split_paths(&path) {
        if dir.as_os_str().is_empty() || !dir.is_absolute() {
            continue;
        }
        for ext in &exts {
            let cand = dir.join(format!("{program}{ext}"));
            if is_executable(&cand) {
                return Some(cand.to_string_lossy().into_owned());
            }
        }
    }
    None
}

impl CommandRunner for SystemRunner {
    fn look_path(&self, program: &str) -> Option<String> {
        look_path(program)
    }

    fn run(&self, program: &str, args: &[String], timeout: Duration, cancel: &AtomicBool) -> Result<CommandOutput, String> {
        let mut cmd = Command::new(program);
        cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        platform::hide_window(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| os_error_text(&e))?;
        let read = |pipe: Option<Box<dyn io::Read + Send>>| {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                if let Some(mut p) = pipe {
                    let _ = p.read_to_end(&mut buf);
                }
                String::from_utf8_lossy(&buf).into_owned()
            })
        };
        let out = read(child.stdout.take().map(|p| Box::new(p) as Box<dyn io::Read + Send>));
        let err = read(child.stderr.take().map(|p| Box::new(p) as Box<dyn io::Read + Send>));
        let start = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break s,
                Ok(None) => {
                    let why = if cancel.load(Ordering::Relaxed) {
                        Some("Stopped.".to_string())
                    } else if start.elapsed() > timeout {
                        Some(format!("{program} did not finish in time."))
                    } else {
                        None
                    };
                    if let Some(why) = why {
                        let _ = child.kill();
                        let _ = child.wait();
                        // The readers end when the pipes close; programs it started may keep
                        // them open, so they are not waited for.
                        return Err(why);
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => return Err(os_error_text(&e)),
            }
        };
        let stdout = out.join().unwrap_or_default();
        let stderr = err.join().unwrap_or_default();
        Ok(CommandOutput {
            success: status.success(),
            stdout,
            stderr,
            status: match status.code() {
                Some(c) => format!("exit status {c}"),
                None => "the program was stopped".into(),
            },
        })
    }
}

/// The Recycle Bin of Windows. Tests replace it so the machine's bin is never emptied.
pub trait RecycleBin: Send + Sync {
    /// Bytes and items in the Recycle Bin of every drive, or `None` where there is none.
    fn query(&self) -> Option<(u64, u64)>;
    /// Empties the Recycle Bin of every drive.
    fn empty(&self) -> Result<(), String>;
}

/// The real Recycle Bin (Windows only; macOS and Linux keep their Trash in the scan).
pub struct SystemRecycleBin;

impl RecycleBin for SystemRecycleBin {
    fn query(&self) -> Option<(u64, u64)> {
        platform::recycle_bin_size().ok()
    }
    fn empty(&self) -> Result<(), String> {
        platform::empty_recycle_bin()
    }
}

pub type WorktreeBusyFn = Arc<dyn Fn(&str, &AtomicBool) -> String + Send + Sync>;
pub type TrashFn = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

static SYSTEM_TRASH: std::sync::LazyLock<TrashFn> =
    std::sync::LazyLock::new(|| Arc::new(platform::move_to_trash));

/// Everything Clean up and Delete ask of the machine. [`CleanupEnv::system`] is the real
/// machine; tests replace parts of it.
#[derive(Clone)]
pub struct CleanupEnv {
    /// The user's folder.
    pub home: Option<String>,
    /// Whether a scanned folder holds the system's own folders (Windows, Program Files),
    /// which the project search leaves out. Normally: it is the top of a drive.
    pub system_top: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    pub runner: Arc<dyn CommandRunner>,
    pub recycle_bin: Arc<dyn RecycleBin>,
    /// Why a worktree should be kept, or "" when it can go. `None` asks git.
    pub worktree_busy: Option<WorktreeBusyFn>,
    /// Moves a path to the Recycle Bin or Trash.
    pub trash: TrashFn,
    /// Opens Docker Desktop as an app; returns whether it was found.
    pub open_docker_app: Arc<dyn Fn() -> bool + Send + Sync>,
    /// How often to ask Docker whether it answers yet while it starts.
    pub docker_poll: Duration,
    /// Whether folders deleted for good are moved aside and deleted in the background (see
    /// [`crate::backend::detach`]). Off in tests unless they test it.
    pub detach: bool,
}

impl CleanupEnv {
    pub fn system() -> Self {
        Self {
            home: dirs::home_dir().map(|h| clean_path(&h.to_string_lossy())),
            system_top: Arc::new(is_drive_root),
            runner: Arc::new(SystemRunner),
            recycle_bin: Arc::new(SystemRecycleBin),
            worktree_busy: None,
            trash: SYSTEM_TRASH.clone(),
            open_docker_app: Arc::new(crate::backend::cleanup_rules::open_docker_app),
            docker_poll: Duration::from_secs(3),
            detach: !cfg!(test),
        }
    }

    /// True when `trash` has not been replaced by a custom test hook.
    pub(crate) fn is_system_trash(&self) -> bool {
        Arc::ptr_eq(&self.trash, &SYSTEM_TRASH)
    }

    /// Why the worktree at `dir` should be kept, or "" when it can go.
    pub fn worktree_busy(&self, dir: &str, cancel: &AtomicBool) -> String {
        match &self.worktree_busy {
            Some(f) => f(dir, cancel),
            None => worktree_busy_default(self.runner.as_ref(), dir, cancel),
        }
    }
}

impl Default for CleanupEnv {
    fn default() -> Self {
        Self::system()
    }
}

// ---------------------------------------------------------------------------------------------
// Finding
// ---------------------------------------------------------------------------------------------

/// The total of one group of the list.
#[derive(Debug, Clone)]
pub struct CleanGroupTotal {
    pub group: CleanGroup,
    pub size: u64,
    pub items: usize,
}

/// What a finished scan holds that can be cleared.
#[derive(Debug, Clone, Default)]
pub struct CleanupReport {
    /// In the order the page lists them: by group, then largest first.
    pub items: Vec<CleanItem>,
    /// The groups that have items, in order, with their totals.
    pub groups: Vec<CleanGroupTotal>,
    /// The user's folder is part of the scan; without it, caches were not looked for.
    pub home_in: bool,
    /// Lines for the top of the list, such as that the user's folder was not scanned.
    pub warnings: Vec<String>,
    /// Docker's lines for the top of the list, replaced when Docker is started.
    pub docker_notes: Vec<String>,
    /// Docker is installed but did not answer.
    pub docker_down: bool,
    /// The scanned folders the paths are checked against when clearing.
    pub roots: Vec<String>,
    /// Identifies the scan the report was made from.
    pub scan_key: String,
}

/// Something that identifies a scan, to notice when it changed since Clean up looked at it.
pub(crate) fn scan_key(tree: &ScanTree) -> String {
    format!("{}|{}", scan_roots(tree).join("|"), tree.len())
}

impl CleanupReport {
    /// All the space the items take.
    pub fn total(&self) -> u64 {
        self.items.iter().map(|i| i.size).sum()
    }

    /// The items of one group.
    pub fn items_in(&self, group: CleanGroup) -> impl Iterator<Item = &CleanItem> {
        self.items.iter().filter(move |i| i.group == group)
    }

    /// The items Recommended chooses: everything that has no warning.
    pub fn recommended_ids(&self) -> Vec<String> {
        self.items.iter().filter(|i| i.is_recommended()).map(|i| i.id.clone()).collect()
    }

    /// Chooses everything that has no warning (the Recommended button).
    pub fn select_recommended(&mut self) {
        for i in &mut self.items {
            let on = i.is_recommended();
            i.set_selected(on);
        }
    }

    /// Chooses nothing (the None button).
    pub fn select_none(&mut self) {
        for i in &mut self.items {
            i.set_selected(false);
        }
    }

    /// How many items are chosen and the size of their ticked paths.
    pub fn selected_size(&self) -> (usize, u64) {
        self.items.iter().filter(|i| i.selected).fold((0, 0), |(n, s), i| (n + 1, s + i.chosen().1))
    }

    /// Refuses a tree other than the one the report was made from.
    pub fn check_tree(&self, tree: &ScanTree) -> Result<(), String> {
        if scan_key(tree) != self.scan_key {
            return Err("The scan changed since Clean up looked at it. Choose Clean up again.".into());
        }
        Ok(())
    }

    /// The items with these ids, with only their ticked paths, to clear with [`run_cleanup`].
    /// Stopped containers go first, so the images they held are unused when images are pruned.
    pub fn selection(&self, ids: &[String]) -> Result<CleanupSelection, String> {
        let mut items: Vec<CleanItem> = self
            .items
            .iter()
            .filter(|i| ids.contains(&i.id))
            .filter_map(|i| {
                let mut c = i.clone();
                c.targets.retain(|t| !t.skip);
                if c.targets.is_empty() {
                    return None;
                }
                c.finish();
                Some(c)
            })
            .collect();
        if items.is_empty() {
            return Err("Choose something to clear first.".into());
        }
        items.sort_by_key(|i| i.id != DOCKER_CONTAINERS_ID);
        Ok(CleanupSelection { roots: self.roots.clone(), items })
    }

    /// The items whose `selected` flag is set, to clear with [`run_cleanup`].
    pub fn selected(&self) -> Result<CleanupSelection, String> {
        let ids: Vec<String> = self.items.iter().filter(|i| i.selected).map(|i| i.id.clone()).collect();
        self.selection(&ids)
    }

    /// Shows one of an item's listed paths in the file manager.
    pub fn reveal_path(&self, id: &str, index: usize) -> Result<(), String> {
        let p = self
            .items
            .iter()
            .find(|i| i.id == id)
            .and_then(|i| i.paths.get(index))
            .map(|p| p.path.clone())
            .unwrap_or_default();
        if p.is_empty() || !is_abs(&p) {
            return Err("That item is no longer listed.".into());
        }
        if !exists_no_follow(&p) {
            return Err(format!("{p} is no longer there."));
        }
        crate::backend::open::reveal(&p)
    }

    /// Puts what a started Docker can clear in place of its items and notes. What else is
    /// chosen stays chosen.
    pub fn take_docker(&mut self, found: DockerFindings) {
        self.items.retain(|i| !i.targets.iter().any(|t| t.kind == TargetKind::RunDocker));
        for mut i in found.items {
            i.finish();
            if i.size > 0 || i.id == DOCKER_CONTAINERS_ID {
                self.items.push(i);
            }
        }
        self.items.sort_by(|a, b| a.group.cmp(&b.group).then_with(|| b.size.cmp(&a.size)));
        self.groups = group_totals(&self.items);
        self.docker_notes = found.notes;
        self.docker_down = found.down;
    }

    /// Takes the outcome of [`run_cleanup`] into the list: cleared items drop out, the rest
    /// show what was freed and what failed.
    /// Paths that were unticked stay in their item.
    pub fn apply_outcome(&mut self, outcome: &CleanupOutcome) {
        for done in &outcome.items {
            if let Some(i) = self.items.iter_mut().find(|i| i.id == done.id) {
                let mut left: Vec<CleanTarget> = std::mem::take(&mut i.targets).into_iter().filter(|t| t.skip).collect();
                left.extend(done.targets.iter().cloned());
                *i = done.clone();
                i.targets = left;
                i.set_selected(false);
                i.finish();
            }
        }
        self.items.retain(|i| !i.targets.is_empty() || !i.failed.is_empty());
        self.groups = group_totals(&self.items);
    }
}

fn group_totals(items: &[CleanItem]) -> Vec<CleanGroupTotal> {
    let mut out: Vec<CleanGroupTotal> = Vec::new();
    for g in CleanGroup::ORDER {
        let (n, size) = items.iter().filter(|i| i.group == g).fold((0, 0u64), |(n, s), i| (n + 1, s + i.size));
        if n > 0 {
            out.push(CleanGroupTotal { group: g, size, items: n });
        }
    }
    out
}

/// Finds what the scan holds that can be cleared, asking git, Docker and the Recycle Bin too.
/// This can take a few seconds; the UI should run [`plan_cleanup`] on its thread and
/// [`finish_cleanup`] on a worker.
pub fn analyze_cleanup(tree: &ScanTree) -> Result<CleanupReport, String> {
    let env = CleanupEnv::system();
    let plan = plan_cleanup(tree, &env)?;
    finish_cleanup(plan, &env, &AtomicBool::new(false))
}

/// Completes a plan: asks git about agent worktrees, Docker about its cache, and the Recycle
/// Bin about its size. Returns `Err("Stopped.")` when `cancel` was set.
pub fn finish_cleanup(plan: CleanupPlan, env: &CleanupEnv, cancel: &AtomicBool) -> Result<CleanupReport, String> {
    let mut items = plan.entries;
    if let Some(inst) = installer_item(&plan.installers, cancel) {
        items.push(inst);
    }
    items.extend(worktree_entries(env, &plan.worktrees, cancel));
    let docker = docker_items(env, cancel);
    items.extend(docker.items);
    if let Some(bin) = recycle_bin_item(env) {
        items.push(bin);
    }
    if cancel.load(Ordering::Relaxed) {
        return Err("Stopped.".into());
    }
    items.retain_mut(|i| {
        if i.targets.is_empty() {
            return false;
        }
        i.finish();
        // Stopped containers are offered even when they hold next to nothing on disk.
        i.size > 0 || i.id == DOCKER_CONTAINERS_ID
    });
    items.sort_by(|a, b| a.group.cmp(&b.group).then_with(|| b.size.cmp(&a.size)));
    let mut warnings = Vec::new();
    if !plan.home_in {
        warnings.push("Your user folder was not scanned, so its caches are not listed.".to_string());
    }
    Ok(CleanupReport {
        groups: group_totals(&items),
        items,
        home_in: plan.home_in,
        warnings,
        docker_notes: docker.notes,
        docker_down: docker.down,
        roots: plan.roots,
        scan_key: plan.scan_key,
    })
}

// ---------------------------------------------------------------------------------------------
// Clearing
// ---------------------------------------------------------------------------------------------

/// The chosen items, with the scanned folders their paths must stay inside.
#[derive(Debug, Clone)]
pub struct CleanupSelection {
    pub roots: Vec<String>,
    pub items: Vec<CleanItem>,
}

impl CleanupSelection {
    pub fn total(&self) -> u64 {
        self.items.iter().map(|i| i.size).sum()
    }
}

/// Progress of [`run_cleanup`], shared with the UI thread.
#[derive(Debug, Default)]
pub struct CleanupProgress {
    pub total: AtomicU64,
    pub done: AtomicU64,
    pub freed: AtomicU64,
    pub cancelled: AtomicBool,
    pub finished: AtomicBool,
    current: Mutex<String>,
}

impl CleanupProgress {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    /// Stops after the target being cleared now.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
    /// The path being cleared now.
    pub fn current(&self) -> String {
        self.current.lock().map(|c| c.clone()).unwrap_or_default()
    }
    fn set_current(&self, p: &str) {
        if let Ok(mut c) = self.current.lock() {
            *c = p.to_string();
        }
    }
    /// (done, total, freed) in bytes.
    pub fn snapshot(&self) -> (u64, u64, u64) {
        (self.done.load(Ordering::Relaxed), self.total.load(Ordering::Relaxed), self.freed.load(Ordering::Relaxed))
    }
}

/// A node of the scan that is gone from the disk, for [`apply_removed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedNode {
    pub node_id: usize,
    pub path: String,
}

/// What [`run_cleanup`] did.
#[derive(Debug, Clone, Default)]
pub struct CleanupOutcome {
    /// The chosen items after clearing, with `freed`, `failed` and what is left of them.
    pub items: Vec<CleanItem>,
    pub freed: u64,
    /// Targets cleared completely.
    pub cleared: usize,
    pub cancelled: bool,
    /// "Stopped. What was cleared before stopping is gone." when it was cancelled.
    pub error: Option<String>,
    /// Every error, one per target that was not cleared completely.
    pub errors: Vec<String>,
    /// Nodes of the scan that are gone, for [`apply_removed`].
    pub removed: Vec<RemovedNode>,
}

/// Clears the chosen items one target at a time, with the real machine.
pub fn run_cleanup(selection: CleanupSelection, progress: &CleanupProgress) -> CleanupOutcome {
    run_cleanup_with(selection, progress, &CleanupEnv::system())
}

/// Clears the chosen items one target at a time.
pub fn run_cleanup_with(selection: CleanupSelection, progress: &CleanupProgress, env: &CleanupEnv) -> CleanupOutcome {
    let roots = selection.roots;
    let mut items = selection.items;
    progress.total.store(items.iter().map(|i| i.size).sum(), Ordering::Relaxed);
    progress.done.store(0, Ordering::Relaxed);
    progress.freed.store(0, Ordering::Relaxed);
    let mut out = CleanupOutcome::default();
    let mut verified_dirs = std::collections::HashSet::new();
    for item in &mut items {
        item.freed = 0;
        item.failed.clear();
        let mut kept = Vec::new();
        let targets = std::mem::take(&mut item.targets);
        // Batch stopped Docker container removals (`docker rm <id1> <id2> ...`) so clearing
        // dozens or hundreds of containers spawns O(N/64) processes instead of O(N).
        if item.id == DOCKER_CONTAINERS_ID
            && targets.len() > 1
            && targets.iter().all(|t| {
                t.kind == TargetKind::RunDocker
                    && t.args.len() == 2
                    && t.args[0] == "rm"
                    && t.program == targets[0].program
            })
        {
            const DOCKER_RM_BATCH: usize = 64;
            let mut iter = targets.into_iter().peekable();
            while iter.peek().is_some() {
                if progress.is_cancelled() {
                    kept.extend(iter);
                    break;
                }
                let batch: Vec<CleanTarget> = iter.by_ref().take(DOCKER_RM_BATCH).collect();
                progress.set_current(&batch[0].path);
                let mut args = Vec::with_capacity(1 + batch.len());
                args.push("rm".to_string());
                for t in &batch {
                    args.push(t.args[1].clone());
                }
                let run_res = env.runner.run(
                    &batch[0].program,
                    &args,
                    Duration::from_secs(30 * 60),
                    &progress.cancelled,
                );
                match run_res {
                    Ok(o) if o.success => {
                        for t in batch {
                            item.freed += t.size;
                            out.freed += t.size;
                            progress.freed.fetch_add(t.size, Ordering::Relaxed);
                            progress.done.fetch_add(t.size, Ordering::Relaxed);
                            out.cleared += 1;
                        }
                    }
                    Ok(o) => {
                        // `docker rm` prints each removed container ID on stdout even when
                        // another container in the batch failed.
                        let removed_ids: std::collections::HashSet<&str> =
                            o.stdout.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
                        let batch_err = o.first_line();
                        for t in batch {
                            if removed_ids.contains(t.args[1].as_str()) {
                                item.freed += t.size;
                                out.freed += t.size;
                                progress.freed.fetch_add(t.size, Ordering::Relaxed);
                                progress.done.fetch_add(t.size, Ordering::Relaxed);
                                out.cleared += 1;
                            } else {
                                progress.done.fetch_add(t.size, Ordering::Relaxed);
                                let e = format!("{}: {batch_err}", t.path);
                                if item.failed.len() < 20 {
                                    item.failed.push(e.clone());
                                }
                                out.errors.push(e);
                                kept.push(t);
                            }
                        }
                    }
                    Err(err_msg) => {
                        for t in batch {
                            progress.done.fetch_add(t.size, Ordering::Relaxed);
                            let e = format!("{}: {err_msg}", t.path);
                            if item.failed.len() < 20 {
                                item.failed.push(e.clone());
                            }
                            out.errors.push(e);
                            kept.push(t);
                        }
                    }
                }
            }
            item.targets = kept;
            item.finish();
            continue;
        }
        for mut t in targets {
            if progress.is_cancelled() {
                kept.push(t);
                continue;
            }
            progress.set_current(&t.path);
            let (freed, res) = clear_target_cached(&roots, &t, env, &progress.cancelled, Some(&mut verified_dirs));
            collect_removed(&t, &mut out.removed);
            item.freed += freed;
            out.freed += freed;
            progress.freed.fetch_add(freed, Ordering::Relaxed);
            progress.done.fetch_add(t.size, Ordering::Relaxed);
            match res {
                Ok(()) => out.cleared += 1,
                Err(e) => {
                    if item.failed.len() < 20 {
                        item.failed.push(e.clone());
                    }
                    out.errors.push(e);
                    t.size = t.size.saturating_sub(freed);
                    kept.push(t);
                }
            }
        }
        item.targets = kept;
        item.finish();
    }
    progress.set_current("");
    if progress.is_cancelled() {
        out.cancelled = true;
        out.error = Some("Stopped. What was cleared before stopping is gone.".into());
    }
    out.items = items;
    progress.finished.store(true, Ordering::Relaxed);
    out
}

/// Notes the nodes of a target that are no longer on the disk.
fn collect_removed(t: &CleanTarget, out: &mut Vec<RemovedNode>) {
    match t.kind {
        TargetKind::RunDocker => {}
        TargetKind::RemoveContents | TargetKind::EmptyBin => {
            if t.children.len() > 1 && is_abs(&t.path) {
                // One directory listing replaces N sequential `symlink_metadata` syscalls.
                match fs::read_dir(&t.path) {
                    Ok(rd) => {
                        let mut alive = std::collections::HashSet::new();
                        for entry in rd.flatten() {
                            let name = entry.file_name().to_string_lossy().into_owned();
                            alive.insert(if cfg!(target_os = "linux") { name } else { name.to_lowercase() });
                        }
                        for (id, p) in &t.children {
                            let present = Path::new(p)
                                .file_name()
                                .map(|n| {
                                    let s = n.to_string_lossy();
                                    if cfg!(target_os = "linux") {
                                        alive.contains(s.as_ref())
                                    } else {
                                        alive.contains(&s.to_lowercase())
                                    }
                                })
                                .unwrap_or_else(|| exists_no_follow(p));
                            if !present {
                                out.push(RemovedNode { node_id: *id, path: p.clone() });
                            }
                        }
                        return;
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        for (id, p) in &t.children {
                            out.push(RemovedNode { node_id: *id, path: p.clone() });
                        }
                        return;
                    }
                    Err(_) => {}
                }
            }
            for (id, p) in &t.children {
                if !exists_no_follow(p) {
                    out.push(RemovedNode { node_id: *id, path: p.clone() });
                }
            }
        }
        _ => {
            if let Some(id) = t.node_id
                && !exists_no_follow(&t.path)
            {
                out.push(RemovedNode { node_id: id, path: t.path.clone() });
            }
        }
    }
}

/// Takes what was removed out of the scan's views; the folders above shrink. Nodes whose path
/// no longer matches (another scan) are left alone. Returns how many were taken out.
pub fn apply_removed(tree: &mut ScanTree, removed: &[RemovedNode]) -> usize {
    let mut n = 0;
    for r in removed {
        let ok = r.node_id < tree.len()
            && !tree.deleted(r.node_id)
            && r.node_id != tree.root
            && same_path(&tree.path_of(r.node_id), &r.path);
        if ok {
            tree.mark_deleted(r.node_id);
            n += 1;
        }
    }
    n
}

/// Clears the items whose `selected` flag is set, right away on this thread, and takes what
/// is gone out of the tree. Returns (bytes freed, targets cleared, errors). Kept for the
/// current UI; new code should use [`run_cleanup`] on a worker thread.
pub fn execute_cleanup(items: &[CleanItem], tree: &mut ScanTree) -> (u64, usize, Vec<String>) {
    if !tree.is_local {
        return (0, 0, vec![REMOTE_REFUSED.into()]);
    }
    let selection = CleanupSelection {
        roots: scan_roots(tree),
        items: items
            .iter()
            .filter(|i| i.selected)
            .filter_map(|i| {
                let mut c = i.clone();
                c.targets.retain(|t| !t.skip);
                (!c.targets.is_empty()).then(|| {
                    c.finish();
                    c
                })
            })
            .collect(),
    };
    if selection.items.is_empty() {
        return (0, 0, vec!["Choose something to clear first.".into()]);
    }
    let progress = CleanupProgress::default();
    let out = run_cleanup(selection, &progress);
    apply_removed(tree, &out.removed);
    (out.freed, out.cleared, out.errors)
}

/// Removes one target and returns the bytes it freed.
pub(crate) fn clear_target(roots: &[String], t: &CleanTarget, env: &CleanupEnv, cancel: &AtomicBool) -> (u64, Result<(), String>) {
    clear_target_cached(roots, t, env, cancel, None)
}

fn clear_target_cached(
    roots: &[String],
    t: &CleanTarget,
    env: &CleanupEnv,
    cancel: &AtomicBool,
    verified_dirs: Option<&mut std::collections::HashSet<PathBuf>>,
) -> (u64, Result<(), String>) {
    match t.kind {
        TargetKind::RunDocker => {
            return match env.runner.run(&t.program, &t.args, Duration::from_secs(30 * 60), cancel) {
                Ok(o) if o.success => (t.size, Ok(())),
                Ok(o) => (0, Err(format!("{}: {}", t.path, o.first_line()))),
                Err(e) => (0, Err(format!("{}: {e}", t.path))),
            };
        }
        TargetKind::EmptyBin if !is_abs(&t.path) => {
            return match env.recycle_bin.empty() {
                Ok(()) => (t.size, Ok(())),
                Err(e) => (0, Err(format!("Recycle Bin: {e}"))),
            };
        }
        _ => {}
    }
    if let Err(e) = check_removable_path_cached(roots, &t.path, verified_dirs) {
        return (0, Err(e));
    }
    match t.kind {
        TargetKind::RemoveWorktree => remove_worktree(t, env, cancel),
        TargetKind::RunCommand => {
            // Removing it directly is much faster than the tool's own command. When something
            // is left, the command may know better, and whatever it leaves is removed after.
            let (freed, res) = remove_tree(&t.path, t.size, cancel, env.detach);
            if res.is_ok() || cancel.load(Ordering::Relaxed) {
                return (freed, res);
            }
            if let Some(p) = env.runner.look_path(&t.program) {
                let _ = env.runner.run(&p, &t.args, Duration::from_secs(30 * 60), cancel);
            }
            if !exists_no_follow(&t.path) {
                return (t.size, Ok(()));
            }
            remove_tree(&t.path, t.size, cancel, false)
        }
        TargetKind::RemoveAvd => {
            let (freed, res) = remove_tree(&t.path, t.size, cancel, env.detach);
            if res.is_ok() {
                let ini = match Path::new(&t.path).extension() {
                    Some(ext) => format!("{}.ini", &t.path[..t.path.len() - ext.len() - 1]),
                    None => format!("{}.ini", t.path),
                };
                let _ = fs::remove_file(ini);
            }
            (freed, res)
        }
        TargetKind::RemoveContents | TargetKind::EmptyBin => {
            let entries = match fs::read_dir(&t.path) {
                Ok(e) => e,
                Err(e) => return (0, Err(format!("{}: {}", t.path, os_error_text(&e)))),
            };
            // Many at once: a cache often holds thousands of files side by side.
            let paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            let in_use = AtomicUsize::new(0);
            paths.par_iter().for_each(|p| {
                if !cancel.load(Ordering::Relaxed) && remove_all_or_stop(p, cancel).is_err() && !cancel.load(Ordering::Relaxed) {
                    in_use.fetch_add(1, Ordering::Relaxed);
                }
            });
            let in_use = in_use.into_inner();
            let freed = size_gone(&t.path, t.size);
            if cancel.load(Ordering::Relaxed) {
                return (freed, Err(format!("{}: Stopped.", t.path)));
            }
            if in_use > 0 {
                return (
                    freed,
                    Err(format!(
                        "{}: {} could not be removed, most likely because programs have them open.",
                        t.path,
                        count_text(in_use, "item")
                    )),
                );
            }
            (freed, Ok(()))
        }
        TargetKind::RemovePath | TargetKind::RunDocker => remove_tree(&t.path, t.size, cancel, env.detach),
    }
}

/// Removes a git worktree that git status found clean. `git worktree remove` deletes the
/// folder file by file, which takes minutes with dependencies and build output inside, so the
/// folder is removed here and then the repository's record of it, as git does. git itself
/// still removes worktrees that are locked or hold submodules, as it checks those.
fn remove_worktree(t: &CleanTarget, env: &CleanupEnv, cancel: &AtomicBool) -> (u64, Result<(), String>) {
    let why = env.worktree_busy(&t.path, cancel);
    if !why.is_empty() {
        return (0, Err(format!("{} was left alone: it is now {why}.", t.path)));
    }
    let git_dir = match worktree_git_dir(&t.path) {
        Ok(g) => g,
        Err(e) => return (0, Err(format!("{}: {e}", t.path))),
    };
    if !exists_no_follow(&git_dir) {
        // Orphaned: the repository no longer knows it.
        return remove_tree(&t.path, t.size, cancel, env.detach);
    }
    let locked = exists_no_follow(&join_path(&git_dir, "locked"));
    let submodules = exists_no_follow(&join_path(&t.path, ".gitmodules"));
    if locked || submodules || !own_worktree_record(&git_dir, &t.path) {
        // Run git from the main repository, not from inside the folder it removes.
        let common = dir_of(&dir_of(&git_dir));
        let args: Vec<String> = ["--git-dir", &common, "worktree", "remove", &t.path].iter().map(|s| s.to_string()).collect();
        let git = env.runner.look_path("git").unwrap_or_else(|| "git".into());
        return match env.runner.run(&git, &args, Duration::from_secs(10 * 60), cancel) {
            Ok(o) if o.success => (t.size, Ok(())),
            Ok(o) => (size_gone(&t.path, t.size), Err(format!("{}: {}", t.path, o.first_line()))),
            Err(e) => (size_gone(&t.path, t.size), Err(format!("{}: {e}", t.path))),
        };
    }
    let (freed, res) = remove_tree(&t.path, t.size, cancel, env.detach);
    if res.is_err() {
        return (freed, res);
    }
    // The record is a few small files in the repository's worktrees folder.
    match remove_all(Path::new(&git_dir)) {
        Ok(()) => (freed, Ok(())),
        Err((p, e)) => (
            freed,
            Err(format!("{} was removed, but git still lists it: {} could not be removed ({}).", t.path, p.display(), os_error_text(&e))),
        ),
    }
}

/// Whether `git_dir` is a repository's record of the worktree at `dir`: a folder in its
/// worktrees folder that points back at `dir`. Only such a folder is removed.
fn own_worktree_record(git_dir: &str, dir: &str) -> bool {
    let worktrees = dir_of(git_dir);
    if !Path::new(&worktrees).file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case("worktrees")) {
        return false;
    }
    if !exists_no_follow(&join_path(&dir_of(&worktrees), "HEAD")) {
        return false;
    }
    let Ok(back) = fs::read_to_string(join_path(git_dir, "gitdir")) else {
        return false;
    };
    let back = back.trim();
    let back = if is_abs(back) { clean_path(back) } else { join_path(git_dir, back) };
    same_path(&back, &join_path(dir, ".git"))
}

/// Removes a file or folder for good and returns the bytes it freed. With `detach`, a folder
/// is moved aside and deleted in the background when it can be (see
/// [`crate::backend::detach`]).
pub(crate) fn remove_tree(path: &str, size: u64, cancel: &AtomicBool, detach: bool) -> (u64, Result<(), String>) {
    if cancel.load(Ordering::Relaxed) {
        return (0, Err("Stopped.".into()));
    }
    if detach && crate::backend::detach::remove_detached(Path::new(path)) {
        return (size, Ok(()));
    }
    match remove_all_or_stop(Path::new(path), cancel) {
        Ok(()) => (size, Ok(())),
        Err(_) if cancel.load(Ordering::Relaxed) => (size_gone(path, size), Err(format!("{path}: Stopped."))),
        Err((failed, e)) => (
            size_gone(path, size),
            Err(format!(
                "{path}: {} could not be removed ({}). A program may have it open.",
                failed.display(),
                os_error_text(&e)
            )),
        ),
    }
}

/// Removes `p` and everything below it without following links: a link or junction is
/// removed, never what it points at. Read-only files and folders are made writable first.
/// On failure, returns a path that is left and the error.
pub(crate) fn remove_all(p: &Path) -> Result<(), (PathBuf, io::Error)> {
    remove_all_or_stop(p, &AtomicBool::new(false))
}

/// [`remove_all`] that stops when `cancel` is set, leaving the rest.
pub(crate) fn remove_all_or_stop(p: &Path, cancel: &AtomicBool) -> Result<(), (PathBuf, io::Error)> {
    let meta = match fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err((p.to_path_buf(), e)),
    };
    // On Windows a folder is first deleted many files at a time, which is several times
    // faster; anything that way leaves is removed below the slower way.
    #[cfg(windows)]
    if meta.is_dir() && !platform::is_link(p, &meta) {
        match crate::backend::fastdelete::remove_dir(p, cancel) {
            Ok(()) => return Ok(()),
            Err(e) if cancel.load(Ordering::Relaxed) => return Err((p.to_path_buf(), e)),
            Err(_) => {}
        }
    }
    let first = if meta.is_dir() && !platform::is_link(p, &meta) {
        // std's remove_dir_all opens each folder relative to its parent and never follows
        // links or junctions, so nothing outside the folder can be reached.
        fs::remove_dir_all(p)
    } else {
        platform::remove_entry(p, &meta)
    };
    let Err(err) = first else {
        return Ok(());
    };
    if err.kind() == io::ErrorKind::NotFound {
        return Ok(());
    }
    // Make what is left writable, as in Go's module cache, and try once more.
    make_writable(p);
    let second = match fs::symlink_metadata(p) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => Err(e),
        Ok(m) if m.is_dir() && !platform::is_link(p, &m) => fs::remove_dir_all(p),
        Ok(m) => platform::remove_entry(p, &m),
    };
    match second {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err((first_left(p).unwrap_or_else(|| p.to_path_buf()), e)),
    }
}

/// Clears read-only flags below `p` without following links.
fn make_writable(p: &Path) {
    let mut stack = vec![p.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&cur) else {
            continue;
        };
        if platform::is_link(&cur, &meta) {
            continue;
        }
        platform::make_writable(&cur, &meta);
        if meta.is_dir()
            && let Ok(rd) = fs::read_dir(&cur)
        {
            stack.extend(rd.flatten().map(|e| e.path()));
        }
    }
}

/// A file that is left below `p`, to name in an error.
fn first_left(p: &Path) -> Option<PathBuf> {
    let mut stack = vec![p.to_path_buf()];
    let mut last_dir = None;
    while let Some(cur) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&cur) else {
            continue;
        };
        if meta.is_dir() && !platform::is_link(&cur, &meta) {
            last_dir = Some(cur.clone());
            if let Ok(rd) = fs::read_dir(&cur) {
                stack.extend(rd.flatten().map(|e| e.path()));
            }
        } else {
            return Some(cur);
        }
    }
    last_dir
}

/// How much of a target was freed, from what is left of it.
pub(crate) fn size_gone(path: &str, size: u64) -> u64 {
    let p = Path::new(path);
    let Ok(meta) = fs::symlink_metadata(p) else {
        return size;
    };
    let left = if meta.is_dir() && !platform::is_link(p, &meta) {
        let never = AtomicBool::new(false);
        crate::backend::explorer::summary(p, &never).0
    } else if meta.is_file() {
        meta.len()
    } else {
        0
    };
    size.saturating_sub(left)
}

#[cfg(test)]
pub(crate) mod test_util {
    //! Temporary folders and scans of them, for tests.
    use crate::backend::tree::ScanTree;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::SystemTime;

    /// A folder in the system's temporary folder, removed when dropped.
    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn new() -> Self {
            static N: AtomicUsize = AtomicUsize::new(0);
            let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "kds-test-{}-{nanos}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            let dir = PathBuf::from(super::clean_path(&dir.to_string_lossy()));
            TempDir(dir)
        }
        pub fn path(&self) -> &Path {
            &self.0
        }
        pub fn str(&self) -> String {
            self.0.to_string_lossy().into_owned()
        }
        pub fn join(&self, parts: &[&str]) -> String {
            let mut p = self.0.clone();
            for s in parts {
                p.push(s);
            }
            p.to_string_lossy().into_owned()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            // remove_dir_all removes links and junctions, never what they point at.
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    pub fn write_sized(p: &str, size: usize) {
        fs::create_dir_all(Path::new(p).parent().unwrap()).unwrap();
        fs::write(p, vec![0u8; size]).unwrap();
    }

    /// Sets a file's or folder's modification time.
    pub fn set_mtime(p: &str, t: SystemTime) {
        #[cfg(windows)]
        let f = {
            use std::os::windows::fs::OpenOptionsExt;
            // FILE_WRITE_ATTRIBUTES, and FILE_FLAG_BACKUP_SEMANTICS so folders open too.
            fs::OpenOptions::new().access_mode(0x100).custom_flags(0x0200_0000).open(p).unwrap()
        };
        #[cfg(not(windows))]
        let f = fs::File::open(p).unwrap();
        f.set_times(fs::FileTimes::new().set_modified(t).set_accessed(t)).unwrap();
    }

    /// Makes a junction on Windows, which needs no privilege, and a symlink elsewhere.
    pub fn make_dir_link(target: &str, link: &str) -> Result<(), String> {
        #[cfg(windows)]
        {
            let ok = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J", link, target])
                .output()
                .map_err(|e| e.to_string())?
                .status
                .success();
            if ok { Ok(()) } else { Err("mklink failed".into()) }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).map_err(|e| e.to_string())
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = (target, link);
            Err("no links here".into())
        }
    }

    /// Scans a folder into a tree, as the scanner does: links are not followed.
    pub fn scan(root: &str) -> ScanTree {
        let mut t = ScanTree::new_root(root.to_string(), root.to_string(), true);
        let mut stack = vec![(0usize, PathBuf::from(root))];
        while let Some((id, dir)) = stack.pop() {
            for e in fs::read_dir(&dir).unwrap().flatten() {
                let meta = fs::symlink_metadata(e.path()).unwrap();
                if meta.file_type().is_symlink() {
                    continue;
                }
                let name = e.file_name().to_string_lossy().into_owned();
                let full = e.path().to_string_lossy().into_owned();
                let size = if meta.is_dir() { 0 } else { meta.len() };
                let c = t.add_node(id, name, full, size, meta.is_dir(), false);
                if meta.is_dir() {
                    stack.push((c, e.path()));
                }
            }
        }
        t.finalize();
        t
    }

    /// Finds a node by its path below the scan root.
    pub fn node(t: &ScanTree, names: &[&str]) -> usize {
        let mut id = t.root;
        for n in names {
            id = t
                .children(id)
                .find(|&c| t.name(c) == *n && !t.deleted(c))
                .unwrap_or_else(|| panic!("{n} not found"));
        }
        id
    }

    /// The names a folder of the scan lists, sorted.
    pub fn names(t: &ScanTree, id: usize) -> Vec<String> {
        let mut v: Vec<String> = t
            .children(id)
            .filter(|&c| !t.deleted(c))
            .map(|c| t.name(c).to_string())
            .collect();
        v.sort();
        v
    }
}

#[cfg(test)]
mod tests {
    use super::test_util::*;
    use super::*;
    use crate::backend::cleanup_rules::system_skips;
    #[cfg(windows)]
    use crate::backend::cleanup_rules::docker_disk_path;
    use std::collections::HashMap;
    use std::time::SystemTime;

    /// Never runs anything: docker and other tools are not found, and every call is
    /// recorded.
    #[derive(Default)]
    struct FakeRunner {
        calls: Mutex<Vec<String>>,
        programs: Vec<&'static str>,
    }

    impl CommandRunner for FakeRunner {
        fn look_path(&self, program: &str) -> Option<String> {
            self.programs.contains(&program).then(|| program.to_string())
        }
        fn run(&self, program: &str, args: &[String], _: Duration, _: &AtomicBool) -> Result<CommandOutput, String> {
            self.calls.lock().unwrap().push(format!("{program} {}", args.join(" ")));
            Ok(CommandOutput { success: true, ..Default::default() })
        }
    }

    #[derive(Default)]
    struct FakeBin {
        emptied: Mutex<usize>,
        size: Option<(u64, u64)>,
    }

    impl RecycleBin for FakeBin {
        fn query(&self) -> Option<(u64, u64)> {
            self.size
        }
        fn empty(&self) -> Result<(), String> {
            *self.emptied.lock().unwrap() += 1;
            Ok(())
        }
    }

    /// A folder that stands in for a drive, with the user's folder inside it, keeping this
    /// machine's Docker, Recycle Bin and git out of the results.
    fn world() -> (TempDir, String, String, CleanupEnv) {
        let dir = TempDir::new();
        let root = dir.str();
        let home = dir.join(&["Users", "me"]);
        fs::create_dir_all(&home).unwrap();
        let top = root.clone();
        let env = CleanupEnv {
            home: Some(home.clone()),
            system_top: Arc::new(move |p| same_path(p, &top)),
            runner: Arc::new(FakeRunner::default()),
            recycle_bin: Arc::new(FakeBin::default()),
            worktree_busy: Some(Arc::new(|_, _| String::new())),
            trash: Arc::new(|p| remove_all(Path::new(p)).map_err(|(_, e)| e.to_string())),
            open_docker_app: Arc::new(|| false),
            docker_poll: Duration::from_millis(1),
            detach: false,
        };
        (dir, root, home, env)
    }

    fn find(tree: &ScanTree, env: &CleanupEnv) -> CleanupReport {
        let plan = plan_cleanup(tree, env).unwrap();
        finish_cleanup(plan, env, &AtomicBool::new(false)).unwrap()
    }

    fn named<'a>(r: &'a CleanupReport, name: &str) -> Option<&'a CleanItem> {
        r.items.iter().find(|i| i.title == name)
    }

    fn paths(it: &CleanItem) -> Vec<String> {
        let mut v: Vec<String> = it.paths.iter().map(|p| p.path.clone()).collect();
        v.sort();
        v
    }

    fn j(base: &str, parts: &[&str]) -> String {
        let mut p = PathBuf::from(base);
        for s in parts {
            p.push(s);
        }
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn path_helpers() {
        if cfg!(windows) {
            assert_eq!(clean_path(r"C:\a\.\b\..\c\"), r"C:\a\c");
            assert_eq!(clean_path("C:/x/y"), r"C:\x\y");
            assert_eq!(clean_path(r"C:\"), r"C:\");
            assert!(is_drive_root(r"C:\"));
            assert!(is_drive_root(r"\\host\share\"));
            assert!(!is_drive_root(r"C:\Users"));
            assert!(is_inside(r"c:\users\me\x", r"C:\Users"));
            assert!(same_path(r"C:\Users\", r"c:\users"));
            assert_eq!(dir_of(r"C:\a\b"), r"C:\a");
            assert_eq!(dir_of(r"C:\a"), r"C:\");
        } else {
            assert_eq!(clean_path("/a/./b/../c/"), "/a/c");
            assert!(is_drive_root("/"));
            assert!(!is_drive_root("/home"));
            assert_eq!(dir_of("/a/b"), "/a");
            assert_eq!(dir_of("/a"), "/");
        }
        let r = TempDir::new();
        assert!(is_inside(&r.join(&["x", "y"]), &r.str()));
        assert!(!is_inside(&r.str(), &r.str()));
        assert!(!is_inside(&format!("{}-other", r.str()), &r.str()));
        assert_eq!(count_text(1, "folder"), "1 folder");
        assert_eq!(count_text(3, "folder"), "3 folders");
    }

    #[test]
    fn cleanup_finds_clutter_in_the_scan() {
        let (_dir, root, home, mut env) = world();
        let h = |p: &[&str]| j(&home, p);
        let r = |p: &[&str]| j(&root, p);

        // JavaScript projects: only the outer node_modules is listed, in the user's folder and
        // in projects elsewhere on the drive.
        write_sized(&h(&["code", "web", "package.json"]), 10);
        write_sized(&h(&["code", "web", "node_modules", "react", "index.js"]), 1000);
        write_sized(&h(&["code", "web", "node_modules", "react", "node_modules", "x", "y.js"]), 500);
        write_sized(&r(&["projects", "api", "node_modules", "express", "index.js"]), 2000);
        // Programs' and other people's node_modules are left alone.
        write_sized(&r(&[system_skips()[0], "Editor", "resources", "node_modules", "a.js"]), 3000);
        write_sized(&r(&["Users", "other", "code", "node_modules", "a.js"]), 3000);
        write_sized(&h(&["AppData", "Local", "Programs", "Editor", "node_modules", "a.js"]), 3000);
        write_sized(&h(&[".vscode", "extensions", "ext", "node_modules", "a.js"]), 3000);
        // Rust: target counts only beside Cargo.toml.
        write_sized(&h(&["code", "rs", "Cargo.toml"]), 10);
        write_sized(&h(&["code", "rs", "target", "debug", "app"]), 4000);
        write_sized(&h(&["code", "notrust", "target", "keep.txt"]), 4000);
        // Python: a .venv needs pyvenv.cfg.
        write_sized(&h(&["code", "py", ".venv", "pyvenv.cfg"]), 10);
        write_sized(&h(&["code", "py", ".venv", "lib", "x.py"]), 600);
        write_sized(&h(&["code", "py2", "venv", "data.csv"]), 600);
        // Caches at fixed places.
        write_sized(&h(&["AppData", "Local", "npm-cache", "_cacache", "a"]), 700);
        write_sized(&h(&[".npm", "_cacache", "b"]), 300);
        write_sized(&h(&["AppData", "Local", "Google", "Chrome", "User Data", "Default", "Cache", "f"]), 900);
        write_sized(&h(&["AppData", "Local", "Google", "Chrome", "User Data", "Profile 1", "Cache", "f"]), 100);
        write_sized(&h(&["AppData", "Local", "Google", "Chrome", "User Data", "Default", "Bookmarks"]), 50);
        // Installers: only old ones.
        write_sized(&h(&["Downloads", "old-setup.exe"]), 1200);
        write_sized(&h(&["Downloads", "new-setup.msi"]), 1200);
        set_mtime(&h(&["Downloads", "old-setup.exe"]), SystemTime::now() - Duration::from_secs(60 * 24 * 3600));
        // Agent worktrees: one in use, one free, one whose repository forgot it.
        for name in ["busy", "free", "orphan"] {
            write_sized(&h(&[".t3", "worktrees", "app", name, ".git"]), 20);
            write_sized(&h(&[".t3", "worktrees", "app", name, "node_modules", "dep.js"]), 1500);
        }
        write_sized(&r(&["projects", "repo", ".claude", "worktrees", "feat", ".git"]), 20);
        write_sized(&r(&["projects", "repo", ".claude", "worktrees", "feat", "main.go"]), 400);
        env.worktree_busy = Some(Arc::new(|dir: &str, _: &AtomicBool| {
            match Path::new(dir).file_name().and_then(|n| n.to_str()) {
                Some("busy") => "with changes".to_string(),
                Some("orphan") => "orphaned".to_string(),
                _ => String::new(),
            }
        }));

        let tree = scan(&root);
        let st = find(&tree, &env);
        assert!(st.home_in, "the user's folder is in the scan");
        assert!(st.warnings.is_empty());

        let nm = named(&st, "node_modules folders").expect("node_modules");
        let mut want = vec![r(&["projects", "api", "node_modules"]), h(&["code", "web", "node_modules"])];
        want.sort();
        assert_eq!(paths(nm), want);
        assert_eq!(nm.size, 3500);
        assert!(nm.detail.starts_with("2 folders. "));
        assert_eq!(nm.id, "projects:node_modules folders");
        assert_eq!(paths(named(&st, "Rust build output").unwrap()), vec![h(&["code", "rs", "target"])]);
        assert_eq!(paths(named(&st, "Python virtual environments").unwrap()), vec![h(&["code", "py", ".venv"])]);
        let npm = named(&st, "npm cache").unwrap();
        assert_eq!((npm.size, npm.count), (1000, 2));
        let chrome = named(&st, "Chrome cache").unwrap();
        assert_eq!((chrome.size, chrome.count), (1000, 2));
        assert!(chrome.warning.is_some() && !chrome.is_recommended());
        assert_eq!(paths(named(&st, "Old installers").unwrap()), vec![h(&["Downloads", "old-setup.exe"])]);
        let t3 = named(&st, "T3 Code worktrees").unwrap();
        assert_eq!(paths(t3), vec![h(&[".t3", "worktrees", "app", "free"])]);
        assert!(t3.kept.as_deref().unwrap_or("").contains("1 with changes"), "{t3:?}");
        let orphans = named(&st, "Orphaned worktrees").unwrap();
        assert!(orphans.warning.is_some());
        assert_eq!(paths(orphans), vec![h(&[".t3", "worktrees", "app", "orphan"])]);
        assert_eq!(named(&st, "Claude Code worktrees").unwrap().count, 1);

        // Nothing is listed twice.
        let mut seen: HashMap<String, String> = HashMap::new();
        for it in &st.items {
            for p in &it.paths {
                for (q, other) in &seen {
                    assert!(
                        !(p.path == *q || is_inside(&p.path, q) || is_inside(q, &p.path)),
                        "{} ({}) overlaps {q} ({other})",
                        p.path,
                        it.title
                    );
                }
                seen.insert(p.path.clone(), it.title.clone());
            }
        }

        // Groups come in order with their totals, and items largest first within each.
        let order: Vec<CleanGroup> = st.groups.iter().map(|g| g.group).collect();
        let mut sorted = order.clone();
        sorted.sort();
        assert_eq!(order, sorted);
        for g in &st.groups {
            assert_eq!(g.size, st.items_in(g.group).map(|i| i.size).sum::<u64>());
        }
        // Recommended chooses everything without a warning.
        let mut st = st;
        st.select_recommended();
        assert!(st.items.iter().all(|i| i.selected == i.warning.is_none()));
        assert!(st.recommended_ids().contains(&"projects:node_modules folders".to_string()));
    }

    #[test]
    fn home_outside_the_scan_is_reported() {
        let (_dir, root, _home, mut env) = world();
        write_sized(&j(&root, &["p", "node_modules", "a.js"]), 10);
        env.home = Some(j(&root, &["elsewhere"]));
        let st = find(&scan(&root), &env);
        assert!(!st.home_in);
        assert_eq!(st.warnings, vec!["Your user folder was not scanned, so its caches are not listed.".to_string()]);
        assert!(named(&st, "node_modules folders").is_some());
    }

    #[test]
    fn cleanup_clears_and_the_scan_forgets_it() {
        let (_dir, root, home, env) = world();
        let h = |p: &[&str]| j(&home, p);
        write_sized(&h(&["code", "a", "node_modules", "zzqqdep.js"]), 1000);
        write_sized(&h(&["code", "a", "index.js"]), 10);
        write_sized(&h(&[".gradle", "caches", "c"]), 800);
        write_sized(&h(&["AppData", "Local", "Temp", "t1.tmp"]), 100);
        write_sized(&h(&["AppData", "Local", "Temp", "sub", "t2.tmp"]), 100);

        let mut tree = scan(&root);
        let code_a = node(&tree, &["Users", "me", "code", "a"]);
        let (before_size, before_files) = (tree.size(tree.root), tree.files(tree.root));
        let mut st = find(&tree, &env);
        let ids: Vec<String> = ["node_modules folders", "Temporary files"]
            .iter()
            .map(|n| named(&st, n).unwrap_or_else(|| panic!("no {n}")).id.clone())
            .collect();
        st.check_tree(&tree).unwrap();
        let sel = st.selection(&ids).unwrap();
        let progress = CleanupProgress::default();
        let out = run_cleanup_with(sel, &progress, &env);
        assert!(out.error.is_none() && out.errors.is_empty(), "{out:?}");
        assert_eq!(out.freed, 1200);
        assert_eq!(progress.snapshot(), (1200, 1200, 1200));
        assert!(progress.finished.load(Ordering::Relaxed));
        for gone in [h(&["code", "a", "node_modules"]), h(&["AppData", "Local", "Temp", "t1.tmp"]), h(&["AppData", "Local", "Temp", "sub"])] {
            assert!(!exists_no_follow(&gone), "{gone} is still there");
        }
        for kept in [h(&["code", "a", "index.js"]), h(&[".gradle", "caches", "c"]), h(&["AppData", "Local", "Temp"])] {
            assert!(exists_no_follow(&kept), "{kept} was removed");
        }
        st.apply_outcome(&out);
        assert!(named(&st, "node_modules folders").is_none());
        assert!(named(&st, "Gradle caches").is_some());

        // The scan's views no longer show what was cleared, and the folders above shrank.
        assert_eq!(apply_removed(&mut tree, &out.removed), 3);
        assert_eq!(names(&tree, code_a), vec!["index.js".to_string()]);
        assert!(names(&tree, node(&tree, &["Users", "me", "AppData", "Local", "Temp"])).is_empty());
        assert_eq!(before_size - tree.size(tree.root), 1200);
        assert_eq!(before_files - tree.files(tree.root), 3);
        // Looking again does not offer what is gone.
        let st = find(&tree, &env);
        assert!(named(&st, "node_modules folders").is_none());
    }

    #[test]
    fn delete_from_the_scan() {
        use crate::backend::delete::{DeleteProgress, delete_with, prepare_delete};
        let (_dir, root, home, mut env) = world();
        write_sized(&j(&home, &["big.iso"]), 5000);
        write_sized(&j(&home, &["keep.txt"]), 7);
        write_sized(&j(&home, &["old", "a.bin"]), 300);
        let mut tree = scan(&root);
        let me = node(&tree, &["Users", "me"]);
        let trashed = Arc::new(Mutex::new(Vec::<String>::new()));
        let t2 = trashed.clone();
        env.trash = Arc::new(move |p| {
            t2.lock().unwrap().push(p.to_string());
            remove_all(Path::new(p)).map_err(|(_, e)| e.to_string())
        });

        let big = node(&tree, &["Users", "me", "big.iso"]);
        let job = prepare_delete(&tree, &[big]).unwrap();
        let out = delete_with(&job, false, &DeleteProgress::default(), &env);
        assert!(out.errors.is_empty() && out.freed == 5000, "{out:?}");
        assert_eq!(*trashed.lock().unwrap(), vec![j(&home, &["big.iso"])]);
        apply_removed(&mut tree, &out.removed);

        let old = node(&tree, &["Users", "me", "old"]);
        let job = prepare_delete(&tree, &[old]).unwrap();
        let out = delete_with(&job, true, &DeleteProgress::default(), &env);
        assert!(out.errors.is_empty() && out.freed == 300, "{out:?}");
        assert!(!exists_no_follow(&j(&home, &["old"])));
        apply_removed(&mut tree, &out.removed);
        assert_eq!(names(&tree, me), vec!["keep.txt".to_string()]);

        // The scanned folder itself, and scans of a server, are refused.
        assert!(prepare_delete(&tree, &[tree.root]).is_err());
        assert!(check_removable(&tree, tree.root).is_err());
        let keep = node(&tree, &["Users", "me", "keep.txt"]);
        tree.is_local = false;
        assert_eq!(prepare_delete(&tree, &[keep]).unwrap_err(), REMOTE_REFUSED);
    }

    #[test]
    fn check_removable_stays_inside_scanned_folders() {
        let root = TempDir::new();
        let other = TempDir::new();
        write_sized(&root.join(&["p", "node_modules", "x"]), 1);
        write_sized(&other.join(&["precious", "x"]), 1);
        let roots = vec![root.str()];
        check_removable_path(&roots, &root.join(&["p", "node_modules"])).unwrap();
        let vol_root = {
            let s = root.str();
            let vl = volume_len(&s);
            format!("{}{SEP}", &s[..vl])
        };
        let other_name = other.path().file_name().unwrap().to_string_lossy().into_owned();
        let sneaky = format!("{}{SEP}p{SEP}..{SEP}..{SEP}{other_name}", root.str());
        for p in [root.str(), other.str(), other.join(&["precious"]), "relative".to_string(), vol_root, sneaky] {
            assert!(check_removable_path(&roots, &p).is_err(), "{p} was allowed");
        }
        assert!(check_removable_path(&roots, &root.join(&["p", "missing"])).is_err());
        // A folder reached through a link is refused, whatever it points at.
        let link = root.join(&["link"]);
        if make_dir_link(&other.join(&["precious"]), &link).is_err() {
            eprintln!("cannot make a link here");
            return;
        }
        let err = check_removable_path(&roots, &j(&link, &["x"])).unwrap_err();
        assert!(err.contains("reached through a link"), "{err}");
        assert!(exists_no_follow(&other.join(&["precious", "x"])));
    }

    #[test]
    fn cleanup_removes_folder_links_not_their_targets() {
        let root = TempDir::new();
        let other = TempDir::new();
        write_sized(&other.join(&["keep.txt"]), 5);
        let nm = root.join(&["p", "node_modules"]);
        write_sized(&j(&nm, &["a.js"]), 5);
        if make_dir_link(&other.str(), &j(&nm, &["linked"])).is_err() {
            eprintln!("cannot make a link here");
            return;
        }
        let t = CleanTarget::new(TargetKind::RemovePath, nm.clone(), 5);
        let (_, res) = clear_target(&[root.str()], &t, &CleanupEnv::system(), &AtomicBool::new(false));
        res.unwrap();
        assert!(!exists_no_follow(&nm));
        assert!(exists_no_follow(&other.join(&["keep.txt"])), "the link's target lost its files");
    }

    #[test]
    fn worktree_removed_with_git() {
        if look_path("git").is_none() {
            eprintln!("git is not installed");
            return;
        }
        let dir = TempDir::new();
        let root = dir.str();
        let repo = j(&root, &["repo"]);
        let git = |cwd: &str, args: &[&str]| {
            let out = Command::new("git")
                .args(["-C", cwd, "-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        write_sized(&j(&repo, &["a.txt"]), 3);
        git(&root, &["init", "-q", &repo]);
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "first"]);
        let wt = j(&root, &[".t3", "worktrees", "repo", "wt"]);
        git(&repo, &["worktree", "add", "-q", "-b", "feature", &wt]);

        // A worktree just made counts as recently used.
        let mut env = CleanupEnv::system();
        assert_eq!(env.worktree_busy(&wt, &AtomicBool::new(false)), "used recently");
        env.worktree_busy = Some(Arc::new(|_, _| String::new()));
        let t = CleanTarget::new(TargetKind::RemoveWorktree, wt.clone(), 3);
        let (_, res) = clear_target(&[root.clone()], &t, &env, &AtomicBool::new(false));
        res.unwrap();
        assert!(!exists_no_follow(&wt), "worktree folder is still there");
        // The branch stays, and git no longer lists the worktree.
        git(&repo, &["rev-parse", "--verify", "feature"]);
        let out = Command::new("git").args(["-C", &repo, "worktree", "list", "--porcelain"]).output().unwrap();
        let listed = String::from_utf8_lossy(&out.stdout);
        assert_eq!(listed.matches("worktree ").count(), 1, "{listed}");
        assert!(!exists_no_follow(&j(&repo, &[".git", "worktrees", "wt"])), "the repository's record is still there");

        // A locked worktree is left to git, which refuses it.
        let wt2 = j(&root, &[".t3", "worktrees", "repo", "wt2"]);
        git(&repo, &["worktree", "add", "-q", "-b", "other", &wt2]);
        git(&repo, &["worktree", "lock", &wt2]);
        let t = CleanTarget::new(TargetKind::RemoveWorktree, wt2.clone(), 3);
        let (_, res) = clear_target(&[root.clone()], &t, &env, &AtomicBool::new(false));
        assert!(res.is_err(), "a locked worktree was removed");
        assert!(exists_no_follow(&j(&wt2, &["a.txt"])), "the locked worktree lost its files");
    }

    #[test]
    fn clearing_moves_folders_aside() {
        let root = TempDir::new();
        let nm = root.join(&["p", "node_modules"]);
        write_sized(&j(&nm, &["pkg", "a.js"]), 5);
        let mut env = CleanupEnv::system();
        env.detach = true;
        let t = CleanTarget::new(TargetKind::RemovePath, nm.clone(), 5);
        let (freed, res) = clear_target(&[root.str()], &t, &env, &AtomicBool::new(false));
        res.unwrap();
        assert_eq!(freed, 5);
        assert!(!exists_no_follow(&nm));
        crate::backend::detach::wait();
        assert_eq!(fs::read_dir(root.join(&["p"])).unwrap().count(), 0, "the folder moved aside is still there");
    }

    #[test]
    fn orphaned_worktree() {
        let dir = TempDir::new();
        let gitfile = dir.join(&[".git"]);
        fs::write(&gitfile, format!("gitdir: {}\n", dir.join(&["gone", ".git", "worktrees", "x"]))).unwrap();
        let env = CleanupEnv::system();
        assert_eq!(env.worktree_busy(&dir.str(), &AtomicBool::new(false)), "used recently");
        let old = SystemTime::now() - Duration::from_secs(10 * 24 * 3600);
        set_mtime(&gitfile, old);
        set_mtime(&dir.str(), old);
        assert_eq!(env.worktree_busy(&dir.str(), &AtomicBool::new(false)), "orphaned");
    }

    #[test]
    fn docker_and_recycle_bin_use_the_injected_programs() {
        struct Docker(Mutex<Vec<String>>);
        impl CommandRunner for Docker {
            fn look_path(&self, p: &str) -> Option<String> {
                (p == "docker").then(|| "docker".into())
            }
            fn run(&self, _: &str, args: &[String], _: Duration, _: &AtomicBool) -> Result<CommandOutput, String> {
                self.0.lock().unwrap().push(args.join(" "));
                let stdout = if args[0] == "system" {
                    "Images\t1.5GB (40%)\nContainers\t0B\nLocal Volumes\t2GB\nBuild Cache\t512.3MB\n".into()
                } else {
                    String::new()
                };
                Ok(CommandOutput { success: true, stdout, ..Default::default() })
            }
        }
        let (_dir, root, _home, mut env) = world();
        let docker = Arc::new(Docker(Mutex::new(Vec::new())));
        let bin = Arc::new(FakeBin { size: Some((4096, 3)), ..Default::default() });
        env.runner = docker.clone();
        env.recycle_bin = bin.clone();
        let st = find(&scan(&root), &env);
        let images = named(&st, "Unused Docker images").unwrap();
        assert_eq!(images.size, 1_500_000_000);
        assert!(images.warning.is_some());
        assert_eq!(named(&st, "Docker build cache").unwrap().size, 512_300_000);
        let rb = named(&st, "Recycle Bin").unwrap();
        assert_eq!((rb.size, rb.detail.as_str()), (4096, "3 deleted items on all drives"));
        assert!(named(&st, "Local Volumes").is_none());

        let ids = vec![images.id.clone(), rb.id.clone()];
        let out = run_cleanup_with(st.selection(&ids).unwrap(), &CleanupProgress::default(), &env);
        assert!(out.errors.is_empty(), "{out:?}");
        assert_eq!(out.freed, 1_500_004_096);
        assert_eq!(*bin.emptied.lock().unwrap(), 1);
        assert!(docker.0.lock().unwrap().contains(&"image prune -af".to_string()));
    }

    /// A docker that has two stopped containers and an unused image.
    struct Containers(Mutex<Vec<String>>);
    impl CommandRunner for Containers {
        fn look_path(&self, p: &str) -> Option<String> {
            (p == "docker").then(|| "docker".into())
        }
        fn run(&self, _: &str, args: &[String], _: Duration, _: &AtomicBool) -> Result<CommandOutput, String> {
            self.0.lock().unwrap().push(args.join(" "));
            let stdout = match args[0].as_str() {
                "system" => "Images\t1.5GB (40%)\nContainers\t12kB\n".into(),
                "ps" => "abc123\tweb\tnginx:latest\t12kB (virtual 190MB)\ndef456\tjob\talpine\t0B (virtual 8MB)\nnot a line\n".into(),
                _ => String::new(),
            };
            Ok(CommandOutput { success: true, stdout, ..Default::default() })
        }
    }

    #[test]
    fn stopped_containers_are_offered_one_by_one_and_cleared_first() {
        let (_dir, root, _home, mut env) = world();
        let docker = Arc::new(Containers(Mutex::new(Vec::new())));
        env.runner = docker.clone();
        let mut st = find(&scan(&root), &env);
        let c = named(&st, "Stopped Docker containers").unwrap().clone();
        assert_eq!(c.id, DOCKER_CONTAINERS_ID);
        assert!(!c.is_recommended(), "removing a container loses what it saved, so it is not Recommended");
        assert_eq!(c.count, 2);
        assert_eq!(c.size, 12_000);
        assert_eq!(c.paths[0].path, "web (nginx:latest)");
        assert_eq!(c.paths[1].path, "job (alpine)");
        assert!(docker.0.lock().unwrap().iter().any(|a| a.starts_with("ps -a --size --filter status=exited")));

        st.select_recommended();
        assert!(!named(&st, "Stopped Docker containers").unwrap().selected);

        // Untick "web": only "job" is removed, and before the images are pruned.
        let images = named(&st, "Unused Docker images").unwrap().id.clone();
        let i = st.items.iter_mut().find(|i| i.id == DOCKER_CONTAINERS_ID).unwrap();
        i.toggle();
        i.toggle_target(0);
        assert!(i.partly_chosen());
        assert_eq!(i.chosen(), (1, 0));
        docker.0.lock().unwrap().clear();
        let sel = st.selection(&[images, DOCKER_CONTAINERS_ID.to_string()]).unwrap();
        assert_eq!(sel.items[0].id, DOCKER_CONTAINERS_ID);
        let out = run_cleanup_with(sel, &CleanupProgress::default(), &env);
        assert!(out.errors.is_empty(), "{out:?}");
        assert_eq!(*docker.0.lock().unwrap(), vec!["rm def456".to_string(), "image prune -af".to_string()]);

        st.apply_outcome(&out);
        let left = named(&st, "Stopped Docker containers").unwrap();
        assert_eq!(left.paths.iter().map(|p| p.path.as_str()).collect::<Vec<_>>(), vec!["web (nginx:latest)"]);
        assert!(!left.selected && !left.partly_chosen());
        assert!(named(&st, "Unused Docker images").is_none());
    }

    #[test]
    fn docker_that_does_not_answer_is_noted() {
        struct Down;
        impl CommandRunner for Down {
            fn look_path(&self, p: &str) -> Option<String> {
                (p == "docker").then(|| "docker".into())
            }
            fn run(&self, _: &str, _: &[String], _: Duration, _: &AtomicBool) -> Result<CommandOutput, String> {
                Ok(CommandOutput { success: false, stderr: "error during connect".into(), status: "exit status 1".into(), ..Default::default() })
            }
        }
        let (_dir, root, _home, mut env) = world();
        env.runner = Arc::new(Down);
        let st = find(&scan(&root), &env);
        assert!(st.items.iter().all(|i| !i.title.contains("Docker")));
        assert_eq!(st.docker_notes, vec![DOCKER_DOWN_NOTE.to_string()]);
        assert!(st.docker_down);
    }

    /// A docker that answers only after `docker desktop start`, or never when it has no
    /// `desktop` command (Docker Engine, or Docker Desktop before 4.37).
    struct Sleepy {
        up: AtomicBool,
        has_desktop: bool,
        calls: Mutex<Vec<String>>,
    }
    impl CommandRunner for Sleepy {
        fn look_path(&self, p: &str) -> Option<String> {
            (p == "docker").then(|| "docker".into())
        }
        fn run(&self, _: &str, args: &[String], _: Duration, _: &AtomicBool) -> Result<CommandOutput, String> {
            self.calls.lock().unwrap().push(args.join(" "));
            let fail = |m: &str| Ok(CommandOutput { success: false, stderr: m.into(), status: "exit status 1".into(), ..Default::default() });
            match args[0].as_str() {
                "desktop" if self.has_desktop => {
                    self.up.store(true, Ordering::Relaxed);
                    Ok(CommandOutput { success: true, ..Default::default() })
                }
                "desktop" => fail("docker: 'desktop' is not a docker command."),
                _ if !self.up.load(Ordering::Relaxed) => fail("error during connect"),
                "system" => Ok(CommandOutput { success: true, stdout: "Build Cache\t2GB\n".into(), ..Default::default() }),
                "ps" => Ok(CommandOutput { success: true, stdout: "abc123\tweb\tnginx\t1kB\n".into(), ..Default::default() }),
                _ => Ok(CommandOutput { success: true, ..Default::default() }),
            }
        }
    }

    #[test]
    fn docker_can_be_started_and_its_items_join_the_list() {
        let (_dir, root, home, mut env) = world();
        write_sized(&j(&home, &["a", "node_modules", "x"]), 10);
        let docker = Arc::new(Sleepy { up: AtomicBool::new(false), has_desktop: true, calls: Mutex::new(Vec::new()) });
        env.runner = docker.clone();
        let mut st = find(&scan(&root), &env);
        assert!(st.docker_down);
        st.select_recommended();
        let found = start_docker(&env, &AtomicBool::new(false)).unwrap();
        assert!(!found.down);
        assert!(docker.calls.lock().unwrap().iter().any(|c| c.starts_with("desktop start --timeout")));
        st.take_docker(found);
        assert!(!st.docker_down);
        assert!(st.docker_notes.iter().all(|n| n != DOCKER_DOWN_NOTE));
        assert_eq!(named(&st, "Docker build cache").unwrap().size, 2_000_000_000);
        assert!(named(&st, "Stopped Docker containers").is_some());
        assert!(named(&st, "node_modules folders").unwrap().selected, "what was chosen stays chosen");
        assert_eq!(st.groups.iter().map(|g| g.items).sum::<usize>(), st.items.len());
    }

    #[test]
    fn docker_without_a_desktop_command_is_opened_as_an_app_or_refused() {
        let (_dir, _root, _home, mut env) = world();
        env.runner = Arc::new(Sleepy { up: AtomicBool::new(false), has_desktop: false, calls: Mutex::new(Vec::new()) });
        let err = start_docker(&env, &AtomicBool::new(false)).unwrap_err();
        assert!(err.starts_with("Docker could not be started: docker: 'desktop' is not a docker command."), "{err}");

        // An older Docker Desktop opened as an app answers a moment later.
        let docker = Arc::new(Sleepy { up: AtomicBool::new(false), has_desktop: false, calls: Mutex::new(Vec::new()) });
        let d = docker.clone();
        env.runner = docker.clone();
        env.open_docker_app = Arc::new(move || {
            d.up.store(true, Ordering::Relaxed);
            true
        });
        let found = start_docker(&env, &AtomicBool::new(false)).unwrap();
        assert_eq!(found.items.len(), 2);

        // Stop ends the wait.
        env.runner = Arc::new(Sleepy { up: AtomicBool::new(false), has_desktop: false, calls: Mutex::new(Vec::new()) });
        env.open_docker_app = Arc::new(|| true);
        assert_eq!(start_docker(&env, &AtomicBool::new(true)).unwrap_err(), "Stopped.");
    }

    #[test]
    fn single_folders_can_be_left_out() {
        let (_dir, root, home, env) = world();
        write_sized(&j(&home, &["a", "node_modules", "x"]), 300);
        write_sized(&j(&home, &["b", "node_modules", "x"]), 200);
        write_sized(&j(&home, &["c", "node_modules", "x"]), 100);
        let tree = scan(&root);
        let mut st = find(&tree, &env);
        let id = "projects:node_modules folders".to_string();
        let item = st.items.iter_mut().find(|i| i.id == id).unwrap();
        // The targets are in the order of the listed paths, largest first.
        assert!(item.paths.iter().zip(&item.targets).all(|(p, t)| p.path == t.path));
        let b = item.paths.iter().position(|p| p.path.contains(&format!("b{SEP}node_modules"))).unwrap();

        // Ticking one path of an unchosen item chooses that path alone.
        item.toggle_target(b);
        assert!(item.selected && item.partly_chosen());
        assert_eq!(item.chosen().0, 1);
        // Unticking it again leaves nothing chosen.
        item.toggle_target(b);
        assert!(!item.selected && !item.partly_chosen());
        // The item's box: all, then untick b, then the box makes it whole again.
        item.toggle();
        item.toggle_target(b);
        assert_eq!(item.chosen().0, 2);
        item.toggle();
        assert!(item.selected && !item.partly_chosen());
        item.toggle_target(b);
        let (n, size) = st.selected_size();
        assert_eq!(n, 1);
        assert_eq!(size, st.items.iter().find(|i| i.id == id).unwrap().chosen().1);

        let sel = st.selection(std::slice::from_ref(&id)).unwrap();
        assert_eq!(sel.items[0].count, 2);
        assert_eq!(sel.total(), size);
        let out = run_cleanup_with(sel, &CleanupProgress::default(), &env);
        assert!(out.errors.is_empty(), "{out:?}");
        assert!(!exists_no_follow(&j(&home, &["a", "node_modules"])));
        assert!(exists_no_follow(&j(&home, &["b", "node_modules"])));
        assert!(!exists_no_follow(&j(&home, &["c", "node_modules"])));

        st.apply_outcome(&out);
        let left = st.items.iter().find(|i| i.id == id).unwrap();
        assert_eq!(left.count, 1);
        assert!(left.paths[0].path.contains(&format!("b{SEP}node_modules")));
        assert!(!left.selected);
        assert_eq!(left.freed, out.freed);

        // Recommended and None reset what was unticked.
        st.items.iter_mut().find(|i| i.id == id).unwrap().toggle_target(0);
        st.select_none();
        assert!(st.items.iter().all(|i| !i.selected && i.targets.iter().all(|t| !t.skip)));
    }

    #[cfg(windows)]
    #[test]
    fn docker_disk_is_found_from_its_settings() {
        let dir = TempDir::new();
        let appdata = dir.path().join("Roaming").to_string_lossy().to_string();
        let local = dir.path().join("Local").to_string_lossy().to_string();
        assert_eq!(
            docker_disk_path(Some(appdata.clone()), Some(local.clone())).unwrap(),
            format!("{local}\\Docker\\wsl\\disk\\docker_data.vhdx")
        );
        fs::create_dir_all(format!("{appdata}\\Docker")).unwrap();
        fs::write(format!("{appdata}\\Docker\\settings-store.json"), r#"{"AutoStart":false,"CustomWslDistroDir":"D:\\DockerData"}"#).unwrap();
        assert_eq!(docker_disk_path(Some(appdata), Some(local)).unwrap(), "D:\\DockerData\\disk\\docker_data.vhdx");
    }

    #[test]
    fn cancel_stops_before_the_next_target() {
        let (_dir, root, home, env) = world();
        write_sized(&j(&home, &["a", "node_modules", "x"]), 10);
        write_sized(&j(&home, &["b", "node_modules", "x"]), 10);
        let tree = scan(&root);
        let st = find(&tree, &env);
        let sel = st.selection(&["projects:node_modules folders".to_string()]).unwrap();
        let progress = CleanupProgress::default();
        progress.cancel();
        let out = run_cleanup_with(sel, &progress, &env);
        assert!(out.cancelled);
        assert_eq!(out.error.as_deref(), Some("Stopped. What was cleared before stopping is gone."));
        assert_eq!(out.freed, 0);
        assert!(exists_no_follow(&j(&home, &["a", "node_modules"])));
        assert_eq!(out.items[0].targets.len(), 2);
    }

    #[test]
    fn docker_disk_note_says_how_little_docker_holds() {
        use crate::backend::cleanup_rules::{disk_note_text, docker_used};
        let out = "Images\t0B\t0B\nContainers\t0B\t0B\nLocal Volumes\t0B\t0B\nBuild Cache\t512MB\t1.5GB\n";
        assert_eq!(docker_used(out), Some(1_500_000_000));
        assert_eq!(docker_used("Images\t1.5GB (40%)\n"), None, "an old docker without the size column");
        let file = 35 * (1u64 << 30);
        assert_eq!(
            disk_note_text("D:\\Docker\\disk\\docker_data.vhdx", file, Some(0)),
            "Docker keeps its data in D:\\Docker\\disk\\docker_data.vhdx, which takes 35.0 GiB, though Docker holds only 0 B in it. \
The file does not get smaller when Docker frees space inside it, so clearing Docker items gives the drive nothing back."
        );
        assert!(!disk_note_text("x", file, Some(file - 1000)).contains("holds only"));
        assert!(!disk_note_text("x", file, None).contains("holds only"));
    }

    #[test]
    fn docker_bytes_reads_sizes() {
        for (s, want) in [("1.25GB", 1_250_000_000u64), ("512.3MB (40%)", 512_300_000), ("0B", 0), ("10kB", 10_000), ("2TB", 2_000_000_000_000)] {
            assert_eq!(docker_bytes(s), Some(want), "{s}");
        }
        assert_eq!(docker_bytes("n/a"), None);
    }

    #[test]
    fn stopped_containers_batch_rm_and_attribute_partial_failures() {
        struct PartialDocker(Mutex<Vec<Vec<String>>>);
        impl CommandRunner for PartialDocker {
            fn look_path(&self, p: &str) -> Option<String> {
                (p == "docker").then(|| "docker".into())
            }
            fn run(&self, _: &str, args: &[String], _: Duration, _: &AtomicBool) -> Result<CommandOutput, String> {
                self.0.lock().unwrap().push(args.to_vec());
                match args[0].as_str() {
                    "system" => Ok(CommandOutput { success: true, stdout: "Containers\t30kB\n".into(), ..Default::default() }),
                    "ps" => Ok(CommandOutput {
                        success: true,
                        stdout: "aaa111\tc1\timg\t10kB\nbbb222\tc2\timg\t20kB\nccc333\tc3\timg\t5kB\n".into(),
                        ..Default::default()
                    }),
                    "rm" => Ok(CommandOutput {
                        success: false,
                        stdout: "aaa111\nccc333\n".into(),
                        stderr: "Error response from daemon: container bbb222 is running\n".into(),
                        status: "exit status 1".into(),
                    }),
                    _ => Ok(CommandOutput { success: true, ..Default::default() }),
                }
            }
        }
        let (_dir, root, _home, mut env) = world();
        let docker = Arc::new(PartialDocker(Mutex::new(Vec::new())));
        env.runner = docker.clone();
        let mut st = find(&scan(&root), &env);
        st.items.iter_mut().find(|i| i.id == DOCKER_CONTAINERS_ID).unwrap().toggle();
        docker.0.lock().unwrap().clear();
        let sel = st.selection(&[DOCKER_CONTAINERS_ID.to_string()]).unwrap();
        let out = run_cleanup_with(sel, &CleanupProgress::default(), &env);
        let calls = docker.0.lock().unwrap();
        assert_eq!(calls.len(), 1, "all 3 containers should be batched into one docker rm call: {calls:?}");
        assert_eq!(calls[0][0], "rm");
        assert_eq!(calls[0].len(), 4);
        assert_eq!(out.cleared, 2);
        assert_eq!(out.freed, 15_000);
        assert_eq!(out.errors.len(), 1);
        assert!(out.errors[0].contains("c2 (img)"));
        assert_eq!(out.items[0].targets.len(), 1);
        assert_eq!(out.items[0].targets[0].path, "c2 (img)");
    }
}
