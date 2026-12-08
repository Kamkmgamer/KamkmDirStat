//! Where a finished scan is kept, and how it is viewed and searched. Port of
//! `tree_store.go`, `tree_disk.go` (`releaseMemory`), `tree_edits.go`, `tree_search.go`
//! and the item lookup of `open.go`.
//!
//! A [`TreeStore`] is made from a finished [`ScanTree`] with [`TreeStore::from_tree`]. It
//! writes the folders to a cache file in `<UserCacheDir>/KamkmDirStat/scans` and builds a
//! search index, which is saved beside it. The caller then drops the `ScanTree`, so the
//! scan no longer costs a node and a path string per entry in memory: what stays is 8
//! bytes per folder for the record offsets, and the search index while it is in use.
//!
//! - Views read the few folder records they need ([`TreeStore::view`]).
//! - Deleted items are recorded in an overlay beside the cache file, which is never
//!   rewritten; views, the map and search leave them out at once and the folders above
//!   them shrink ([`TreeStore::remove`], [`TreeStore::forget_contents`]).
//! - The search index leaves memory after [`INDEX_IDLE`] without searches and is read back
//!   from its file in well under a second when the next search comes.
//! - Closing or dropping the store deletes both files. Files left by an earlier run that
//!   did not exit cleanly are removed after a week, when the next store is made.
//!
//! Folder ids are the store's own: the root is 0 and the other folders are numbered in
//! [`ScanTree`] node order ([`scan_folder_ids`] gives the mapping). Files have no id; they
//! are addressed by the folder holding them and their name, as in the Go app.
//!
//! Every method takes `&self` and is safe to call from several threads at once.

// The UI moves to this API in a later round; until then parts of it are only used by tests.
#![allow(dead_code)]

use crate::backend::dirview::{self, Crumb, View};
use crate::backend::search::{Builder, Index, Query, QueryResult, TypeStat, read_index};
#[allow(unused_imports)]
pub use crate::backend::tree_disk::{
    FOLDER_GONE, ITEM_GONE, remove_stale_scan_files, scan_cache_dir, scan_folder_ids, user_cache_dir,
};
use crate::backend::tree::ScanTree;
use crate::backend::tree_disk::{
    DiskTree, clamp_size, create_private, folders_in_order, new_cache_name, sorted_kids,
};
use crate::backend::tree_edits::TreeEdits;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock, Weak};
use std::time::{Duration, Instant};

/// How long an unused search index stays in memory once it is also on disk.
pub const INDEX_IDLE: Duration = Duration::from_secs(90);

/// The error for a store that was closed.
pub const NO_LONGER_AVAILABLE: &str =
    "These scan results are no longer available. Scan again to search them.";

/// An entry of the scan found by [`TreeStore::item`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StoreItem {
    pub name: String,
    /// The path on the scanned machine.
    pub path: String,
    pub dir: bool,
    pub size: i64,
    /// For an entry of a folder: the files it holds, at least 1. 0 for a folder looked up
    /// by its id.
    pub files: u64,
    /// Names from the scan root down to the item.
    pub trail: Vec<String>,
}

struct IndexState {
    idx: Option<Arc<Index>>,
    file: Option<PathBuf>,
    idle: Duration,
    deadline: Instant,
    timer: bool,
    closed: bool,
}

struct IndexSlot {
    state: Mutex<IndexState>,
    wake: Condvar,
}

