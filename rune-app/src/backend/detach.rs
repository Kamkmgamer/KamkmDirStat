//! Deleting a folder in the background, ported from `detach.go`.
//!
//! Deleting a folder for good takes as long as the file system needs for every file in it:
//! with a virus scanner watching, a few thousand files a second at best, so a large
//! node_modules takes minutes. Instead the folder is first renamed, in its own folder, to a
//! name that marks it as being deleted, which is instant, and is deleted in the background.
//! Windows refuses to rename a folder while a file inside it is open, so a folder that was
//! moved aside holds nothing in use and its deletion is very likely to succeed. When it
//! cannot be moved, the caller deletes it in place, which says what was in use.
//!
//! The folders being deleted are listed in `deleting.txt` beside the settings, so deleting
//! goes on when the app starts again after it was closed.

use crate::backend::cleanup::{platform, remove_all};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};

/// The start of the name a folder being deleted is given.
pub(crate) const PREFIX: &str = ".kamkm-deleting-";

struct Queue {
    paths: Vec<PathBuf>,
    running: bool,
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue { paths: Vec::new(), running: false });
static IDLE: Condvar = Condvar::new();
static LIST: Mutex<()> = Mutex::new(());

/// Moves the folder `p` aside and deletes it in the background. Returns false, leaving `p`
/// in place, when `p` is not a folder or cannot be moved.
pub(crate) fn remove_detached(p: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(p) else {
        return false;
    };
    if !meta.is_dir() || platform::is_link(p, &meta) {
        return false;
    }
    let (Some(parent), Some(name)) = (p.parent(), p.file_name()) else {
        return false;
    };
    let base: String = name.to_string_lossy().chars().take(60).collect();
    let dst = parent.join(format!("{PREFIX}{base}-{:08x}", random_u32()));
    // Listed first, so a folder moved aside is never forgotten.
    if edit_list(&dst, true).is_err() {
        return false;
    }
    if fs::rename(p, &dst).is_err() {
        let _ = edit_list(&dst, false);
        return false;
    }
    queue(dst);
    true
}

fn random_u32() -> u32 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    h.finish() as u32
}

fn queue(p: PathBuf) {
    let mut q = QUEUE.lock().unwrap();
    q.paths.push(p);
    if !q.running {
        q.running = true;
        std::thread::Builder::new().name("background-delete".into()).spawn(drain).expect("start the background delete");
    }
}

fn drain() {
    loop {
        let p = {
            let mut q = QUEUE.lock().unwrap();
            if q.paths.is_empty() {
                q.running = false;
                IDLE.notify_all();
                return;
            }
            q.paths.remove(0)
        };
        match remove_all(&p) {
            Ok(()) => {
                let _ = edit_list(&p, false);
            }
            // It stays listed and is tried again when the app next starts.
            Err((path, e)) => eprintln!("Deleting {} in the background: {}: {e}", p.display(), path.display()),
        }
    }
}

/// Waits until the background deletions finish.
#[cfg(test)]
pub(crate) fn wait() {
    let mut q = QUEUE.lock().unwrap();
    while q.running {
        q = IDLE.wait(q).unwrap();
    }
}

/// Deletes what was moved aside but not deleted when the app last ran.
pub fn resume() {
    for p in read_list() {
        if fs::symlink_metadata(&p).is_err() {
            let _ = edit_list(&p, false);
        } else {
            queue(p);
        }
    }
}

fn list_path() -> PathBuf {
    crate::settings::settings_dir().join("deleting.txt")
}

/// The folders listed as being deleted. Only full paths of folders with the marking name are
/// taken, so the list cannot lead to anything else.
pub(crate) fn read_list() -> Vec<PathBuf> {
    let _g = LIST.lock().unwrap();
    read_list_locked()
}

fn read_list_locked() -> Vec<PathBuf> {
    let Ok(text) = fs::read_to_string(list_path()) else {
        return Vec::new();
    };
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(PathBuf::from)
        .filter(|p| {
            p.is_absolute()
                && !p.components().any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::CurDir))
                && p.file_name().is_some_and(|n| n.to_string_lossy().starts_with(PREFIX))
        })
        .collect()
}

/// Adds `p` to the list, or takes it out.
pub(crate) fn edit_list(p: &Path, add: bool) -> std::io::Result<()> {
    let _g = LIST.lock().unwrap();
    let name = list_path();
    let mut list: Vec<PathBuf> = read_list_locked().into_iter().filter(|q| q != p).collect();
    if add {
        list.push(p.to_path_buf());
    }
    if list.is_empty() {
        return match fs::remove_file(&name) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    if let Some(dir) = name.parent() {
        fs::create_dir_all(dir)?;
    }
    let text: String = list.iter().map(|p| format!("{}\n", p.display())).collect();
    let tmp = name.with_extension("txt.tmp");
    fs::write(&tmp, text)?;
    fs::rename(&tmp, &name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::cleanup::exists_no_follow;
    use crate::backend::cleanup::test_util::{TempDir, make_dir_link, write_sized};

    #[test]
    fn moves_a_folder_aside_and_deletes_it() {
        let dir = TempDir::new();
        let nm = dir.join(&["p", "node_modules"]);
        write_sized(&format!("{nm}/a/b.js"), 5);
        assert!(remove_detached(Path::new(&nm)));
        assert!(!exists_no_follow(&nm));
        wait();
        assert_eq!(fs::read_dir(dir.join(&["p"])).unwrap().count(), 0);
        assert!(!read_list().iter().any(|p| p.starts_with(dir.path())));
    }

    #[test]
    fn resumes_listed_folders_and_only_ours() {
        let dir = TempDir::new();
        let aside = dir.path().join(format!("{PREFIX}node_modules-0011"));
        write_sized(&aside.join("x").join("y.js").to_string_lossy(), 5);
        let other = dir.path().join("not-ours");
        write_sized(&other.join("keep.txt").to_string_lossy(), 3);
        for p in [&aside, &other, &dir.path().join(format!("{PREFIX}gone-22"))] {
            edit_list(p, true).unwrap();
        }
        let mine: Vec<_> = read_list().into_iter().filter(|p| p.starts_with(dir.path())).collect();
        assert_eq!(mine.len(), 2, "{mine:?}");
        assert!(!mine.contains(&other));
        resume();
        wait();
        assert!(!aside.exists());
        assert!(other.join("keep.txt").exists(), "a folder not ours was deleted");
        assert!(!read_list().iter().any(|p| p.starts_with(dir.path())));
    }

    #[test]
    fn leaves_files_and_links_in_place() {
        let dir = TempDir::new();
        let f = dir.join(&["file.bin"]);
        write_sized(&f, 3);
        assert!(!remove_detached(Path::new(&f)));
        let other = TempDir::new();
        let link = dir.join(&["link"]);
        if make_dir_link(&other.str(), &link).is_ok() {
            assert!(!remove_detached(Path::new(&link)));
        }
    }
}
