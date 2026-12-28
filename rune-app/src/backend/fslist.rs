//! Lists the folders of this computer for scans, ported from `internal/fslist`.
//!
//! Sizes are file sizes, as in Explorer. Links, junctions and volumes mounted in a folder
//! are left out, so nothing is reached twice through them. On Windows other reparse
//! points, such as OneDrive placeholders and deduplicated files, count as ordinary files
//! and folders. On other systems only regular files and folders on the same device are
//! listed.

use std::ffi::OsString;
use std::io;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
}

/// One item of a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: OsString,
    pub kind: Kind,
    pub size: u64,
}

/// How many folders to list at once. More mostly contend inside the file system on Windows.
#[cfg_attr(windows, allow(dead_code))]
pub const WORKERS: usize = 8;

/// An I/O error whose message is worded as the Go app words it: no " (os error N)" suffix
/// and, on Unix, the failing operation and path first ("open /x: permission denied").
pub fn error_message(e: &io::Error) -> String {
    crate::backend::ntfs::os_text(e)
}

#[cfg(unix)]
pub use unix::*;
#[cfg(windows)]
pub use win::*;

#[cfg(unix)]
mod unix {
    use super::{Entry, Kind};
    use std::fs;
    use std::io;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    /// Lists a folder, skipping symbolic links, anything that is not a regular file or a
    /// folder, and other file systems mounted inside the one `device` is on. A read error
    /// part way returns what was listed so far with the error.
    pub fn list(dir: &Path, device: u64) -> (Vec<Entry>, Option<io::Error>) {
        let rd = match fs::read_dir(dir) {
            Ok(rd) => rd,
            Err(e) => return (Vec::new(), Some(go_error("open", dir, e))),
        };
        let mut entries = Vec::new();
        for item in rd {
            let item = match item {
                Ok(item) => item,
                Err(e) => return (entries, Some(go_error("readdirent", dir, e))),
            };
            if item.file_type().map(|t| t.is_symlink()).unwrap_or(false) {
                continue;
            }
            // DirEntry::metadata does not follow links (lstat).
            let Ok(info) = item.metadata() else {
                continue; // removed since the folder was listed
            };
            if info.is_dir() {
                if info.dev() != device {
                    continue;
                }
                entries.push(Entry { name: item.file_name(), kind: Kind::Dir, size: 0 });
            } else if info.file_type().is_file() {
                entries.push(Entry { name: item.file_name(), kind: Kind::File, size: info.len() });
            }
        }
        (entries, None)
    }

    /// The file system `path` is on, for [`list`].
    pub fn device_of(path: &Path) -> u64 {
        fs::metadata(path).map(|m| m.dev()).unwrap_or(0)
    }

    /// Words an error as Go's `*PathError` does: "open /x: permission denied".
    fn go_error(op: &str, dir: &Path, e: io::Error) -> io::Error {
        let mut msg = crate::backend::ntfs::os_text(&e);
        if let Some(first) = msg.get(..1) {
            let lower = first.to_lowercase();
            msg.replace_range(..1, &lower);
        }
        io::Error::new(e.kind(), format!("{op} {}: {msg}", dir.display()))
    }
}