/// A finished scan kept on disk. See the module documentation.
pub struct TreeStore {
    root_name: String,
    local: bool,
    dir: PathBuf,
    disk: RwLock<Option<DiskTree>>,
    edits: Mutex<TreeEdits>,
    index: Arc<IndexSlot>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl TreeStore {
    /// Moves a finished scan to a cache file in [`scan_cache_dir`] and builds its search
    /// index. The tree should be finalized; drop it afterwards to free its memory.
    pub fn from_tree(tree: &ScanTree) -> Result<TreeStore, String> {
        let dir = scan_cache_dir().map_err(|e| e.to_string())?;
        Self::from_tree_in(tree, &dir)
    }

    /// As [`TreeStore::from_tree`], with the cache files in `dir`.
    pub fn from_tree_in(tree: &ScanTree, dir: &Path) -> Result<TreeStore, String> {
        if tree.nodes.is_empty() {
            return Err(FOLDER_GONE.into());
        }
        crate::backend::tree_disk::make_private_dir(dir).map_err(|e| e.to_string())?;
        remove_stale_scan_files(dir);
        let ids = scan_folder_ids(tree);
        let mut disk = DiskTree::write(tree, &ids, dir).map_err(|e| e.to_string())?;
        let idx = build_index(tree, &ids);
        // The search index goes to its own file, so it too can leave memory when unused.
        let index_file = match write_index_file(&idx, dir) {
            Ok(p) => p,
            Err(e) => {
                disk.close();
                return Err(e.to_string());
            }
        };
        let store = TreeStore {
            root_name: tree.nodes[tree.root].name.clone(),
            local: tree.is_local,
            dir: dir.to_path_buf(),
            disk: RwLock::new(Some(disk)),
            edits: Mutex::new(TreeEdits::default()),
            index: Arc::new(IndexSlot {
                state: Mutex::new(IndexState {
                    idx: Some(Arc::new(idx)),
                    file: Some(index_file),
                    idle: INDEX_IDLE,
                    deadline: Instant::now(),
                    timer: false,
                    closed: false,
                }),
                wake: Condvar::new(),
            }),
        };
        {
            let mut st = lock(&store.index.state);
            touch(&store.index, &mut st);
        }
        Ok(store)
    }

    fn disk(&self) -> std::sync::RwLockReadGuard<'_, Option<DiskTree>> {
        self.disk.read().unwrap_or_else(|e| e.into_inner())
    }

    /// The name of the scan root: the scanned folder or drive, or "This PC" for several.
    pub fn root_name(&self) -> &str {
        &self.root_name
    }

    /// Whether this is a scan of this computer, whose files can be opened.
    pub fn is_local(&self) -> bool {
        self.local
    }

    /// The size and file count of the whole scan, less what was deleted since.
    pub fn totals(&self) -> (i64, u64) {
        let (size, files) = self.disk().as_ref().map_or((0, 0), |d| (d.size, d.files));
        let s = lock(&self.edits).shrink_of(0);
        ((size - s.size).max(0), files.saturating_sub(s.files))
    }

    /// The number of folders in the scan.
    pub fn folders(&self) -> usize {
        self.disk().as_ref().map_or(0, |d| d.folders())
    }

    /// One folder of the scan: its largest entries and a size-limited treemap of what is
    /// beneath it, without what was deleted since.
    pub fn view(&self, id: usize) -> Result<View, String> {
        let mut v = {
            let disk = self.disk();
            disk.as_ref().ok_or(FOLDER_GONE)?.view(id)?
        };
        lock(&self.edits).apply(&mut v);
        Ok(v)
    }

    /// The trail from the scan root down to folder `id`.
    pub fn trail(&self, id: usize) -> Result<Vec<Crumb>, String> {
        let disk = self.disk();
        let d = disk.as_ref().ok_or(FOLDER_GONE)?;
        let n = d.read(id, false)?;
        d.trail(id, &n)
    }

    /// Folder `id` and the folders above it, nearest first.
    pub fn ancestors(&self, id: usize) -> Vec<usize> {
        self.disk().as_ref().map_or_else(Vec::new, |d| d.ancestors(id as i64))
    }

    /// The path of folder `id` on the scanned machine.
    pub fn path(&self, id: usize) -> Result<String, String> {
        let names: Vec<String> = self.trail(id)?.into_iter().map(|c| c.name).collect();
        Ok(self.join_path(&names))
    }

    /// Finds folder `dir` (when `name` is empty) or the entry called `name` in it.
    pub fn item(&self, dir: usize, name: &str) -> Result<StoreItem, String> {
        if name == "."
            || name == ".."
            || name.contains(['/', '\0'])
            || (self.local && cfg!(windows) && name.contains('\\'))
        {
            return Err(ITEM_GONE.into());
        }
        if !name.is_empty() && self.is_forgotten(dir, name) {
            return Err(ITEM_GONE.into());
        }
        let disk = self.disk();
        let d = disk.as_ref().ok_or(ITEM_GONE)?;
        let n = d.read(dir, !name.is_empty())?;
        let trail = d.trail(dir, &n)?;
        drop(disk);
        let mut it = StoreItem {
            name: String::new(),
            path: String::new(),
            dir: true,
            size: n.entry.size,
            files: 0,
            trail: trail.into_iter().map(|c| c.name).collect(),
        };
        if !name.is_empty() {
            let k = n.kids.iter().find(|e| e.name == name).ok_or(ITEM_GONE)?;
            it.dir = k.directory;
            it.size = k.size;
            it.files = k.files.max(1);
            it.trail.push(name.to_string());
        }
        it.name = it.trail.last().cloned().unwrap_or_default();
        it.path = self.join_path(&it.trail);
        Ok(it)
    }

