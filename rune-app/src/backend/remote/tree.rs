//! [`RemoteTree`]: the results of one server scan, used by the UI the same way as a local
//! [`TreeStore`] (Go's `Tree` with its `memStore`, `diskTree` and `remoteReport` stores).

use super::download::download_remote;
use super::report::RemoteReport;
use crate::backend::dirview::{Crumb, View};
use crate::backend::open::{ConfirmKind, FileKind, OpenAction, OpenStatus, file_kind};
use crate::backend::search::{Query, QueryResult, TypeStat};
use crate::backend::tree::ScanTree;
use crate::backend::tree_disk::{FOLDER_GONE, ITEM_GONE};
use crate::backend::tree_store::{NO_LONGER_AVAILABLE, StoreItem, TreeStore, posix_join, scan_view};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

/// A scan still being filled, with Go's running totals: every file adds its size to the
/// folders above it at once, so partial views are right while the scan runs. Folder ids are
/// handed out in node order, root 0, the same ids the [`TreeStore`] it moves to uses.
pub(crate) struct Live {
    pub tree: ScanTree,
    /// Node index to folder id (`u32::MAX` for files).
    pub ids: Vec<u32>,
    /// Folder id to node index.
    pub folders: Vec<usize>,
}

impl Live {
    pub(crate) fn new(root_path: &str) -> Live {
        Live {
            tree: ScanTree::new_root(root_path.to_string(), String::new(), false),
            ids: vec![0],
            folders: vec![0],
        }
    }

    /// Adds an entry under `parent` (a node index) and returns its node index. Files count
    /// towards every folder above them at once.
    pub(crate) fn add_child(&mut self, parent: usize, name: String, dir: bool, size: u64) -> usize {
        let n = self.add_child_deferred(parent, name, dir, size);
        if !dir {
            self.propagate_delta(parent, size, 1);
        }
        n
    }

    /// Adds an entry under `parent` without propagating `size`/`files` to ancestors yet.
    /// Call [`Live::propagate_delta`] after batching children of the same parent.
    pub(crate) fn add_child_deferred(&mut self, parent: usize, name: String, dir: bool, size: u64) -> usize {
        let n = self.tree.add_node(parent, name, String::new(), if dir { 0 } else { size }, dir, false);
        if dir {
            self.ids.push(self.folders.len() as u32);
            self.folders.push(n);
        } else {
            self.ids.push(u32::MAX);
        }
        n
    }

    /// Adds a directory's own inode blocks to `dir` without propagating to ancestors yet.
    pub(crate) fn add_own_size_deferred(&mut self, dir: usize, size: u64) {
        self.tree.add_size(dir, size);
    }

    /// Propagates accumulated `size` and `files` deltas from `start` up through all ancestors.
    pub(crate) fn propagate_delta(&mut self, start: usize, size_delta: u64, files_delta: usize) {
        if size_delta == 0 && files_delta == 0 {
            return;
        }
        let mut p = Some(start);
        while let Some(i) = p {
            self.tree.add_size_files(i, size_delta, files_delta);
            p = self.tree.parent(i);
        }
    }

    /// Counts the space a folder entry itself occupies, as du does.
    pub(crate) fn add_own_size(&mut self, dir: usize, size: u64) {
        self.propagate_delta(dir, size, 0);
    }

    /// Builds the full remote path of node `node` by walking its ancestors.
    pub(crate) fn node_path(&self, node: usize) -> String {
        let mut cur = Some(node);
        let mut parts: Vec<&str> = Vec::new();
        while let Some(i) = cur {
            if i >= self.tree.len() {
                break;
            }
            parts.push(self.tree.name(i));
            cur = self.tree.parent(i);
        }
        parts.reverse();
        let mut out = String::new();
        for (idx, part) in parts.iter().enumerate() {
            if idx == 0 {
                out.push_str(part);
            } else {
                if !out.ends_with('/') {
                    out.push('/');
                }
                out.push_str(part);
            }
        }
        out
    }

    /// Resolves a relative path from root by walking existing directory children,
    /// returning the deepest scanned folder at or above `rel`.
    pub(crate) fn nearest(&self, rel: &str) -> usize {
        if rel.is_empty() {
            return 0;
        }
        let mut cur = 0usize;
        for part in rel.split('/') {
            if part.is_empty() {
                continue;
            }
            let found = self
                .tree
                .children(cur)
                .find(|&c| self.tree.is_dir(c) && self.tree.name(c) == part);
            match found {
                Some(next) => cur = next,
                None => break,
            }
        }
        cur
    }

    /// Marks a folder and those above it incomplete.
    pub(crate) fn mark_incomplete(&mut self, node: usize) {
        let mut p = Some(node);
        while let Some(i) = p {
            if self.tree.incomplete(i) {
                break;
            }
            self.tree.set_incomplete(i, true);
            p = self.tree.parent(i);
        }
    }

