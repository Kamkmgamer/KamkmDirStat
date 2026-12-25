//! Copying a server file to this computer so it can be opened (Go's `downloadRemote`).
//! The rules on which files may be copied are in [`super::RemoteTree::open`].

use crate::backend::sshc::{CANCELLED, FileKind, Session};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

/// The folder holding copies of server files opened on this computer
/// (`<temp>/KamkmDirStat/opened`). Each copy has a folder of its own so it keeps its name,
/// which programs use to recognise it. Copies from earlier days are removed.
pub fn opened_dir() -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join("KamkmDirStat").join("opened");
    crate::backend::tree_disk::make_private_dir(&dir).map_err(|e| e.to_string())?;
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| SystemTime::now().duration_since(t).ok())
                .is_some_and(|age| age > Duration::from_secs(24 * 3600));
            if old {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
    Ok(dir)
}

/// Makes a server file name safe to use on this computer.
pub fn local_file_name(name: &str) -> String {
    let mapped: String = name.chars().map(|r| if (r as u32) < 32 || "<>:\"/\\|?*".contains(r) { '_' } else { r }).collect();
    let trimmed = mapped.trim_end_matches(['.', ' ']);
    if trimmed.is_empty() { "file".into() } else { trimmed.to_string() }
}

fn base_name(p: &str) -> &str {
    p.trim_end_matches('/').rsplit('/').next().unwrap_or(p)
}

fn new_copy_dir(base: &Path) -> Result<PathBuf, String> {
    for i in 0..100u32 {
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
        let dir = base.join(format!("copy-{}-{nanos:x}{i}", std::process::id()));
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("could not make a folder for the copy".into())
}

/// Copies `remote_path` over SFTP on `session` (its own channel) into a new folder under
/// [`opened_dir`]. `total` is set to the file's size and `done` counts the bytes copied;
/// setting `cancel` stops it with [`CANCELLED`] and removes the partial copy. Returns the
/// local path.
pub fn download_remote(session: &Session, remote_path: &str, cancel: &AtomicBool, done: &AtomicU64, total: &AtomicU64) -> Result<PathBuf, String> {
    if session.is_closed() {
        return Err("The connection to the server closed. Run a new scan to open its files.".into());
    }
    let sftp = session.sftp().map_err(|e| format!("The server does not allow copying files (SFTP): {e}"))?;
    let result = (|| {
        let info = sftp.stat(remote_path)?;
        if info.kind != FileKind::File {
            return Err("Only regular files can be opened.".to_string());
        }
        total.store(info.size, Ordering::Relaxed);
        let base = opened_dir()?;
        let dir = new_copy_dir(&base)?;
        let local = dir.join(local_file_name(base_name(remote_path)));
        let copied = sftp.download_with_stat(remote_path, &local, &info, &mut |d, _| done.store(d, Ordering::Relaxed), cancel);
        match copied {
            Ok(_) if cancel.load(Ordering::Relaxed) => {
                let _ = std::fs::remove_dir_all(&dir);
                Err(CANCELLED.to_string())
            }
            Ok(_) => Ok(local),
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                if e == CANCELLED { Err(e) } else { Err(format!("copying {}: {e}", base_name(remote_path))) }
            }
        }
    })();
    sftp.close();
    result
}