#[cfg(windows)]
mod win {
    use super::{Entry, Kind};
    use std::ffi::OsString;
    use std::io;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::Path;
    use std::sync::Arc;
    use windows::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows::Wdk::Storage::FileSystem::{
        FILE_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_FOR_BACKUP_INTENT,
        FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
    };
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, HANDLE, OBJ_CASE_INSENSITIVE,
        RtlNtStatusToDosError, UNICODE_STRING,
    };
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAGS_AND_ATTRIBUTES,
        FILE_LIST_DIRECTORY, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FIND_FIRST_EX_LARGE_FETCH, FileFullDirectoryInfo, FindClose, FindExInfoBasic,
        FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, GetFileInformationByHandleEx,
        SYNCHRONIZE, WIN32_FIND_DATAW,
    };
    use windows::Win32::System::IO::IO_STATUS_BLOCK;
    use windows::core::PCWSTR;

    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
    const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;

    fn is_link(attrs: u32, tag: u32) -> bool {
        attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
            && (tag == IO_REPARSE_TAG_MOUNT_POINT || tag == IO_REPARSE_TAG_SYMLINK)
    }

    fn win_error(e: windows::core::Error) -> io::Error {
        // HRESULT_FROM_WIN32 codes carry the Win32 error in the low word.
        let code = e.code().0 as u32;
        if code & 0xFFFF_0000 == 0x8007_0000 {
            io::Error::from_raw_os_error((code & 0xFFFF) as i32)
        } else {
            io::Error::other(e.message())
        }
    }

    /// Lists a folder with FindFirstFileEx, which returns sizes, attributes and reparse tags
    /// in large batches. Junctions, mounted volumes and symbolic links are skipped. Other
    /// reparse points, such as OneDrive placeholders and deduplicated files, count as
    /// ordinary files and folders.
    #[allow(dead_code)] // the walk reads folders through handles; kept for other callers
    pub fn list(dir: &Path, _device: u64) -> (Vec<Entry>, Option<io::Error>) {
        let mut pattern: Vec<u16> = long_path(&dir.join("*").to_string_lossy()).encode_utf16().collect();
        pattern.push(0);
        let mut data = WIN32_FIND_DATAW::default();
        let h = unsafe {
            FindFirstFileExW(
                PCWSTR(pattern.as_ptr()),
                FindExInfoBasic,
                &mut data as *mut _ as *mut _,
                FindExSearchNameMatch,
                None,
                FIND_FIRST_EX_LARGE_FETCH,
            )
        };
        let h = match h {
            Ok(h) => h,
            Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => return (Vec::new(), None),
            Err(e) => return (Vec::new(), Some(win_error(e))),
        };
        let mut entries = Vec::new();
        let result = loop {
            let len = data.cFileName.iter().position(|&c| c == 0).unwrap_or(data.cFileName.len());
            let units = &data.cFileName[..len];
            if !is_dot(units) && !is_link(data.dwFileAttributes, data.dwReserved0) {
                let name = OsString::from_wide(units);
                if data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
                    entries.push(Entry { name, kind: Kind::Dir, size: 0 });
                } else {
                    let size = (u64::from(data.nFileSizeHigh) << 32) | u64::from(data.nFileSizeLow);
                    entries.push(Entry { name, kind: Kind::File, size });
                }
            }
            if let Err(e) = unsafe { FindNextFileW(h, &mut data) } {
                if e.code() == ERROR_NO_MORE_FILES.to_hresult() {
                    break None;
                }
                break Some(win_error(e));
            }
        };
        unsafe {
            let _ = FindClose(h);
        }
        (entries, result)
    }

    fn is_dot(units: &[u16]) -> bool {
        units == [b'.' as u16] || units == [b'.' as u16, b'.' as u16]
    }

    /// Adds the `\\?\` prefix so paths longer than 260 characters work.
    pub fn long_path(p: &str) -> String {
        if p.starts_with(r"\\?\") {
            p.to_string()
        } else if let Some(rest) = p.strip_prefix(r"\\") {
            format!(r"\\?\UNC\{rest}")
        } else {
            format!(r"\\?\{p}")
        }
    }

    /// Not needed on Windows, where listings recognise mounted volumes themselves.
    #[allow(dead_code)]
    pub fn device_of(_path: &Path) -> u64 {
        0
    }

    // Opening each folder by its full path makes Windows look up every folder along the
    // way. A walk that opens each folder relative to its parent's open handle instead, and
    // reads its entries in large batches, takes roughly half the time.

    const BUFFER_SIZE: usize = 64 << 10;

    /// An 8-byte aligned buffer for [`read`], as Windows requires, plus a reusable UTF-16
    /// scratch buffer for decoding entry names.
    pub struct Buffer {
        raw: Vec<u64>,
        units: Vec<u16>,
    }

    impl Buffer {
        pub fn new() -> Self {
            Buffer {
                raw: vec![0u64; BUFFER_SIZE / 8],
                units: Vec::with_capacity(256),
            }
        }
    }

    impl Default for Buffer {
        fn default() -> Self {
            Self::new()
        }
    }

    /// An open folder. It is closed when the last reference is dropped, so a parent held by
    /// its subfolders' jobs stays open until all of them have been opened.
    #[derive(Debug)]
    pub struct DirHandle(HANDLE);

    // SAFETY: a directory handle may be used and closed from any thread.
    unsafe impl Send for DirHandle {}
    unsafe impl Sync for DirHandle {}

    impl Drop for DirHandle {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    /// The name to give [`open_relative`], with no parent, for the folder at `path`.
    pub fn nt_root(path: &str) -> String {
        let lp = long_path(path);
        format!(r"\??\{}", lp.strip_prefix(r"\\?\").unwrap_or(&lp))
    }

    /// Opens the folder called `name` inside the open folder `root`, or the folder
    /// [`nt_root`] names when `root` is None.
    pub fn open_relative(root: Option<&Arc<DirHandle>>, name: &std::ffi::OsStr) -> io::Result<DirHandle> {
        let mut stack = [0u16; 260];
        let mut heap: Vec<u16> = Vec::new();
        let mut len = 0usize;
        for u in name.encode_wide() {
            if heap.is_empty() {
                if len < stack.len() {
                    stack[len] = u;
                    len += 1;
                } else {
                    heap.reserve(stack.len() + 64);
                    heap.extend_from_slice(&stack);
                    heap.push(u);
                }
            } else {
                heap.push(u);
            }
        }
        let (ptr, units_len) = if heap.is_empty() {
            (stack.as_mut_ptr(), len)
        } else {
            (heap.as_mut_ptr(), heap.len())
        };
        let bytes = units_len * 2;
        if bytes > u16::MAX as usize - 2 {
            return Err(io::Error::from_raw_os_error(206)); // ERROR_FILENAME_EXCED_RANGE
        }
        let us = UNICODE_STRING {
            Length: bytes as u16,
            MaximumLength: bytes as u16,
            Buffer: windows::core::PWSTR(ptr),
        };
        let oa = OBJECT_ATTRIBUTES {
            Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: root.map(|r| r.0).unwrap_or_default(),
            ObjectName: &us,
            Attributes: OBJ_CASE_INSENSITIVE,
            ..Default::default()
        };
        let mut h = HANDLE::default();
        let mut iosb = IO_STATUS_BLOCK::default();
        let status = unsafe {
            NtCreateFile(
                &mut h,
                FILE_LIST_DIRECTORY | SYNCHRONIZE,
                &oa,
                &mut iosb,
                None,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                FILE_OPEN,
                FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_FOR_BACKUP_INTENT,
                None,
                0,
            )
        };
        if status.is_err() {
            // "Access is denied." rather than an NTSTATUS code
            let code = unsafe { RtlNtStatusToDosError(status) };
            return Err(io::Error::from_raw_os_error(code as i32));
        }
        Ok(DirHandle(h))
    }

    /// Reads an open folder's entries in batches. Junctions, mounted volumes and symbolic
    /// links are left out, as in [`list`].
    pub fn read(h: &DirHandle, buf: &mut Buffer) -> (Vec<Entry>, Option<io::Error>) {
        let mut entries = Vec::new();
        loop {
            let res = unsafe {
                GetFileInformationByHandleEx(
                    h.0,
                    FileFullDirectoryInfo,
                    buf.raw.as_mut_ptr() as *mut _,
                    BUFFER_SIZE as u32,
                )
            };
            if let Err(e) = res {
                if e.code() == ERROR_NO_MORE_FILES.to_hresult() {
                    return (entries, None);
                }
                return (entries, Some(win_error(e)));
            }
            // SAFETY: `buf.raw` is BUFFER_SIZE bytes of initialised u64s and disjoint from `buf.units`.
            let b: &[u8] = unsafe { std::slice::from_raw_parts(buf.raw.as_ptr() as *const u8, BUFFER_SIZE) };
            parse_full_dir_info_with(b, &mut entries, &mut buf.units);
        }
    }

    /// Reads an open folder's entries in batches, summing regular file sizes inline without
    /// allocating names for files and returning only subfolder names.
    pub fn read_summary(h: &DirHandle, buf: &mut Buffer) -> (u64, usize, Vec<OsString>, Option<io::Error>) {
        let mut bytes = 0u64;
        let mut files = 0usize;
        let mut subdirs = Vec::new();
        loop {
            let res = unsafe {
                GetFileInformationByHandleEx(
                    h.0,
                    FileFullDirectoryInfo,
                    buf.raw.as_mut_ptr() as *mut _,
                    BUFFER_SIZE as u32,
                )
            };
            if let Err(e) = res {
                if e.code() == ERROR_NO_MORE_FILES.to_hresult() {
                    return (bytes, files, subdirs, None);
                }
                return (bytes, files, subdirs, Some(win_error(e)));
            }
            // SAFETY: `buf.raw` is BUFFER_SIZE bytes of initialised u64s and disjoint from `buf.units`.
            let b: &[u8] = unsafe { std::slice::from_raw_parts(buf.raw.as_ptr() as *const u8, BUFFER_SIZE) };
            parse_full_dir_summary(b, &mut bytes, &mut files, &mut subdirs, &mut buf.units);
        }
    }

    fn parse_full_dir_summary(
        b: &[u8],
        bytes: &mut u64,
        files: &mut usize,
        subdirs: &mut Vec<OsString>,
        units: &mut Vec<u16>,
    ) {
        let u32_at = |e: &[u8], i: usize| u32::from_le_bytes(e[i..i + 4].try_into().unwrap());
        let mut offset = 0usize;
        while offset + 68 <= b.len() {
            let e = &b[offset..];
            let next = u32_at(e, 0) as usize;
            let attrs = u32_at(e, 56);
            let name_len = u32_at(e, 60) as usize / 2;
            if 68 + 2 * name_len > e.len() {
                break;
            }
            let tag = u32_at(e, 64);
            if !is_link(attrs, tag) {
                let raw_name = &e[68..68 + 2 * name_len];
                let dot = (name_len == 1 && raw_name == [b'.', 0])
                    || (name_len == 2 && raw_name == [b'.', 0, b'.', 0]);
                if !dot {
                    if attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
                        units.clear();
                        units.extend(raw_name.chunks_exact(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]])));
                        subdirs.push(OsString::from_wide(units));
                    } else {
                        let size = u64::from_le_bytes(e[40..48].try_into().unwrap());
                        *bytes = bytes.saturating_add(size);
                        *files += 1;
                    }
                }
            }
            if next == 0 {
                break;
            }
            offset += next;
        }
    }

    /// Parses FILE_FULL_DIR_INFO records: next offset, then size at 40, attributes at 56,
    /// name length at 60, the reparse tag (in the EA size field) at 64 and the name at 68.
    pub(crate) fn parse_full_dir_info(b: &[u8], entries: &mut Vec<Entry>) {
        let mut units = Vec::new();
        parse_full_dir_info_with(b, entries, &mut units);
    }

    fn parse_full_dir_info_with(b: &[u8], entries: &mut Vec<Entry>, units: &mut Vec<u16>) {
        let u32_at = |e: &[u8], i: usize| u32::from_le_bytes(e[i..i + 4].try_into().unwrap());
        let mut offset = 0usize;
        while offset + 68 <= b.len() {
            let e = &b[offset..];
            let next = u32_at(e, 0) as usize;
            let attrs = u32_at(e, 56);
            let name_len = u32_at(e, 60) as usize / 2;
            if 68 + 2 * name_len > e.len() {
                break;
            }
            let tag = u32_at(e, 64);
            if !is_link(attrs, tag) {
                let raw_name = &e[68..68 + 2 * name_len];
                let dot = (name_len == 1 && raw_name == [b'.', 0])
                    || (name_len == 2 && raw_name == [b'.', 0, b'.', 0]);
                if !dot {
                    units.clear();
                    units.extend(
                        raw_name
                            .chunks_exact(2)
                            .map(|pair| u16::from_le_bytes([pair[0], pair[1]])),
                    );
                    let name = OsString::from_wide(units);
                    if attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
                        entries.push(Entry { name, kind: Kind::Dir, size: 0 });
                    } else {
                        let size = u64::from_le_bytes(e[40..48].try_into().unwrap());
                        entries.push(Entry { name, kind: Kind::File, size });
                    }
                }
            }
            if next == 0 {
                break;
            }
            offset += next;
        }
    }
}

