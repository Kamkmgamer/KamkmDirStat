use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub fn summary(root: &Path, cancel: &AtomicBool) -> (u64, usize, usize) {
    if cancel.load(Ordering::Relaxed) {
        return (0, 0, 0);
    }
    #[cfg(windows)]
    {
        summary_windows(root, cancel)
    }
    #[cfg(not(windows))]
    {
        summary_portable(root, cancel)
    }
}

#[cfg(windows)]
fn summary_windows(root: &Path, cancel: &AtomicBool) -> (u64, usize, usize) {
    use super::fslist;
    use std::ffi::OsString;
    use std::sync::{Arc, Condvar, Mutex};
    use std::sync::atomic::{AtomicU64, AtomicUsize};

    struct Job {
        parent: Option<Arc<fslist::DirHandle>>,
        name: OsString,
    }

    let root_name = OsString::from(fslist::nt_root(&root.to_string_lossy()));
    let state = Mutex::new((vec![Job { parent: None, name: root_name }], 0usize));
    let wake = Condvar::new();
    let total_bytes = AtomicU64::new(0);
    let total_files = AtomicUsize::new(0);
    let total_errors = AtomicUsize::new(0);

    std::thread::scope(|scope| {
        for _ in 0..fslist::WORKERS {
            scope.spawn(|| {
                let mut buf = fslist::Buffer::new();
                let mut local_bytes = 0u64;
                let mut local_files = 0usize;
                let mut local_errors = 0usize;
                loop {
                    let job = {
                        let mut g = state.lock().unwrap();
                        loop {
                            if cancel.load(Ordering::Relaxed) {
                                g.0.clear();
                                wake.notify_all();
                                break None;
                            }
                            if let Some(j) = g.0.pop() {
                                g.1 += 1;
                                break Some(j);
                            }
                            if g.1 == 0 {
                                wake.notify_all();
                                break None;
                            }
                            g = wake.wait(g).unwrap();
                        }
                    };
                    let Some(job) = job else { break };
                    let next_jobs = if cancel.load(Ordering::Relaxed) {
                        Vec::new()
                    } else {
                        match fslist::open_relative(job.parent.as_ref(), &job.name) {
                            Ok(handle) => {
                                let (bytes, files, subdirs, err) = fslist::read_summary(&handle, &mut buf);
                                local_bytes = local_bytes.saturating_add(bytes);
                                local_files += files;
                                local_errors += usize::from(err.is_some());
                                if subdirs.is_empty() || cancel.load(Ordering::Relaxed) {
                                    Vec::new()
                                } else {
                                    let parent = Arc::new(handle);
                                    subdirs
                                        .into_iter()
                                        .map(|name| Job { parent: Some(parent.clone()), name })
                                        .collect()
                                }
                            }
                            Err(_) => {
                                local_errors += 1;
                                Vec::new()
                            }
                        }
                    };
                    let mut g = state.lock().unwrap();
                    g.1 -= 1;
                    if !next_jobs.is_empty() && !cancel.load(Ordering::Relaxed) {
                        g.0.extend(next_jobs);
                    }
                    if !g.0.is_empty() || g.1 == 0 || cancel.load(Ordering::Relaxed) {
                        wake.notify_all();
                    }
                }
                total_bytes.fetch_add(local_bytes, Ordering::Relaxed);
                total_files.fetch_add(local_files, Ordering::Relaxed);
                total_errors.fetch_add(local_errors, Ordering::Relaxed);
            });
        }
    });

    (
        total_bytes.into_inner(),
        total_files.into_inner(),
        total_errors.into_inner(),
    )
}

