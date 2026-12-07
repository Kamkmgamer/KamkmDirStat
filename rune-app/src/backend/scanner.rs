//! Local parallel filesystem scanner with symlink/junction avoidance, live progress,
//! and cancellation.

use crate::backend::tree::ScanTree;
use rayon::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

#[derive(Debug, Default)]
pub struct ScanProgress {
    pub files: AtomicUsize,
    pub dirs: AtomicUsize,
    pub bytes: AtomicU64,
    pub errors: AtomicUsize,
    pub cancelled: AtomicBool,
    pub done: AtomicBool,
}

impl ScanProgress {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    pub fn snapshot(&self) -> (usize, usize, u64, usize) {
        (
            self.files.load(Ordering::Relaxed),
            self.dirs.load(Ordering::Relaxed),
            self.bytes.load(Ordering::Relaxed),
            self.errors.load(Ordering::Relaxed),
        )
    }
}

struct Subtree {
    name: String,
    full_path: String,
    size: u64,
    is_dir: bool,
    incomplete: bool,
    children: Vec<Subtree>,
}

fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

fn scan_dir_parallel(path: &Path, name: String, progress: &ScanProgress) -> Subtree {
    let full_path = path.to_string_lossy().to_string();
    if progress.is_cancelled() {
        return Subtree {
            name,
            full_path,
            size: 0,
            is_dir: true,
            incomplete: true,
            children: Vec::new(),
        };
    }

    progress.dirs.fetch_add(1, Ordering::Relaxed);
    let read_dir = match fs::read_dir(path) {
        Ok(rd) => rd,
        Err(_) => {
            progress.errors.fetch_add(1, Ordering::Relaxed);
            return Subtree {
                name,
                full_path,
                size: 0,
                is_dir: true,
                incomplete: true,
                children: Vec::new(),
            };
        }
    };

    let mut subdirs: Vec<(PathBuf, String)> = Vec::new();
    let mut files: Vec<Subtree> = Vec::new();
    let mut incomplete = false;

    for entry in read_dir {
        if progress.is_cancelled() {
            incomplete = true;
            break;
        }
        let Ok(entry) = entry else {
            incomplete = true;
            progress.errors.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        let entry_path = entry.path();
        let entry_name = entry.file_name().to_string_lossy().to_string();
        let Ok(meta) = fs::symlink_metadata(&entry_path) else {
            incomplete = true;
            progress.errors.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        if is_reparse_or_symlink(&meta) {
            continue;
        }
        if meta.is_dir() {
            subdirs.push((entry_path, entry_name));
        } else {
            let sz = meta.len();
            progress.files.fetch_add(1, Ordering::Relaxed);
            progress.bytes.fetch_add(sz, Ordering::Relaxed);
            files.push(Subtree {
                name: entry_name,
                full_path: entry_path.to_string_lossy().to_string(),
                size: sz,
                is_dir: false,
                incomplete: false,
                children: Vec::new(),
            });
        }
    }

    let mut dir_children: Vec<Subtree> = if subdirs.len() >= 4 {
        subdirs
            .into_par_iter()
            .map(|(p, n)| scan_dir_parallel(&p, n, progress))
            .collect()
    } else {
        subdirs
            .into_iter()
            .map(|(p, n)| scan_dir_parallel(&p, n, progress))
            .collect()
    };

    dir_children.extend(files);
    Subtree {
        name,
        full_path,
        size: 0,
        is_dir: true,
        incomplete,
        children: dir_children,
    }
}

fn flatten_into(tree: &mut ScanTree, parent: usize, sub: Subtree) {
    let id = tree.add_node(
        parent,
        sub.name,
        sub.full_path,
        sub.size,
        sub.is_dir,
        sub.incomplete,
    );
    for child in sub.children {
        flatten_into(tree, id, child);
    }
}

/// Scans one or more local paths (drives or a folder) and returns a finalized `ScanTree`.
pub fn scan_local_paths(paths: &[PathBuf], progress: Arc<ScanProgress>) -> Result<ScanTree, String> {
    if paths.is_empty() {
        return Err("Select at least one drive or enter a folder to scan.".into());
    }

    let mut tree = if paths.len() == 1 {
        let p = &paths[0];
        let label = p.to_string_lossy().to_string();
        let sub = scan_dir_parallel(p, label.clone(), &progress);
        let mut t = ScanTree::new_root(label, sub.full_path, true);
        t.nodes[0].incomplete = sub.incomplete;
        for child in sub.children {
            flatten_into(&mut t, 0, child);
        }
        t
    } else {
        let mut t = ScanTree::new_root("This PC".into(), String::new(), true);
        let subs: Vec<Subtree> = paths
            .par_iter()
            .map(|p| scan_dir_parallel(p, p.to_string_lossy().to_string(), &progress))
            .collect();
        for sub in subs {
            flatten_into(&mut t, 0, sub);
        }
        t
    };

    tree.finalize();
    tree.source_note = if crate::backend::drives::is_elevated() {
        "Local parallel scan (Administrator)".to_string()
    } else {
        "Local parallel scan".to_string()
    };
    progress.done.store(true, Ordering::Relaxed);
    Ok(tree)
}