    fn node_of(&self, id: usize) -> Result<usize, String> {
        self.folders.get(id).copied().ok_or_else(|| FOLDER_GONE.to_string())
    }

    fn trail(&self, id: usize) -> Result<Vec<Crumb>, String> {
        let mut cur = Some(self.node_of(id)?);
        let mut trail = Vec::new();
        while let Some(i) = cur {
            trail.push(Crumb { id: self.ids[i] as usize, name: self.tree.name(i).to_string() });
            cur = self.tree.parent(i);
        }
        trail.reverse();
        Ok(trail)
    }

    fn item(&self, id: usize, name: &str) -> Result<StoreItem, String> {
        let node = self.folders.get(id).copied().ok_or(ITEM_GONE)?;
        let mut it = StoreItem {
            name: String::new(),
            path: String::new(),
            dir: true,
            size: self.tree.size(node).min(i64::MAX as u64) as i64,
            files: 0,
            trail: self.trail(id)?.into_iter().map(|c| c.name).collect(),
        };
        if !name.is_empty() {
            let k = self
                .tree
                .children(node)
                .find(|&c| self.tree.name(c) == name)
                .ok_or(ITEM_GONE)?;
            it.dir = self.tree.is_dir(k);
            it.size = self.tree.size(k).min(i64::MAX as u64) as i64;
            it.files = (self.tree.files(k) as u64).max(1);
            it.trail.push(name.to_string());
        }
        it.name = it.trail.last().cloned().unwrap_or_default();
        it.path = posix_join(&it.trail);
        Ok(it)
    }

    /// The tree with children sorted largest first and full paths available via `path_of`,
    /// for the older UI that reads a [`ScanTree`] directly. Sizes are kept as counted (du
    /// semantics); `ScanTree::finalize` would drop the folders' own sizes.
    pub(crate) fn into_sorted_tree(mut self) -> ScanTree {
        let root_path = self.tree.name(0).to_string();
        self.tree.set_custom_path(0, root_path);
        self.tree.sort_children();
        self.tree
    }
}

enum State {
    Live(Live),
    Store(Arc<TreeStore>),
    Report { report: Arc<RemoteReport>, size: i64, files: u64, incomplete: bool },
    Closed,
}

/// Where a [`RemoteTree`]'s results are now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResultsKind {
    /// In memory while a `shell` or `sftp` scan runs (or if the cache file could not be
    /// written).
    Live,
    /// In a cache file on this computer: a finished `shell` or `sftp` scan.
    Store,
    /// Kept on the server by the Python report or the native helper.
    Report,
    /// Closed or cleared.
    Closed,
}

/// The results of one server scan. Every method takes `&self` and may be called from any
/// thread while the scan runs. Folder ids are stable from the first partial view to the
/// finished results. Paths use '/'.
pub struct RemoteTree {
    root_path: String,
    state: RwLock<State>,
    /// The scan filling the tree has ended.
    finished: AtomicBool,
}