#[cfg(not(windows))]
fn summary_portable(root: &Path, cancel: &AtomicBool) -> (u64, usize, usize) {
    use super::fslist;
    use std::sync::{Condvar, Mutex};
    use std::sync::atomic::{AtomicU64, AtomicUsize};

    let device = fslist::device_of(root);
    let state = Mutex::new((vec![root.to_owned()], 0usize));
    let wake = Condvar::new();
    let total_bytes = AtomicU64::new(0);
    let total_files = AtomicUsize::new(0);
    let total_errors = AtomicUsize::new(0);

    std::thread::scope(|scope| {
        for _ in 0..fslist::WORKERS {
            scope.spawn(|| {
                let mut local_bytes = 0u64;
                let mut local_files = 0usize;
                let mut local_errors = 0usize;
                loop {
                    let folder = {
                        let mut g = state.lock().unwrap();
                        loop {
                            if cancel.load(Ordering::Relaxed) {
                                g.0.clear();
                                wake.notify_all();
                                break None;
                            }
                            if let Some(f) = g.0.pop() {
                                g.1 += 1;
                                break Some(f);
                            }
                            if g.1 == 0 {
                                wake.notify_all();
                                break None;
                            }
                            g = wake.wait(g).unwrap();
                        }
                    };
                    let Some(folder) = folder else { break };
                    let mut next_dirs = Vec::new();
                    if !cancel.load(Ordering::Relaxed) {
                        let (entries, error) = fslist::list(&folder, device);
                        local_errors += usize::from(error.is_some());
                        for entry in entries {
                            match entry.kind {
                                fslist::Kind::Dir => next_dirs.push(folder.join(entry.name)),
                                fslist::Kind::File => {
                                    local_bytes = local_bytes.saturating_add(entry.size);
                                    local_files += 1;
                                }
                            }
                        }
                    }
                    let mut g = state.lock().unwrap();
                    g.1 -= 1;
                    if !next_dirs.is_empty() && !cancel.load(Ordering::Relaxed) {
                        g.0.extend(next_dirs);
                    }
                    if !g.0.is_empty() || g.1 == 0 || cancel.load(Ordering::Relaxed) {
                        wake.notify_all();
                    }
                }
                total_bytes.fetch_add(local_bytes, Ordering::Relaxed);
                total_files.fetch_add(local_files, Ordering::Relaxed);
                total_errors.fetch_add(local_errors, Ordering::Relaxed);
            });
        }
    });

    (
        total_bytes.into_inner(),
        total_files.into_inner(),
        total_errors.into_inner(),
    )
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
    #[cfg(windows)]
    {
        list_windows(path)
    }
    #[cfg(not(windows))]
    {
        list_portable(path)
    }
}

