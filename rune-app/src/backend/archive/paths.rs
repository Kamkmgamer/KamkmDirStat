//! Path validation, Zip-Slip defense, and safe input collection for archiving.

use super::{ArchiveError, JobControl};
use crate::backend::cleanup::platform::is_link;
use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::RwLock;
use std::time::SystemTime;

const MAX_PATH_DEPTH: usize = 128;

/// Normalize an untrusted archive entry path to forward-slash relative segments.
///
/// Rejects:
/// - NUL bytes and control characters
/// - Absolute paths (`/`, `\`, `//server/share`)
/// - Drive letters and alternate data streams (`:`)
/// - Parent directory traversal (`..`)
/// - Windows reserved device names (`CON`, `NUL`, `PRN`, `AUX`, `CONIN$`, `CONOUT$`, `COM1-9`, `LPT1-9`)
/// - Trailing dots or spaces on path segments (unsafe on Windows)
/// - Paths deeper than 128 segments
pub fn normalize_entry_path(raw: &str) -> Result<String, ArchiveError> {
    if raw.contains('\0') {
        return Err(ArchiveError::UnsafePath {
            entry: raw.to_owned(),
            reason: "contains NUL byte".into(),
        });
    }
    if raw.chars().any(char::is_control) {
        return Err(ArchiveError::UnsafePath {
            entry: raw.to_owned(),
            reason: "contains control character".into(),
        });
    }

    let unified = raw.replace('\\', "/");
    if unified.starts_with('/') {
        return Err(ArchiveError::UnsafePath {
            entry: raw.to_owned(),
            reason: "absolute path is not allowed".into(),
        });
    }

    let trimmed = unified.trim_end_matches('/');
    let mut clean: Vec<&str> = Vec::new();
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(ArchiveError::UnsafePath {
                entry: raw.to_owned(),
                reason: "parent traversal ('..') is not allowed".into(),
            });
        }
        if segment.contains(':') {
            return Err(ArchiveError::UnsafePath {
                entry: raw.to_owned(),
                reason: "drive prefix or alternate data stream (':') is not allowed".into(),
            });
        }
        #[cfg(windows)]
        if segment.contains(['<', '>', '"', '|', '?', '*']) {
            return Err(ArchiveError::UnsafePath {
                entry: raw.to_owned(),
                reason: format!("segment '{segment}' contains a Windows-disallowed character"),
            });
        }
        if segment.ends_with([' ', '.']) {
            return Err(ArchiveError::UnsafePath {
                entry: raw.to_owned(),
                reason: format!("segment '{segment}' ends with space or dot"),
            });
        }
        if is_reserved_device_name(segment) {
            return Err(ArchiveError::UnsafePath {
                entry: raw.to_owned(),
                reason: format!("reserved Windows device name '{segment}'"),
            });
        }
        clean.push(segment);
        if clean.len() > MAX_PATH_DEPTH {
            return Err(ArchiveError::UnsafePath {
                entry: raw.to_owned(),
                reason: "directory depth limit exceeded".into(),
            });
        }
    }

    // Defense-in-depth via platform Path component parser.
    let joined = clean.join("/");
    for comp in Path::new(&joined).components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ArchiveError::UnsafePath {
                    entry: raw.to_owned(),
                    reason: "disallowed path component".into(),
                });
            }
        }
    }

    Ok(joined)
}

/// Pre-canonicalized extraction root with a thread-safe cache of verified non-link
/// directory prefixes, avoiding repeated `canonicalize` syscalls across thousands of entries.
pub struct SafeDestRoot {
    dest_root: PathBuf,
    canon_root: PathBuf,
    verified_dirs: RwLock<HashSet<PathBuf>>,
}

impl SafeDestRoot {
    pub fn new(dest_root: &Path) -> Result<Self, ArchiveError> {
        fs::create_dir_all(dest_root)?;
        let canon_root = fs::canonicalize(dest_root)?;
        let mut verified = HashSet::new();
        verified.insert(dest_root.to_path_buf());
        Ok(Self {
            dest_root: dest_root.to_path_buf(),
            canon_root,
            verified_dirs: RwLock::new(verified),
        })
    }