    /// Searches the scan. Setting `cancel` stops the search. Deleted items are left out.
    pub fn search(&self, q: &Query, cancel: Option<&AtomicBool>) -> Result<QueryResult, String> {
        let idx = self.search_index()?;
        let mut res = idx.search(q, cancel, &|names| self.join_path(names))?;
        let local = self.local;
        lock(&self.edits).filter_hits(
            &mut res,
            |dir, name| self.join_path(&[dir.to_string(), name.to_string()]),
            |a, b| same_path(a, b, local),
            |p, parent| is_inside(p, parent, local),
        );
        Ok(res)
    }

    /// The extensions of the scan's files, largest total first, at most `limit` (0 for
    /// all; the window asks for [`crate::backend::search::TYPE_LIMIT`]).
    pub fn types(&self, limit: usize) -> Result<Vec<TypeStat>, String> {
        Ok(self.search_index()?.types(limit))
    }

    /// Records that `name`, in folder `dir`, was deleted, with the path, size and file
    /// count it had. Views and searches leave it out from now on.
    pub fn forget(&self, dir: usize, name: &str, path: &str, size: i64, files: u64) {
        let ids = self.ancestors(dir);
        lock(&self.edits).forget(dir, &ids, name, path, size, files);
    }

    /// Looks up `name` in folder `dir` and records that it was deleted. Returns what was
    /// removed, or an error when it is not in the scan (or was removed already).
    pub fn remove(&self, dir: usize, name: &str) -> Result<StoreItem, String> {
        if name.is_empty() {
            return Err(ITEM_GONE.into());
        }
        let it = self.item(dir, name)?;
        self.forget(dir, name, &it.path, it.size, it.files);
        Ok(it)
    }

    /// Records that folder `id` was deleted. The root cannot be removed.
    pub fn remove_folder(&self, id: usize) -> Result<StoreItem, String> {
        let (parent, name) = {
            let disk = self.disk();
            let n = disk.as_ref().ok_or(ITEM_GONE)?.read(id, false)?;
            (n.parent, n.entry.name)
        };
        if parent < 0 {
            return Err(ITEM_GONE.into());
        }
        self.remove(parent as usize, &name)
    }

    /// Records that what was inside folder `id` was deleted, freeing `size` bytes and
    /// `files` files; the folder itself stays.
    pub fn forget_contents(&self, id: usize, size: i64, files: u64) -> Result<(), String> {
        let path = self.path(id)?;
        let ids = self.ancestors(id);
        lock(&self.edits).forget_contents(id, &ids, &path, size, files);
        Ok(())
    }

    /// Whether `name` in folder `dir` was deleted, or everything in `dir` was.
    pub fn is_forgotten(&self, dir: usize, name: &str) -> bool {
        lock(&self.edits).is_forgotten(dir, name)
    }

    /// Releases the cache file, the search index and its file. Later calls fail with
    /// [`FOLDER_GONE`] or [`NO_LONGER_AVAILABLE`]. Dropping the store does the same.
    pub fn close(&self) {
        if let Some(mut d) = self.disk.write().unwrap_or_else(|e| e.into_inner()).take() {
            d.close();
        }
        let file = {
            let mut st = lock(&self.index.state);
            st.closed = true;
            st.idx = None;
            st.file.take()
        };
        self.index.wake.notify_all();
        if let Some(f) = file {
            let _ = fs::remove_file(f);
        }
    }

    /// Changes how long an unused search index stays in memory (default [`INDEX_IDLE`]).
    pub fn set_index_idle(&self, idle: Duration) {
        let mut st = lock(&self.index.state);
        st.idle = idle;
        if st.idx.is_some() {
            touch(&self.index, &mut st);
        }
        self.index.wake.notify_all();
    }

    /// Whether the search index is in memory now.
    pub fn index_in_memory(&self) -> bool {
        lock(&self.index.state).idx.is_some()
    }

    /// The cache file holding the folders, while the store is open.
    pub fn cache_file(&self) -> Option<PathBuf> {
        self.disk().as_ref().map(|d| d.path.clone())
    }

    /// The file holding the search index, while the store is open.
    pub fn index_file(&self) -> Option<PathBuf> {
        lock(&self.index.state).file.clone()
    }