#[cfg(not(any(unix, windows)))]
pub fn list(dir: &std::path::Path, _device: u64) -> (Vec<Entry>, Option<io::Error>) {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) => return (Vec::new(), Some(e)),
    };
    let mut entries = Vec::new();
    for item in rd.flatten() {
        let Ok(info) = std::fs::symlink_metadata(item.path()) else { continue };
        if info.is_dir() {
            entries.push(Entry { name: item.file_name(), kind: Kind::Dir, size: 0 });
        } else if info.is_file() {
            entries.push(Entry { name: item.file_name(), kind: Kind::File, size: info.len() });
        }
    }
    (entries, None)
}

#[cfg(not(any(unix, windows)))]
pub fn device_of(_path: &std::path::Path) -> u64 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    /// A temporary folder removed when dropped.
    pub(crate) struct TempDir(pub PathBuf);

    impl TempDir {
        pub fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static N: AtomicUsize = AtomicUsize::new(0);
            let p = std::env::temp_dir().join(format!(
                "kds-fslist-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            TempDir(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Makes a symbolic link to a folder where the system allows it.
    pub(crate) fn symlink_dir(target: &Path, link: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link)
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_dir(target, link)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (target, link);
            Err(io::Error::other("no links"))
        }
    }

    /// A file, a folder and, where the system allows making one, a link to the folder,
    /// which listings must leave out.
    fn test_folder() -> (TempDir, Vec<Entry>) {
        let dir = TempDir::new("list");
        std::fs::write(dir.0.join("file.txt"), b"hello").unwrap();
        std::fs::create_dir(dir.0.join("sub")).unwrap();
        std::fs::write(dir.0.join("sub").join("inner"), vec![0u8; 100]).unwrap();
        if let Err(e) = symlink_dir(&dir.0.join("sub"), &dir.0.join("link")) {
            eprintln!("no symbolic link in this test: {e}");
        }
        let want = vec![
            Entry { name: "file.txt".into(), kind: Kind::File, size: 5 },
            Entry { name: "sub".into(), kind: Kind::Dir, size: 0 },
        ];
        (dir, want)
    }

    fn sorted(mut entries: Vec<Entry>) -> Vec<Entry> {
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        entries
    }

    #[test]
    fn list_skips_links() {
        let (dir, want) = test_folder();
        let (got, err) = list(&dir.0, device_of(&dir.0));
        assert!(err.is_none(), "{err:?}");
        assert_eq!(sorted(got), want);
        let (_, err) = list(&dir.0.join("missing"), device_of(&dir.0));
        assert!(err.is_some(), "a missing folder was listed");
    }

    #[cfg(windows)]
    #[test]
    fn long_path_and_nt_root() {
        for (input, want) in [
            (r"C:\Users", r"\\?\C:\Users"),
            (r"\\server\share", r"\\?\UNC\server\share"),
            (r"\\?\C:\already", r"\\?\C:\already"),
        ] {
            assert_eq!(long_path(input), want);
        }
        assert_eq!(nt_root(r"C:\Users"), r"\??\C:\Users");
    }

    /// Reading a folder through its handle must find what `list` finds, and a subfolder
    /// opens by its name alone inside its parent.
    #[cfg(windows)]
    #[test]
    fn open_relative_and_read() {
        use std::sync::Arc;
        let (dir, want) = test_folder();
        let h = open_relative(None, nt_root(&dir.0.to_string_lossy()).as_ref()).unwrap();
        let mut buf = Buffer::new();
        let (got, err) = read(&h, &mut buf);
        assert!(err.is_none(), "{err:?}");
        assert_eq!(sorted(got), want);
        let parent = Arc::new(h);
        let sub = open_relative(Some(&parent), "sub".as_ref()).unwrap();
        drop(parent); // closes the parent: its one subfolder is open
        let (inner, err) = read(&sub, &mut buf);
        assert!(err.is_none(), "{err:?}");
        assert_eq!(inner, vec![Entry { name: "inner".into(), kind: Kind::File, size: 100 }]);
        let missing = open_relative(None, nt_root(&dir.0.join("missing").to_string_lossy()).as_ref());
        assert!(missing.is_err());
    }

    /// OneDrive placeholders and deduplicated files are reparse points too, but only
    /// junctions, mount points and symbolic links are left out.
    #[cfg(windows)]
    #[test]
    fn full_dir_info_keeps_other_reparse_points() {
        fn record(name: &str, attrs: u32, tag: u32, size: u64, last: bool) -> Vec<u8> {
            let units: Vec<u16> = name.encode_utf16().collect();
            let len = (68 + 2 * units.len() + 7) & !7;
            let mut r = vec![0u8; len];
            if !last {
                r[0..4].copy_from_slice(&(len as u32).to_le_bytes());
            }
            r[40..48].copy_from_slice(&size.to_le_bytes());
            r[56..60].copy_from_slice(&attrs.to_le_bytes());
            r[60..64].copy_from_slice(&((units.len() * 2) as u32).to_le_bytes());
            r[64..68].copy_from_slice(&tag.to_le_bytes());
            for (i, u) in units.iter().enumerate() {
                r[68 + 2 * i..70 + 2 * i].copy_from_slice(&u.to_le_bytes());
            }
            r
        }
        const REPARSE: u32 = 0x400;
        const DIRECTORY: u32 = 0x10;
        let mut b = Vec::new();
        b.extend(record(".", DIRECTORY, 0, 0, false));
        b.extend(record("..", DIRECTORY, 0, 0, false));
        b.extend(record("junction", DIRECTORY | REPARSE, 0xA000_0003, 0, false));
        b.extend(record("symlink", REPARSE, 0xA000_000C, 0, false));
        b.extend(record("onedrive.docx", REPARSE, 0x9000_601A, 1234, false)); // cloud file
        b.extend(record("dedup.vhd", REPARSE, 0x8000_0013, 999, false)); // deduplicated
        b.extend(record("Cloud folder", DIRECTORY | REPARSE, 0x9000_301A, 0, false));
        b.extend(record("plain.txt", 0x20, 0, 7, true));
        b.resize(b.len() + 256, 0);
        let mut got = Vec::new();
        parse_full_dir_info(&b, &mut got);
        let names: Vec<_> = got.iter().map(|e| e.name.to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["onedrive.docx", "dedup.vhd", "Cloud folder", "plain.txt"]);
        assert_eq!(got[0].size, 1234);
        assert_eq!(got[2].kind, Kind::Dir);
    }
}

#[cfg(test)]
pub(crate) use tests::{TempDir, symlink_dir};
