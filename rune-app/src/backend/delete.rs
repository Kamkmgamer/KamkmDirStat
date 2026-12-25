//! Deleting files and folders from a scan of this computer, ported from `delete.go`: to the
//! Recycle Bin (the Trash on macOS and Linux), or for good. Only items of a scan of this
//! computer can be deleted, never a scanned folder or drive itself, never anything outside
//! the scan, and never through a link or junction.
//!
//! The UI calls [`prepare_delete`] on its thread (it checks every item), runs [`delete`] on a
//! worker thread with a shared [`DeleteProgress`], then calls
//! [`crate::backend::cleanup::apply_removed`] with the outcome to take what is gone out of
//! the scan.

// The UI wires this API in a later round; until then parts of it are unused.
#![allow(dead_code)]

use crate::backend::cleanup::{
    CleanupEnv, REMOTE_REFUSED, RemovedNode, check_removable_path_cached, clean_path,
    exists_no_follow, platform, remove_tree, scan_roots,
};
use crate::backend::tree::ScanTree;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// What the Recycle Bin is called here: "Recycle Bin" on Windows, "Trash" elsewhere.
pub fn bin_name() -> &'static str {
    if cfg!(windows) { "Recycle Bin" } else { "Trash" }
}

/// One file or folder to delete.
#[derive(Debug, Clone)]
pub struct DeleteItem {
    /// Its node in the scan, to take out of the views once it is gone.
    pub node_id: Option<usize>,
    pub name: String,
    pub path: String,
    pub size: u64,
    pub files: usize,
    pub is_dir: bool,
}

/// Checked items to delete, with the scanned folders they must stay inside.
#[derive(Debug, Clone)]
pub struct DeleteJob {
    pub roots: Vec<String>,
    pub items: Vec<DeleteItem>,
}

impl DeleteJob {
    pub fn total(&self) -> u64 {
        self.items.iter().map(|i| i.size).sum()
    }
}

/// Checks nodes of a scan of this computer and collects what [`delete`] needs.
pub fn prepare_delete(tree: &ScanTree, ids: &[usize]) -> Result<DeleteJob, String> {
    if !tree.is_local {
        return Err(REMOTE_REFUSED.into());
    }
    if ids.is_empty() {
        return Err("Choose a file or folder inside the scan to delete.".into());
    }
    let roots = scan_roots(tree);
    let mut verified_dirs: HashSet<PathBuf> = HashSet::new();
    let mut items = Vec::with_capacity(ids.len());
    for &id in ids {
        if id >= tree.len() || tree.deleted(id) {
            return Err("That item is not in the scan results.".into());
        }
        let raw_path = tree.path_of(id);
        if raw_path.is_empty() {
            return Err("Choose a file or folder inside the scan to delete.".into());
        }
        let path = clean_path(&raw_path);
        check_removable_path_cached(&roots, &path, Some(&mut verified_dirs))?;
        let is_dir = tree.is_dir(id);
        items.push(DeleteItem {
            node_id: Some(id),
            name: tree.name(id).to_string(),
            path,
            size: tree.size(id),
            files: if is_dir { tree.files(id) } else { 1 },
            is_dir,
        });
    }
    Ok(DeleteJob { roots, items })
}

/// Progress of [`delete`], shared with the UI thread.
#[derive(Debug, Default)]
pub struct DeleteProgress {
    pub total_items: AtomicUsize,
    pub done_items: AtomicUsize,
    pub total_bytes: AtomicU64,
    pub freed: AtomicU64,
    pub cancelled: AtomicBool,
    pub finished: AtomicBool,
    current: Mutex<String>,
}

impl DeleteProgress {
    /// Stops after the item being deleted now.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
    /// The name of the item being deleted now.
    pub fn current(&self) -> String {
        self.current.lock().map(|c| c.clone()).unwrap_or_default()
    }
}

/// What [`delete`] did.
#[derive(Debug, Clone, Default)]
pub struct DeleteOutcome {
    pub freed: u64,
    /// Paths that are gone.
    pub deleted: Vec<String>,
    /// Nodes to take out of the scan with [`crate::backend::cleanup::apply_removed`].
    pub removed: Vec<RemovedNode>,
    /// One message per item that could not be deleted.
    pub errors: Vec<String>,
    pub cancelled: bool,
}

impl DeleteOutcome {
    /// The first error, for a one-line message.
    pub fn error(&self) -> Option<&str> {
        self.errors.first().map(String::as_str)
    }
}

/// Deletes the items, to the Recycle Bin / Trash or permanently, one at a time.
pub fn delete(job: &DeleteJob, permanent: bool, progress: &DeleteProgress) -> DeleteOutcome {
    delete_with(job, permanent, progress, &CleanupEnv::system())
}