impl RemoteTree {
    /// An empty tree for a scan of `root_path` (cleaned, absolute).
    pub fn new(root_path: &str) -> Arc<RemoteTree> {
        Arc::new(RemoteTree { root_path: root_path.to_string(), state: RwLock::new(State::Live(Live::new(root_path))), finished: AtomicBool::new(false) })
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, State> {
        self.state.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, State> {
        self.state.write().unwrap_or_else(|e| e.into_inner())
    }

    /// The scanned folder on the server.
    pub fn root_path(&self) -> &str {
        &self.root_path
    }

    /// Where the results are kept now.
    pub fn kind(&self) -> ResultsKind {
        match &*self.read() {
            State::Live(_) => ResultsKind::Live,
            State::Store(_) => ResultsKind::Store,
            State::Report { .. } => ResultsKind::Report,
            State::Closed => ResultsKind::Closed,
        }
    }

    /// Runs `f` on the tree being filled; None once it moved elsewhere or was closed.
    pub(crate) fn with_live<R>(&self, f: impl FnOnce(&mut Live) -> R) -> Option<R> {
        match &mut *self.write() {
            State::Live(l) => Some(f(l)),
            _ => None,
        }
    }

    /// Reads the tree being filled.
    pub(crate) fn read_live<R>(&self, f: impl FnOnce(&Live) -> R) -> Option<R> {
        match &*self.read() {
            State::Live(l) => Some(f(l)),
            _ => None,
        }
    }

    /// Publishes a finished server report in place of the (empty) live tree.
    pub(crate) fn set_report(&self, report: Arc<RemoteReport>, size: i64, files: u64, incomplete: bool) {
        let mut st = self.write();
        if matches!(*st, State::Closed) {
            drop(st);
            report.close();
            return;
        }
        *st = State::Report { report, size, files, incomplete };
    }

    /// Marks the whole scan incomplete (it stopped early).
    pub(crate) fn mark_root_incomplete(&self) {
        match &mut *self.write() {
            State::Live(l) => l.mark_incomplete(0),
            State::Report { incomplete, .. } => *incomplete = true,
            _ => {}
        }
    }

    /// Moves a finished live tree to a cache file (Go's `releaseMemory`). Views keep working
    /// meanwhile. Returns whether the results are now on disk; on failure they stay in memory.
    pub fn release_memory(&self) -> Result<bool, String> {
        let store = {
            let st = self.read();
            match &*st {
                State::Live(l) => TreeStore::from_tree(&l.tree)?,
                State::Store(_) => return Ok(true),
                _ => return Ok(false),
            }
        };
        let mut st = self.write();
        if !matches!(*st, State::Live(_)) {
            drop(st);
            store.close();
            return Ok(false);
        }
        *st = State::Store(Arc::new(store));
        Ok(true)
    }

    /// Takes the live tree out for the older UI (see [`Live::into_sorted_tree`]).
    pub(crate) fn take_live(&self) -> Option<Live> {
        let mut st = self.write();
        match std::mem::replace(&mut *st, State::Closed) {
            State::Live(l) => Some(l),
            other => {
                *st = other;
                None
            }
        }
    }

    /// The server report holding the results, if they are kept on the server.
    pub fn report(&self) -> Option<Arc<RemoteReport>> {
        match &*self.read() {
            State::Report { report, .. } => Some(report.clone()),
            _ => None,
        }
    }

    /// One folder of the scan: its largest entries and a size-limited treemap.
    pub fn view(&self, id: usize) -> Result<View, String> {
        let report = match &*self.read() {
            State::Live(l) => return scan_view(&l.tree, &l.ids, l.node_of(id)?),
            State::Store(s) => return s.view(id),
            State::Report { report, .. } => report.clone(),
            State::Closed => return Err(NO_LONGER_AVAILABLE.into()),
        };
        report.view(id)
    }

    /// The trail from the scan root down to folder `id`.
    pub fn trail(&self, id: usize) -> Result<Vec<Crumb>, String> {
        let report = match &*self.read() {
            State::Live(l) => return l.trail(id),
            State::Store(s) => return s.trail(id),
            State::Report { report, .. } => report.clone(),
            State::Closed => return Err(NO_LONGER_AVAILABLE.into()),
        };
        Ok(report.view(id)?.trail)
    }

    /// The path of folder `id` on the server.
    pub fn path(&self, id: usize) -> Result<String, String> {
        let names: Vec<String> = self.trail(id)?.into_iter().map(|c| c.name).collect();
        Ok(posix_join(&names))
    }

    /// Finds folder `dir` (when `name` is empty) or the entry called `name` in it. For a
    /// server report, a name missing from the folder's listed entries (folders over 500
    /// entries list only the largest) is taken to be a file, as Go does.
    pub fn item(&self, dir: usize, name: &str) -> Result<StoreItem, String> {
        if name == "." || name == ".." || name.contains(['/', '\0']) {
            return Err(ITEM_GONE.into());
        }
        let report = match &*self.read() {
            State::Live(l) => return l.item(dir, name),
            State::Store(s) => return s.item(dir, name),
            State::Report { report, .. } => report.clone(),
            State::Closed => return Err(ITEM_GONE.into()),
        };
        report.item(dir, name)
    }

    /// Searches the scan: on this computer for a finished `shell`/`sftp` scan, on the
    /// server for a server report. `cancel` stops a local search (a server search runs to
    /// its end or its two-minute limit). Searching a finished scan still in memory first
    /// moves it to its cache file, which builds the search index.
    pub fn search(&self, q: &Query, cancel: Option<&AtomicBool>) -> Result<QueryResult, String> {
        match self.search_target()? {
            Target::Store(s) => s.search(q, cancel),
            Target::Report(r) => r.search(q),
        }
    }

    /// The extensions of the scan's files, largest total first, at most `limit` (0: all).
    pub fn types(&self, limit: usize) -> Result<Vec<TypeStat>, String> {
        let report = match self.search_target()? {
            Target::Store(s) => return s.types(limit),
            Target::Report(r) => r,
        };
        let mut types = report.search(&Query { types: true, limit: 1, ..Default::default() })?.types;
        if limit > 0 {
            types.truncate(limit);
        }
        Ok(types)
    }

    /// Marks the scan filling the tree as ended, so it can be searched.
    pub(crate) fn set_finished(&self) {
        self.finished.store(true, Ordering::SeqCst);
    }

    fn search_target(&self) -> Result<Target, String> {
        for _ in 0..2 {
            let live = match &*self.read() {
                State::Live(_) => true,
                State::Store(s) => return Ok(Target::Store(s.clone())),
                State::Report { report, .. } => return Ok(Target::Report(report.clone())),
                State::Closed => return Err(NO_LONGER_AVAILABLE.into()),
            };
            if live {
                if !self.finished.load(Ordering::SeqCst) {
                    return Err("Search is available when the scan finishes.".into());
                }
                if !self.release_memory()? {
                    continue; // it moved or closed meanwhile; look again
                }
            }
        }
        Err(NO_LONGER_AVAILABLE.into())
    }

    /// The size and file count of the whole scan.
    pub fn totals(&self) -> (i64, u64) {
        match &*self.read() {
            State::Live(l) => (l.tree.size(0).min(i64::MAX as u64) as i64, l.tree.files(0) as u64),
            State::Store(s) => s.totals(),
            State::Report { size, files, .. } => (*size, *files),
            State::Closed => (0, 0),
        }
    }

    /// Whether the scan missed something (unreadable folders, or it stopped early).
    pub fn incomplete(&self) -> bool {
        let report = match &*self.read() {
            State::Live(l) => return l.tree.incomplete(0),
            State::Report { incomplete, .. } => return *incomplete,
            State::Store(s) => s.clone(),
            State::Closed => return false,
        };
        report.view(0).map(|v| v.incomplete).unwrap_or(false)
    }

    /// Deleting is never allowed on servers.
    pub fn remove(&self, _dir: usize, _name: &str) -> Result<StoreItem, String> {
        Err(super::DELETE_NOT_ALLOWED.into())
    }

    /// Releases the results: the report's channel on the server, the cache file, the nodes.
    pub fn close(&self) {
        let old = std::mem::replace(&mut *self.write(), State::Closed);
        match old {
            State::Store(s) => s.close(),
            State::Report { report, .. } => report.close(),
            _ => {}
        }
    }

    /// Go's `runOpen` rules for an item of a server scan. `Path` gives the path; opening a
    /// file is allowed only for pictures, videos and music of a scan kept on the server, and
    /// returns `confirm: Some(Download)` until `confirmed`, then `needs_download` (call
    /// [`RemoteTree::download`], then [`crate::backend::open::open_default`] on the copy).
    pub fn open(&self, dir: usize, name: &str, action: OpenAction, confirmed: bool) -> Result<OpenStatus, String> {
        let it = self.item(dir, name)?;
        let mut s = OpenStatus {
            name: it.name.clone(),
            path: it.path.clone(),
            size: it.size.max(0) as u64,
            is_dir: it.dir,
            ..Default::default()
        };
        if action == OpenAction::Path {
            return Ok(s);
        }
        if self.report().is_none() {
            return Err("This scan did not keep its connection to the server, so its files cannot be opened. Scan again with Python 3 or the fast server scan available on the server.".into());
        }
        match action {
            OpenAction::Reveal => return Err("Only files on this computer can be shown in a folder window.".into()),
            OpenAction::OpenWith => return Err("Only files on this computer can be opened with another program.".into()),
            _ => {}
        }
        if it.dir {
            return Err("Folders on a server cannot be opened here. Click the folder to browse it.".into());
        }
        if !matches!(file_kind(&it.name), FileKind::Image | FileKind::Video | FileKind::Audio) {
            return Err("Only pictures, videos and music on a server can be opened. They are copied to this computer first.".into());
        }
        if confirmed {
            s.needs_download = true;
        } else {
            s.confirm = Some(ConfirmKind::Download);
        }
        Ok(s)
    }

    /// Copies a server file found by [`RemoteTree::open`] to a new folder under
    /// [`super::opened_dir`] over SFTP on the scan's connection, with progress in `done` and
    /// `total` (bytes) and stopping when `cancel` is set. Returns the local copy's path.
    pub fn download(&self, remote_path: &str, cancel: &AtomicBool, done: &AtomicU64, total: &AtomicU64) -> Result<PathBuf, String> {
        let report = self.report().ok_or("The connection to the server closed. Run a new scan to open its files.")?;
        if report.is_closed() {
            return Err("The connection to the server closed. Run a new scan to open its files.".into());
        }
        let session = report.session().ok_or("The connection to the server closed. Run a new scan to open its files.")?;
        download_remote(&session, remote_path, cancel, done, total)
    }
}

impl Drop for RemoteTree {
    fn drop(&mut self) {
        self.close();
    }
}

/// Where a search runs.
enum Target {
    Store(Arc<TreeStore>),
    Report(Arc<RemoteReport>),
}