    /// Resolve an untrusted archive entry path safely under `dest_root`, rejecting
    /// traversal, symlink/junction escapes, and existing link destinations.
    pub fn resolve(&self, raw: &str) -> Result<PathBuf, ArchiveError> {
        let rel = normalize_entry_path(raw)?;
        if rel.is_empty() {
            return Err(ArchiveError::UnsafePath {
                entry: raw.to_owned(),
                reason: "empty entry path".into(),
            });
        }

        let segments: Vec<&str> = rel.split('/').collect();
        let last_idx = segments.len() - 1;
        let mut current = self.dest_root.clone();

        for (idx, segment) in segments.iter().enumerate() {
            current.push(segment);
            let is_parent_dir = idx < last_idx;
            if is_parent_dir
                && self
                    .verified_dirs
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains(&current)
            {
                continue;
            }
            if let Ok(meta) = fs::symlink_metadata(&current) {
                if is_link(&current, &meta) {
                    return Err(ArchiveError::UnsafePath {
                        entry: raw.to_owned(),
                        reason: format!(
                            "path crosses symbolic link or junction '{}'",
                            current.display()
                        ),
                    });
                }
                let canon = fs::canonicalize(&current)?;
                if !canon.starts_with(&self.canon_root) {
                    return Err(ArchiveError::UnsafePath {
                        entry: raw.to_owned(),
                        reason: "resolved path escapes destination root".into(),
                    });
                }
                if is_parent_dir && meta.is_dir() {
                    self.verified_dirs
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(current.clone());
                }
            }
        }

        Ok(current)
    }

    /// Ensure `parent` exists inside this verified root and cache it as safe.
    pub fn ensure_dir(&self, dir: &Path) -> Result<(), ArchiveError> {
        if self
            .verified_dirs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(dir)
        {
            return Ok(());
        }
        fs::create_dir_all(dir)?;
        let meta = fs::symlink_metadata(dir)?;
        if is_link(dir, &meta) || !meta.is_dir() {
            return Err(ArchiveError::UnsafePath {
                entry: dir.display().to_string(),
                reason: "destination parent is not a regular directory".into(),
            });
        }
        let canon = fs::canonicalize(dir)?;
        if !canon.starts_with(&self.canon_root) {
            return Err(ArchiveError::UnsafePath {
                entry: dir.display().to_string(),
                reason: "destination directory escapes extraction root".into(),
            });
        }
        self.verified_dirs
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(dir.to_path_buf());
        Ok(())
    }

    /// Validates that a skipped TAR link target resolves within `dest_root` relative to
    /// the link's own parent directory (allowing harmless internal relative links like
    /// `lib/a.so -> ../lib64/a.so.1` while rejecting escaping links like `/etc/passwd`
    /// or `../../outside`).
    pub fn validate_link_target(
        &self,
        entry_raw: &str,
        raw_target: &str,
        is_hardlink: bool,
    ) -> Result<(), ArchiveError> {
        if raw_target.contains('\0') || raw_target.chars().any(char::is_control) {
            return Err(ArchiveError::UnsafePath {
                entry: entry_raw.to_owned(),
                reason: "link target contains invalid control characters".into(),
            });
        }
        let unified = raw_target.replace('\\', "/");
        if unified.starts_with('/') {
            return Err(ArchiveError::UnsafePath {
                entry: entry_raw.to_owned(),
                reason: format!("link target '{raw_target}' is absolute"),
            });
        }
        let mut stack: Vec<String> = Vec::new();
        if !is_hardlink
            && let Ok(norm_entry) = normalize_entry_path(entry_raw)
            && let Some((parent, _)) = norm_entry.rsplit_once('/')
        {
            for seg in parent.split('/').filter(|s| !s.is_empty()) {
                stack.push(seg.to_owned());
            }
        }
        for seg in unified.split('/') {
            if seg.is_empty() || seg == "." {
                continue;
            }
            if seg == ".." {
                if stack.pop().is_none() {
                    return Err(ArchiveError::UnsafePath {
                        entry: entry_raw.to_owned(),
                        reason: format!("link target '{raw_target}' escapes destination"),
                    });
                }
            } else if seg.contains(':') {
                return Err(ArchiveError::UnsafePath {
                    entry: entry_raw.to_owned(),
                    reason: format!("link target '{raw_target}' contains drive prefix"),
                });
            } else {
                stack.push(seg.to_owned());
            }
        }
        Ok(())
    }
}

/// Resolve an untrusted archive entry path safely under `dest_root`, rejecting
/// symlink/junction escapes and existing link destinations.
#[cfg(test)]
pub fn resolve_extract_path(dest_root: &Path, raw: &str) -> Result<PathBuf, ArchiveError> {
    SafeDestRoot::new(dest_root)?.resolve(raw)
}