/// [`delete`] with the machine's parts replaced (tests).
pub fn delete_with(job: &DeleteJob, permanent: bool, progress: &DeleteProgress, env: &CleanupEnv) -> DeleteOutcome {
    progress.total_items.store(job.items.len(), Ordering::Relaxed);
    progress.total_bytes.store(job.total(), Ordering::Relaxed);
    let mut out = DeleteOutcome::default();
    let never = AtomicBool::new(false);
    let mut verified_dirs: HashSet<PathBuf> = HashSet::new();

    // When moving many items to the real Recycle Bin / Trash, batch into chunks of 128 so
    // Windows (`SHFileOperationW`), Linux (`gio trash`), and macOS (Finder) execute one
    // transaction per chunk instead of spawning a shell transaction / subprocess per file.
    if !permanent && env.is_system_trash() && job.items.len() > 1 {
        const TRASH_BATCH: usize = 128;
        for chunk in job.items.chunks(TRASH_BATCH) {
            if progress.is_cancelled() {
                out.cancelled = true;
                break;
            }
            if let Ok(mut c) = progress.current.lock() {
                *c = chunk[0].name.clone();
            }
            let mut valid: Vec<&DeleteItem> = Vec::with_capacity(chunk.len());
            for it in chunk {
                match check_removable_path_cached(&job.roots, &it.path, Some(&mut verified_dirs)) {
                    Ok(()) => valid.push(it),
                    Err(e) => {
                        if !exists_no_follow(&it.path) {
                            if let Some(id) = it.node_id {
                                out.removed.push(RemovedNode { node_id: id, path: it.path.clone() });
                            }
                            out.deleted.push(it.path.clone());
                        } else {
                            out.errors.push(e);
                        }
                        progress.done_items.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            if valid.is_empty() {
                continue;
            }
            let batch_paths: Vec<&str> = valid.iter().map(|it| it.path.as_str()).collect();
            let batch_ok = platform::move_many_to_trash(&batch_paths).is_ok();
            for it in valid {
                if !exists_no_follow(&it.path) {
                    if let Some(id) = it.node_id {
                        out.removed.push(RemovedNode { node_id: id, path: it.path.clone() });
                    }
                    out.deleted.push(it.path.clone());
                    out.freed += it.size;
                    progress.freed.fetch_add(it.size, Ordering::Relaxed);
                    progress.done_items.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                if batch_ok {
                    out.errors.push(format!("It is still there after moving it to the {}.", bin_name()));
                    progress.done_items.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                // Batch failed: fall back to per-item trash so remaining valid items succeed and
                // each failing item gets its exact error message.
                let res = match (env.trash)(&it.path) {
                    Ok(()) if exists_no_follow(&it.path) => {
                        Err(format!("It is still there after moving it to the {}.", bin_name()))
                    }
                    Ok(()) => Ok(it.size),
                    Err(e) => Err(e),
                };
                if !exists_no_follow(&it.path) {
                    if let Some(id) = it.node_id {
                        out.removed.push(RemovedNode { node_id: id, path: it.path.clone() });
                    }
                    out.deleted.push(it.path.clone());
                    let freed = *res.as_ref().unwrap_or(&0);
                    out.freed += freed;
                    progress.freed.fetch_add(freed, Ordering::Relaxed);
                } else if let Err(e) = res {
                    out.errors.push(e);
                }
                progress.done_items.fetch_add(1, Ordering::Relaxed);
            }
        }
        if let Ok(mut c) = progress.current.lock() {
            c.clear();
        }
        progress.finished.store(true, Ordering::Relaxed);
        return out;
    }

    for it in &job.items {
        if progress.is_cancelled() {
            out.cancelled = true;
            break;
        }
        if let Ok(mut c) = progress.current.lock() {
            *c = it.name.clone();
        }
        // The disk may have changed since the item was checked.
        let mut res = check_removable_path_cached(&job.roots, &it.path, Some(&mut verified_dirs)).map(|_| 0u64);
        if res.is_ok() {
            res = if permanent {
                let (freed, r) = remove_tree(&it.path, it.size, &never, env.detach);
                r.map(|_| freed)
            } else {
                match (env.trash)(&it.path) {
                    Ok(()) if exists_no_follow(&it.path) => {
                        Err(format!("It is still there after moving it to the {}.", bin_name()))
                    }
                    Ok(()) => Ok(it.size),
                    Err(e) => Err(e),
                }
            };
        }
        if !exists_no_follow(&it.path) {
            if let Some(id) = it.node_id {
                out.removed.push(RemovedNode { node_id: id, path: it.path.clone() });
            }
            out.deleted.push(it.path.clone());
            // Gone, whoever removed it: it leaves the scan, but only what this did is freed.
            let freed = *res.as_ref().unwrap_or(&0);
            out.freed += freed;
            progress.freed.fetch_add(freed, Ordering::Relaxed);
        } else if let Err(e) = res {
            out.errors.push(e);
        }
        progress.done_items.fetch_add(1, Ordering::Relaxed);
    }
    if let Ok(mut c) = progress.current.lock() {
        c.clear();
    }
    progress.finished.store(true, Ordering::Relaxed);
    out
}

/// Deletes one node right away on this thread and takes it out of the tree. Returns the bytes
/// freed. Kept for the current UI; new code should use [`prepare_delete`] and [`delete`] on a
/// worker thread.
pub fn delete_node(tree: &mut ScanTree, id: usize, permanent: bool) -> Result<u64, String> {
    let job = prepare_delete(tree, &[id])?;
    let out = delete(&job, permanent, &DeleteProgress::default());
    crate::backend::cleanup::apply_removed(tree, &out.removed);
    match out.errors.into_iter().next() {
        Some(e) => Err(e),
        None => Ok(out.freed),
    }
}

/// Opens a file with its default program. Kept for the current UI; see
/// [`crate::backend::open`].
pub fn open_path(path: &str) -> Result<(), String> {
    crate::backend::open::open_default(path)
}

/// Shows a file or folder selected in the file manager. Kept for the current UI; see
/// [`crate::backend::open::reveal`].
pub fn reveal_in_file_manager(path: &str) -> Result<(), String> {
    crate::backend::open::reveal(path)
}