#[cfg(windows)]
fn list_windows(path: &Path) -> io::Result<(Vec<Entry>, usize)> {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_LIST_DIRECTORY, FileFullDirectoryInfo, GetFileInformationByHandleEx, SYNCHRONIZE,
    };

    const WINDOWS_TO_UNIX_EPOCH_100NS: i64 = 116_444_736_000_000_000;
    const BUFFER_SIZE: usize = 64 << 10;

    fn win_error(e: windows::core::Error) -> io::Error {
        let code = e.code().0 as u32;
        if code & 0xFFFF_0000 == 0x8007_0000 {
            io::Error::from_raw_os_error((code & 0xFFFF) as i32)
        } else {
            io::Error::other(e.message())
        }
    }

    fn decode_name(raw_name: &[u8], utf16_buf: &mut Vec<u16>) -> Option<Box<str>> {
        let name_len = raw_name.len() / 2;
        if name_len <= 260 {
            let mut stack = [0u8; 260];
            let mut all_ascii = true;
            for (i, pair) in raw_name.chunks_exact(2).enumerate() {
                if pair[1] == 0 && pair[0] < 0x80 {
                    stack[i] = pair[0];
                } else {
                    all_ascii = false;
                    break;
                }
            }
            if all_ascii {
                let s = std::str::from_utf8(&stack[..name_len]).ok()?;
                return Some(Box::<str>::from(s));
            }
        }
        utf16_buf.clear();
        utf16_buf.extend(
            raw_name
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]])),
        );
        String::from_utf16(utf16_buf).ok().map(String::into_boxed_str)
    }

    let dir_file = OpenOptions::new()
        .read(true)
        .access_mode((FILE_LIST_DIRECTORY | SYNCHRONIZE).0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(path)?;
    let handle = HANDLE(dir_file.as_raw_handle());

    let mut raw_buf = vec![0u64; BUFFER_SIZE / 8];
    let mut utf16_buf: Vec<u16> = Vec::with_capacity(256);
    let mut entries = Vec::new();
    let mut skipped = 0usize;
    let mut first_batch = true;

    loop {
        let res = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileFullDirectoryInfo,
                raw_buf.as_mut_ptr() as *mut _,
                BUFFER_SIZE as u32,
            )
        };
        if let Err(e) = res {
            let code = e.code();
            if code == ERROR_NO_MORE_FILES.to_hresult()
                || (first_batch && code == ERROR_FILE_NOT_FOUND.to_hresult())
            {
                break;
            }
            if first_batch {
                return Err(win_error(e));
            }
            skipped += 1;
            break;
        }
        first_batch = false;

        // SAFETY: `raw_buf` is `BUFFER_SIZE` bytes of initialized `u64`s.
        let bytes: &[u8] =
            unsafe { std::slice::from_raw_parts(raw_buf.as_ptr() as *const u8, BUFFER_SIZE) };
        let mut offset = 0usize;
        while offset + 68 <= bytes.len() {
            let e = &bytes[offset..];
            let next = u32::from_le_bytes(e[0..4].try_into().unwrap()) as usize;
            let attrs = u32::from_le_bytes(e[56..60].try_into().unwrap());
            let name_len = u32::from_le_bytes(e[60..64].try_into().unwrap()) as usize / 2;
            if 68 + 2 * name_len > e.len() {
                break;
            }
            let raw_name = &e[68..68 + 2 * name_len];
            let is_dot = (name_len == 1 && raw_name == [b'.', 0])
                || (name_len == 2 && raw_name == [b'.', 0, b'.', 0]);
            if !is_dot {
                match decode_name(raw_name, &mut utf16_buf) {
                    None => {
                        skipped += 1;
                    }
                    Some(name) => {
                        if attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                            match fs::metadata(path.join(name.as_ref())) {
                                Ok(meta) if meta.is_dir() || meta.is_file() => {
                                    let dir = meta.is_dir();
                                    entries.push(Entry {
                                        name,
                                        dir,
                                        size: if dir { 0 } else { meta.len() },
                                        modified: meta
                                            .modified()
                                            .ok()
                                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                                            .map(|t| t.as_secs() as i64),
                                    });
                                }
                                _ => {
                                    skipped += 1;
                                }
                            }
                        } else {
                            let dir = attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
                            let size = if dir {
                                0
                            } else {
                                u64::from_le_bytes(e[40..48].try_into().unwrap())
                            };
                            let last_write = i64::from_le_bytes(e[24..32].try_into().unwrap());
                            let modified = (last_write >= WINDOWS_TO_UNIX_EPOCH_100NS)
                                .then(|| (last_write - WINDOWS_TO_UNIX_EPOCH_100NS) / 10_000_000);
                            entries.push(Entry {
                                name,
                                dir,
                                size,
                                modified,
                            });
                        }
                    }
                }
            }
            if next == 0 {
                break;
            }
            offset += next;
        }
    }

    Ok((entries, skipped))
}

#[cfg(not(windows))]
fn list_portable(path: &Path) -> io::Result<(Vec<Entry>, usize)> {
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
    let trimmed = query.trim();
    let mut indices: Vec<usize> = if trimmed.is_empty() {
        (0..entries.len()).collect()
    } else if trimmed.is_ascii() {
        let needle = trimmed.as_bytes();
        let nlen = needle.len();
        (0..entries.len())
            .filter(|&index| {
                entries[index]
                    .name
                    .as_bytes()
                    .windows(nlen)
                    .any(|w| w.eq_ignore_ascii_case(needle))
            })
            .collect()
    } else {
        let query_lower = trimmed.to_lowercase();
        (0..entries.len())
            .filter(|&index| entries[index].name.to_lowercase().contains(&query_lower))
            .collect()
    };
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
    fn browse_filter_preview_and_summary() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("kds-browse-{}-{:?}", std::process::id(), std::thread::current().id()));
        fs::create_dir(&root)?;
        let source = root.join("Sample.txt");
        let target = root.join("copy.txt");
        fs::write(&source, vec![b'a'; 20000])?;
        fs::create_dir(root.join("folder"))?;
        fs::write(&target, b"keep")?;
        assert_eq!(summary(&root, &AtomicBool::new(false)), (20004, 2, 0));
        assert_eq!(summary(&root, &AtomicBool::new(true)), (0, 0, 0));
        assert!(preview(&source)?.len() < 8300);
        let (entries, skipped) = list(&root)?;
        assert_eq!(skipped, 0);
        let order = visible(&entries, "", Sort::Size, true);
        assert!(entries[order[0]].dir);
        assert_eq!(visible(&entries, "SAMPLE", Sort::Name, false), vec![order[1]]);
        fs::remove_dir_all(root)
    }
}