/// Check if an entry matches the caller's optional selection (empty = select all).
pub fn matches_selection(normalized: &str, selected: &[String]) -> bool {
    if selected.is_empty() {
        return true;
    }
    selected.iter().any(|pick| {
        let pick = pick.trim_matches('/');
        normalized == pick
            || normalized
                .strip_prefix(pick)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

fn is_reserved_device_name(segment: &str) -> bool {
    let stem = segment
        .split('.')
        .next()
        .unwrap_or(segment)
        .trim_end()
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "CONIN$"
            | "CONOUT$"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// One filesystem item prepared for archiving.
#[derive(Debug, Clone)]
pub struct SourceEntry {
    pub disk_path: PathBuf,
    pub archive_path: String,
    pub dir: bool,
    pub size: u64,
    pub mtime: Option<SystemTime>,
}

/// Recursively collect local files and folders for archiving without following links/junctions
/// and without archiving the destination file into itself.
pub fn collect_sources(
    inputs: &[PathBuf],
    output_path: Option<&Path>,
    control: &JobControl,
) -> Result<(Vec<SourceEntry>, u64), ArchiveError> {
    if inputs.is_empty() {
        return Err(ArchiveError::InvalidInput(
            "Select at least one file or folder to compress.".into(),
        ));
    }

    let output_target: Option<(PathBuf, std::ffi::OsString)> = output_path.and_then(|p| {
        let parent = p.parent().filter(|d| !d.as_os_str().is_empty())?;
        let name = p.file_name()?;
        fs::canonicalize(parent)
            .ok()
            .map(|dir| (dir, name.to_os_string()))
    });

    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    let mut total_bytes = 0u64;

    for root in inputs {
        control.check()?;
        let meta = fs::symlink_metadata(root).map_err(|e| {
            ArchiveError::InvalidInput(format!("{}: {e}", root.display()))
        })?;
        if is_link(root, &meta) || !(meta.is_file() || meta.is_dir()) {
            return Err(ArchiveError::InvalidInput(format!(
                "{}: Links and special files are not archived.",
                root.display()
            )));
        }
        let base_name = root
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| ArchiveError::InvalidInput("Invalid input name.".into()))?;
        let base_norm = normalize_entry_path(base_name)?;
        let root_archive = unique_root_name(&base_norm, meta.is_dir(), &seen);

        if meta.is_file() {
            if is_same_as_output(root, output_target.as_ref()) {
                return Err(ArchiveError::InvalidInput(
                    "Output archive path cannot match an input file.".into(),
                ));
            }
            if seen.insert(root_archive.clone()) {
                total_bytes = total_bytes.saturating_add(meta.len());
                entries.push(SourceEntry {
                    disk_path: root.clone(),
                    archive_path: root_archive,
                    dir: false,
                    size: meta.len(),
                    mtime: meta.modified().ok(),
                });
            }
            continue;
        }

        // Iterative DFS walk (preserves empty directories, skips links/reparse points and output file).
        let mut stack = vec![(root.clone(), root_archive, meta.modified().ok())];
        while let Some((disk, archive_rel, dir_mtime)) = stack.pop() {
            control.check()?;
            if seen.insert(archive_rel.clone()) {
                entries.push(SourceEntry {
                    disk_path: disk.clone(),
                    archive_path: archive_rel.clone(),
                    dir: true,
                    size: 0,
                    mtime: dir_mtime,
                });
            }
            // Canonicalize `&disk` at most once per directory and only when a child's name
            // actually matches the output archive file name.
            let mut disk_is_output_dir: Option<bool> = None;
            let mut children: Vec<(PathBuf, String, bool, u64, Option<SystemTime>)> = Vec::new();
            for item in fs::read_dir(&disk)? {
                control.check()?;
                let item = item?;
                let file_name = item.file_name();
                if let Some((out_dir, out_name)) = output_target.as_ref()
                    && same_filename(&file_name, out_name)
                {
                    let same_dir = *disk_is_output_dir.get_or_insert_with(|| {
                        fs::canonicalize(&disk)
                            .ok()
                            .is_some_and(|d| same_path_eq(&d, out_dir))
                    });
                    if same_dir {
                        continue;
                    }
                }
                let child_path = item.path();
                // DirEntry::metadata() does not follow symlinks (lstat on Unix, FindNextFileW
                // WIN32_FIND_DATAW on Windows without opening a kernel handle per file).
                let child_meta = item.metadata()?;
                if is_link(&child_path, &child_meta)
                    || !(child_meta.is_file() || child_meta.is_dir())
                {
                    continue;
                }
                let name = file_name.to_string_lossy().into_owned();
                let child_rel = normalize_entry_path(&format!("{archive_rel}/{name}"))?;
                children.push((
                    child_path,
                    child_rel,
                    child_meta.is_dir(),
                    if child_meta.is_file() { child_meta.len() } else { 0 },
                    child_meta.modified().ok(),
                ));
            }
            children.sort_by(|a, b| a.1.cmp(&b.1));
            for (child_path, child_rel, is_dir, size, mtime) in children.into_iter().rev() {
                if is_dir {
                    stack.push((child_path, child_rel, mtime));
                } else if seen.insert(child_rel.clone()) {
                    total_bytes = total_bytes.saturating_add(size);
                    entries.push(SourceEntry {
                        disk_path: child_path,
                        archive_path: child_rel,
                        dir: false,
                        size,
                        mtime,
                    });
                }
            }
        }
    }

    Ok((entries, total_bytes))
}

fn unique_root_name(base: &str, is_dir: bool, seen: &HashSet<String>) -> String {
    if !seen.contains(base) {
        return base.to_owned();
    }
    let (stem, ext) = if !is_dir
        && let Some((s, e)) = base.rsplit_once('.')
        && !s.is_empty()
    {
        (s, Some(e))
    } else {
        (base, None)
    };
    for n in 2..=9999 {
        let candidate = match ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{stem} ({n})"),
        };
        if !seen.contains(&candidate) {
            return candidate;
        }
    }
    format!("{base}-copy")
}

fn same_filename(a: &std::ffi::OsStr, b: &std::ffi::OsStr) -> bool {
    if cfg!(any(windows, target_os = "macos")) {
        a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
    } else {
        a == b
    }
}

fn same_path_eq(a: &Path, b: &Path) -> bool {
    if cfg!(any(windows, target_os = "macos")) {
        a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
    } else {
        a == b
    }
}

fn is_same_as_output(
    candidate: &Path,
    output_target: Option<&(PathBuf, std::ffi::OsString)>,
) -> bool {
    let Some((out_dir, out_name)) = output_target else {
        return false;
    };
    let Some(name) = candidate.file_name() else {
        return false;
    };
    if !same_filename(name, out_name) {
        return false;
    }
    let Some(parent) = candidate.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return false;
    };
    let Ok(dir) = fs::canonicalize(parent) else {
        return false;
    };
    same_path_eq(&dir, out_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deduplicates_colliding_root_names_from_multiple_folders() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        fs::write(a.join("notes.txt"), b"first").unwrap();
        fs::write(b.join("notes.txt"), b"second").unwrap();
        let (entries, total) = collect_sources(
            &[a.join("notes.txt"), b.join("notes.txt")],
            None,
            &JobControl::new(),
        )
        .unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].archive_path, "notes.txt");
        assert_eq!(entries[1].archive_path, "notes (2).txt");
        assert_eq!(total, 11);
    }

    #[test]
    fn validates_relative_internal_tar_symlinks_and_rejects_escapes() {
        let root = tempfile::tempdir().unwrap();
        let safe = SafeDestRoot::new(root.path()).unwrap();
        assert!(safe.validate_link_target("lib/a.so", "../lib64/a.so.1", false).is_ok());
        assert!(safe.validate_link_target("lib/a.so", "../../etc/passwd", false).is_err());
        assert!(safe.validate_link_target("lib/a.so", "/etc/passwd", false).is_err());
    }

    #[test]
    fn blocks_zip_slip_and_windows_edge_cases() {
        let root = tempfile::tempdir().unwrap();
        for bad in [
            "../escape.txt",
            "a/../../escape.txt",
            "..\\..\\Windows\\System32\\cmd.exe",
            "/etc/passwd",
            "\\\\server\\share\\x",
            "C:\\evil.txt",
            "dir/file.txt:ads",
            "dir/CON.txt",
            "conin$",
            "lpt1",
            "trailing. ",
            "trailing.",
            "null\0byte.txt",
            "ctrl\x07.txt",
        ] {
            assert!(
                resolve_extract_path(root.path(), bad).is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn accepts_clean_nested_paths() {
        let root = tempfile::tempdir().unwrap();
        let resolved = resolve_extract_path(root.path(), "./src\\ui\\explorer.rs").unwrap();
        assert!(resolved.starts_with(root.path()));
        assert!(resolved.ends_with(Path::new("src").join("ui").join("explorer.rs")));
    }
}
