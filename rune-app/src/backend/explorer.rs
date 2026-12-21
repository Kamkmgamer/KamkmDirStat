use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub fn summary(root: &Path, cancel: &AtomicBool) -> (u64, usize, usize) {
    use super::fslist;
    let device = fslist::device_of(root);
    let mut pending = vec![root.to_owned()];
    let (mut bytes, mut files, mut errors) = (0u64, 0, 0);
    while let Some(folder) = pending.pop() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let (entries, error) = fslist::list(&folder, device);
        errors += usize::from(error.is_some());
        for entry in entries {
            match entry.kind {
                fslist::Kind::Dir => pending.push(folder.join(entry.name)),
                fslist::Kind::File => {
                    bytes = bytes.saturating_add(entry.size);
                    files += 1;
                }
            }
        }
    }
    (bytes, files, errors)
}

#[derive(Debug)]
pub struct Entry {
    pub name: Box<str>,
    pub dir: bool,
    pub size: u64,
    pub modified: Option<i64>,
}

impl Entry {
    pub fn extension(&self) -> &str {
        if self.dir {
            return "";
        }
        Path::new(self.name.as_ref())
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Sort {
    #[default]
    Name,
    Size,
    Modified,
    Type,
}

pub fn list(path: &Path) -> io::Result<(Vec<Entry>, usize)> {
    let mut entries = Vec::new();
    let mut skipped = 0;
    for item in fs::read_dir(path)? {
        let Some((name, meta)) = item
            .ok()
            .and_then(|item| Some((item.file_name().into_string().ok()?, item.metadata().ok()?)))
        else {
            skipped += 1;
            continue;
        };
        if !meta.is_dir() && !meta.is_file() {
            skipped += 1;
            continue;
        }
        entries.push(Entry {
            name: name.into(),
            dir: meta.is_dir(),
            size: if meta.is_dir() { 0 } else { meta.len() },
            modified: meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|time| time.as_secs() as i64),
        });
    }
    Ok((entries, skipped))
}

pub fn visible(entries: &[Entry], query: &str, sort: Sort, descending: bool) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    let mut indices: Vec<_> = (0..entries.len())
        .filter(|&index| {
            let entry = &entries[index];
            query.is_empty() || entry.name.to_lowercase().contains(&query)
        })
        .collect();
    indices.sort_unstable_by(|&left, &right| {
        let (first, second) = (&entries[left], &entries[right]);
        second.dir.cmp(&first.dir).then_with(|| {
            let order = match sort {
                Sort::Name => std::cmp::Ordering::Equal,
                Sort::Size => first.size.cmp(&second.size),
                Sort::Modified => first.modified.cmp(&second.modified),
                Sort::Type => first
                    .extension()
                    .bytes()
                    .map(|byte| byte.to_ascii_lowercase())
                    .cmp(second.extension().bytes().map(|byte| byte.to_ascii_lowercase())),
            }
            .then_with(|| {
                first
                    .name
                    .bytes()
                    .map(|byte| byte.to_ascii_lowercase())
                    .cmp(second.name.bytes().map(|byte| byte.to_ascii_lowercase()))
            })
            .then_with(|| first.name.cmp(&second.name));
            if descending { order.reverse() } else { order }
        })
    });
    indices
}

pub fn child(parent: &Path, name: &str) -> io::Result<PathBuf> {
    if name.is_empty()
        || name == "."
        || name.ends_with([' ', '.'])
        || name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
        || name.chars().any(char::is_control)
    {
        return Err(io::Error::other("Enter a single valid file or folder name."));
    }
    let stem = name.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || ["COM", "LPT"].iter().any(|prefix| {
            stem.strip_prefix(prefix)
                .is_some_and(|suffix| suffix.len() == 1 && suffix.as_bytes()[0].is_ascii_digit())
        })
    {
        return Err(io::Error::other("Reserved device name."));
    }
    Ok(parent.join(name))
}