    /// The store's index, reading it back from its file (or rebuilding it from the cache
    /// file) when it left memory.
    fn search_index(&self) -> Result<Arc<Index>, String> {
        {
            let mut st = lock(&self.index.state);
            if st.closed {
                return Err(NO_LONGER_AVAILABLE.into());
            }
            if let Some(idx) = st.idx.clone() {
                touch(&self.index, &mut st);
                return Ok(idx);
            }
            if let Some(file) = st.file.clone() {
                if let Ok(idx) = File::open(&file).map_err(|e| e.to_string()).and_then(|f| read_index(BufReader::new(f))) {
                    let idx = Arc::new(idx);
                    st.idx = Some(idx.clone());
                    touch(&self.index, &mut st);
                    return Ok(idx);
                }
            }
        }
        // The file is gone or damaged: index the cache file again.
        let idx = {
            let disk = self.disk();
            let d = disk.as_ref().ok_or(NO_LONGER_AVAILABLE)?;
            Arc::new(build_index_from_disk(d)?)
        };
        let new_file = write_index_file(&idx, &self.dir).ok();
        let mut st = lock(&self.index.state);
        if st.closed {
            drop(st);
            if let Some(f) = new_file {
                let _ = fs::remove_file(f);
            }
            return Err(NO_LONGER_AVAILABLE.into());
        }
        if let Some(f) = new_file {
            if let Some(old) = st.file.replace(f) {
                let _ = fs::remove_file(old);
            }
        }
        let idx = st.idx.get_or_insert(idx).clone();
        touch(&self.index, &mut st);
        Ok(idx)
    }

    /// Turns a trail of names from the scan root into a path on the scanned machine.
    pub fn join_path(&self, names: &[String]) -> String {
        join_path(names, self.local)
    }
}

impl Drop for TreeStore {
    fn drop(&mut self) {
        self.close();
    }
}

/// Restarts the idle timer. The caller holds the slot's lock.
fn touch(slot: &Arc<IndexSlot>, st: &mut IndexState) {
    if st.file.is_none() || st.closed {
        return; // nowhere to read it back from, so keep it
    }
    st.deadline = Instant::now() + st.idle;
    if st.timer {
        return;
    }
    let weak = Arc::downgrade(slot);
    st.timer = std::thread::Builder::new()
        .name("kds-index-idle".into())
        .spawn(move || idle_timer(weak))
        .is_ok();
}

fn idle_timer(weak: Weak<IndexSlot>) {
    let Some(slot) = weak.upgrade() else {
        return;
    };
    let mut st = lock(&slot.state);
    loop {
        if st.closed || st.idx.is_none() || st.file.is_none() {
            st.timer = false;
            return;
        }
        let now = Instant::now();
        if now >= st.deadline {
            st.idx = None; // freed once no search holds it
            st.timer = false;
            return;
        }
        let wait = st.deadline - now;
        st = slot.wake.wait_timeout(st, wait).unwrap_or_else(|e| e.into_inner()).0;
    }
}

/// Indexes every entry of a scan, with the store's folder ids.
fn build_index(tree: &ScanTree, ids: &[u32]) -> Index {
    let folders = folders_in_order(ids);
    let mut b = Builder::new(tree.nodes.len(), tree.nodes.len() * 16);
    let root = &tree.nodes[tree.root];
    b.add(&root.name, -1, clamp_size(root.size), true, 0);
    for (fid, &node) in folders.iter().enumerate() {
        for c in sorted_kids(tree, node) {
            let n = &tree.nodes[c];
            let id = if n.is_dir { ids[c] as usize } else { 0 };
            b.add(&n.name, fid as i64, clamp_size(n.size), n.is_dir, id);
        }
    }
    b.finish()
}

/// Indexes every entry of a cache file.
fn build_index_from_disk(d: &DiskTree) -> Result<Index, String> {
    let n = d.folders();
    let mut b = Builder::new(n * 8, n * 8 * 16);
    for id in 0..n {
        let dd = d.read(id, true)?;
        if id == 0 {
            b.add(&dd.entry.name, -1, dd.entry.size, true, 0);
        }
        for k in &dd.kids {
            b.add(&k.name, id as i64, k.size, k.directory, if k.directory { k.id } else { 0 });
        }
    }
    Ok(b.finish())
}

fn write_index_file(idx: &Index, dir: &Path) -> std::io::Result<PathBuf> {
    let p = dir.join(new_cache_name("idx"));
    let f = create_private(&p, false)?;
    let res = (|| {
        let mut w = BufWriter::new(&f);
        idx.save(&mut w)?;
        w.flush()
    })();
    drop(f);
    match res {
        Ok(()) => Ok(p),
        Err(e) => {
            let _ = fs::remove_file(&p);
            Err(e)
        }
    }
}

// ---------------------------------------------------------------------------------------
// Paths