pub fn preview(path: &Path) -> io::Result<String> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other("Preview requires a regular file."));
    }
    let mut bytes = Vec::new();
    File::open(path)?.take(8193).read_to_end(&mut bytes)?;
    if bytes.contains(&0) {
        return Ok("Binary file - text preview unavailable.".into());
    }
    let mut result = String::from_utf8_lossy(&bytes[..bytes.len().min(8192)]).into_owned();
    if bytes.len() > 8192 {
        result.push_str("\n… (first 8 KiB)");
    }
    Ok(result)
}

pub fn transfer(source: &Path, destination: &Path, moving: bool) -> io::Result<()> {
    let meta = fs::symlink_metadata(source)?;
    if !meta.is_file() && !meta.is_dir() {
        return Err(io::Error::other("Links and special files are not supported."));
    }
    if moving {
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use windows::Win32::Storage::FileSystem::MoveFileW;
            use windows::core::PCWSTR;
            let wide = |path: &Path| path.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();
            let from = wide(source);
            let to = wide(destination);
            return unsafe { MoveFileW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr())) }.map_err(io::Error::other);
        }
        #[cfg(not(windows))]
        {
            // A hard link never replaces an existing name, so a file moves without
            // overwriting anything. Folders, and file systems without hard links, are renamed
            // after checking that the name is free.
            if meta.is_file() {
                match fs::hard_link(source, destination) {
                    Ok(()) => return fs::remove_file(source),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Err(error),
                    Err(_) => {}
                }
            }
            if fs::symlink_metadata(destination).is_ok() {
                return Err(io::Error::from(io::ErrorKind::AlreadyExists));
            }
            return fs::rename(source, destination);
        }
    }
    if !meta.is_file() {
        return Err(io::Error::other("Copy individual files, not folders."));
    }
    let mut input = File::open(source)?;
    let mut output = File::create_new(destination)?;
    let copied = io::copy(&mut input, &mut output).and_then(|_| output.sync_all());
    if copied.is_err() {
        // Leave no partial copy behind.
        drop(output);
        let _ = fs::remove_file(destination);
    }
    copied
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_escape_and_device_names() {
        for name in ["..", "../outside", "C:relative", "a\\b", "NUL.txt", "aux", "file:stream", ""] {
            assert!(child(Path::new("base"), name).is_err());
        }
    }

    #[test]
    fn browse_filter_preview_and_collision_protection() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("kds-browse-{}-{:?}", std::process::id(), std::thread::current().id()));
        fs::create_dir(&root)?;
        let source = root.join("Sample.txt");
        let target = root.join("copy.txt");
        fs::write(&source, vec![b'a'; 20000])?;
        fs::create_dir(root.join("folder"))?;
        transfer(&source, &target, false)?;
        fs::write(&target, b"keep")?;
        assert!(transfer(&source, &target, false).is_err());
        assert!(transfer(&source, &target, true).is_err());
        assert_eq!(fs::read(&target)?, b"keep");
        assert_eq!(summary(&root, &AtomicBool::new(false)), (20004, 2, 0));
        assert_eq!(summary(&root, &AtomicBool::new(true)), (0, 0, 0));
        assert!(preview(&source)?.len() < 8300);
        let (entries, skipped) = list(&root)?;
        assert_eq!(skipped, 0);
        let order = visible(&entries, "", Sort::Size, true);
        assert!(entries[order[0]].dir);
        assert_eq!(visible(&entries, "SAMPLE", Sort::Name, false), vec![order[1]]);
        transfer(&source, &root.join("renamed"), true)?;
        assert!(!source.exists());
        // Folders can be renamed, but never onto an existing name.
        transfer(&root.join("folder"), &root.join("renamed folder"), true)?;
        assert!(root.join("renamed folder").is_dir() && !root.join("folder").exists());
        assert!(transfer(&root.join("renamed folder"), &root.join("renamed"), true).is_err());
        assert!(root.join("renamed").is_file());
        fs::remove_dir_all(root)
    }
}