/// Go's `path.Join`: joins with '/' and cleans the result.
pub fn posix_join(names: &[String]) -> String {
    let joined = names.iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join("/");
    if joined.is_empty() {
        return String::new();
    }
    posix_clean(&joined)
}

/// Go's `path.Clean`.
fn posix_clean(p: &str) -> String {
    let rooted = p.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    for part in p.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|l| *l != "..") {
                    out.pop();
                } else if !rooted {
                    out.push("..");
                }
            }
            s => out.push(s),
        }
    }
    let body = out.join("/");
    match (rooted, body.is_empty()) {
        (true, _) => format!("/{body}"),
        (false, true) => ".".into(),
        (false, false) => body,
    }
}

/// Turns a trail of names from the scan root into a path: with the host's rules for a
/// scan of this computer, with '/' for a server.
pub fn join_path(names: &[String], local: bool) -> String {
    if !local {
        return posix_join(names);
    }
    // Several drives sit under one "This PC" folder whose name is not a path.
    let names = if names.len() > 1 && !Path::new(&names[0]).is_absolute() { &names[1..] } else { names };
    let mut p = PathBuf::new();
    for n in names {
        p.push(n);
    }
    p.to_string_lossy().into_owned()
}

fn is_sep(c: char, local: bool) -> bool {
    c == '/' || (local && cfg!(windows) && c == '\\')
}

fn trim_sep(p: &str, local: bool) -> &str {
    let t = p.trim_end_matches(|c| is_sep(c, local));
    // Keep the separator of a root such as "/" or "C:\".
    if t.is_empty() || (t.len() == 2 && t.ends_with(':')) { &p[..p.len().min(t.len() + 1)] } else { t }
}

fn fold(s: &str) -> String {
    crate::backend::search::go_lower(s)
}

/// Whether two paths name the same item: without regard to case except on Linux, as Go's
/// `samePath`.
fn same_path(a: &str, b: &str, local: bool) -> bool {
    let (a, b) = (trim_sep(a, local), trim_sep(b, local));
    if !local || cfg!(target_os = "linux") { a == b } else { fold(a) == fold(b) }
}

/// Whether `p` lies inside `parent` (and is not `parent` itself).
fn is_inside(p: &str, parent: &str, local: bool) -> bool {
    let (p, parent) = (trim_sep(p, local), trim_sep(parent, local));
    if p.len() <= parent.len() {
        return false;
    }
    let (Some(head), Some(tail)) = (p.get(..parent.len()), p.get(parent.len()..)) else {
        return false;
    };
    let same = if local && cfg!(windows) { fold(head) == fold(parent) } else { head == parent };
    same && (parent.ends_with(|c| is_sep(c, local)) || tail.starts_with(|c| is_sep(c, local)))
}

// ---------------------------------------------------------------------------------------
// Views of a scan still in memory

struct MemSource<'a> {
    t: &'a ScanTree,
    ids: &'a [u32],
}

impl dirview::Source for MemSource<'_> {
    type Node = usize;
    fn item<'a>(&'a self, &n: &'a usize) -> dirview::Item<'a> {
        let node = &self.t.nodes[n];
        dirview::Item {
            name: &node.name,
            size: clamp_size(node.size),
            files: node.files as u64,
            directory: node.is_dir,
            id: if node.is_dir { self.ids[n] as usize } else { 0 },
            incomplete: node.incomplete,
        }
    }
    fn children(&self, &n: &usize) -> Result<Vec<usize>, String> {
        Ok(sorted_kids(self.t, n))
    }
}

/// The view of a folder of a scan still in memory, in the same shape and with the same
/// folder ids as [`TreeStore::view`]. `ids` comes from [`scan_folder_ids`] and `node` is
/// the folder's [`ScanTree`] node id.
pub fn scan_view(tree: &ScanTree, ids: &[u32], node: usize) -> Result<View, String> {
    if node >= tree.nodes.len() || !tree.nodes[node].is_dir || ids.get(node).is_none_or(|&v| v == u32::MAX) {
        return Err(FOLDER_GONE.into());
    }
    let mut trail = Vec::new();
    let mut cur = Some(node);
    while let Some(i) = cur {
        trail.push(Crumb { id: ids[i] as usize, name: tree.nodes[i].name.clone() });
        cur = if i == tree.root { None } else { tree.nodes[i].parent };
    }
    trail.reverse();
    dirview::build(&MemSource { t: tree, ids }, trail, &node, sorted_kids(tree, node))
}

#[cfg(test)]
mod tests;
