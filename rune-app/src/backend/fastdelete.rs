//! Deletes a folder on Windows many files at a time.
//!
//! Deleting a file on Windows takes an open, a "delete on close" request and a close, and
//! most of that time is spent waiting on the file system and on antivirus scanners, not on
//! the processor. std's `remove_dir_all` does one file at a time. This does the same work
//! from every core at once, which is several times faster on a folder of many small files
//! such as node_modules.
//!
//! It is as careful as std: every folder is opened relative to its parent's open handle and
//! never by its full path, links and junctions are opened as themselves
//! (`FILE_OPEN_REPARSE_POINT`) and deleted without looking inside, and a folder is checked
//! again after it is opened, so one that is swapped for a junction while this runs is not
//! followed. Each file is deleted with POSIX semantics, so its name is gone at once and
//! its folder can be removed right after, even while a scanner still has the file open.
//! Read-only files are deleted too.
//!
//! What this cannot remove (an older Windows, a file system without POSIX deletes, a file
//! in use) is left for the caller's slower way to finish.

use rayon::prelude::*;
use std::cell::RefCell;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows::Wdk::Storage::FileSystem::{
    FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_FOR_BACKUP_INTENT, FILE_OPEN_REPARSE_POINT,
    FILE_SYNCHRONOUS_IO_NONALERT, NTCREATEFILE_CREATE_OPTIONS, NtCreateFile,
};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_NO_MORE_FILES, HANDLE, OBJ_CASE_INSENSITIVE, RtlNtStatusToDosError, UNICODE_STRING,
};
use windows::Win32::Storage::FileSystem::{
    DELETE, FILE_ACCESS_RIGHTS, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO,
    FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO_EX, FILE_DISPOSITION_INFO_EX_FLAGS, FILE_FLAGS_AND_ATTRIBUTES, FILE_LIST_DIRECTORY,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileAttributeTagInfo,
    FileDispositionInfoEx, FileFullDirectoryInfo, GetFileInformationByHandleEx, SYNCHRONIZE,
    SetFileInformationByHandle,
};
use windows::Win32::System::IO::IO_STATUS_BLOCK;

const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
const BUFFER_SIZE: usize = 64 << 10;

/// A junction, a mounted volume or a symbolic link: deleted as itself, never looked into.
/// Other reparse points (OneDrive placeholders, deduplicated files) are ordinary folders.
fn is_link(attrs: u32, tag: u32) -> bool {
    attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 && (tag == IO_REPARSE_TAG_MOUNT_POINT || tag == IO_REPARSE_TAG_SYMLINK)
}

struct Handle(HANDLE);

// SAFETY: a file handle may be used and closed from any thread.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn win_error(e: windows::core::Error) -> io::Error {
    let code = e.code().0 as u32;
    if code & 0xFFFF_0000 == 0x8007_0000 {
        io::Error::from_raw_os_error((code & 0xFFFF) as i32)
    } else {
        io::Error::other(e.message())
    }
}

/// Opens `name` inside the open folder `parent` (or the NT path `name` when there is none),
/// as itself if it is a link.
fn open(parent: Option<&Handle>, name: &[u16], access: FILE_ACCESS_RIGHTS, options: NTCREATEFILE_CREATE_OPTIONS) -> io::Result<Handle> {
    let bytes = name.len() * 2;
    if bytes > u16::MAX as usize - 2 {
        return Err(io::Error::from_raw_os_error(206)); // ERROR_FILENAME_EXCED_RANGE
    }
    let us = UNICODE_STRING { Length: bytes as u16, MaximumLength: bytes as u16, Buffer: windows::core::PWSTR(name.as_ptr() as *mut u16) };
    let oa = OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent.map(|p| p.0).unwrap_or_default(),
        ObjectName: &us,
        Attributes: OBJ_CASE_INSENSITIVE,
        ..Default::default()
    };
    let mut h = HANDLE::default();
    let mut iosb = IO_STATUS_BLOCK::default();
    let status = unsafe {
        NtCreateFile(
            &mut h,
            access | SYNCHRONIZE,
            &oa,
            &mut iosb,
            None,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            options | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_FOR_BACKUP_INTENT,
            None,
            0,
        )
    };
    if status.is_err() {
        let code = unsafe { RtlNtStatusToDosError(status) };
        return Err(io::Error::from_raw_os_error(code as i32));
    }
    Ok(Handle(h))
}

/// Deletes an open file or folder: its name goes at once, its space when the last handle
/// to it closes.
fn delete_open(h: &Handle) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_INFO_EX_FLAGS(
            FILE_DISPOSITION_FLAG_DELETE.0 | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS.0 | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE.0,
        ),
    };
    unsafe {
        SetFileInformationByHandle(
            h.0,
            FileDispositionInfoEx,
            &info as *const _ as *const _,
            std::mem::size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    }
    .map_err(win_error)
}

/// The attributes and reparse tag of an open file or folder.
fn attributes(h: &Handle) -> io::Result<(u32, u32)> {
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            h.0,
            FileAttributeTagInfo,
            &mut info as *mut _ as *mut _,
            std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    }
    .map_err(win_error)?;
    Ok((info.FileAttributes, info.ReparseTag))
}

thread_local! {
    static BUF: RefCell<Vec<u64>> = RefCell::new(vec![0u64; BUFFER_SIZE / 8]);
}

/// Every entry of one folder, with all UTF-16 names packed into a single flat slab.
struct DirItems {
    names: Vec<u16>,
    /// `(name_start, name_len, attrs, tag)`
    entries: Vec<(u32, u16, u32, u32)>,
}

/// Every entry of an open folder, links included. The thread-local buffer is borrowed only
/// for the duration of this call and dropped before callers recurse into Rayon tasks.
fn read_all(h: &Handle) -> io::Result<DirItems> {
    BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        let mut out = DirItems { names: Vec::new(), entries: Vec::new() };
        loop {
            let res = unsafe {
                GetFileInformationByHandleEx(
                    h.0,
                    FileFullDirectoryInfo,
                    buf.as_mut_ptr() as *mut _,
                    BUFFER_SIZE as u32,
                )
            };
            if let Err(e) = res {
                if e.code() == ERROR_NO_MORE_FILES.to_hresult() {
                    return Ok(out);
                }
                return Err(win_error(e));
            }
            // SAFETY: the buffer is BUFFER_SIZE bytes of initialised u64s.
            let b: &[u8] = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, BUFFER_SIZE) };
            parse(b, &mut out);
        }
    })
}

/// FILE_FULL_DIR_INFO records: next offset, attributes at 56, name length at 60, the reparse
/// tag (in the EA size field) at 64 and the name at 68.
fn parse(b: &[u8], out: &mut DirItems) {
    let u32_at = |e: &[u8], i: usize| u32::from_le_bytes(e[i..i + 4].try_into().unwrap());
    let mut offset = 0usize;
    while offset + 68 <= b.len() {
        let e = &b[offset..];
        let next = u32_at(e, 0) as usize;
        let name_len = u32_at(e, 60) as usize / 2;
        if 68 + 2 * name_len > e.len() {
            break;
        }
        let raw_name = &e[68..68 + 2 * name_len];
        let dot = (name_len == 1 && raw_name == [b'.', 0])
            || (name_len == 2 && raw_name == [b'.', 0, b'.', 0]);
        if !dot && name_len <= u16::MAX as usize {
            if let Ok(start) = u32::try_from(out.names.len()) {
                out.names.extend(
                    raw_name
                        .chunks_exact(2)
                        .map(|pair| u16::from_le_bytes([pair[0], pair[1]])),
                );
                out.entries.push((start, name_len as u16, u32_at(e, 56), u32_at(e, 64)));
            }
        }
        if next == 0 {
            break;
        }
        offset += next;
    }
}

/// The first thing that could not be deleted, for the caller's message.
struct Failure(Mutex<Option<io::Error>>);

impl Failure {
    fn note(&self, e: io::Error) {
        if let Ok(mut f) = self.0.lock()
            && f.is_none()
        {
            *f = Some(e);
        }
    }
}

/// Empties the open folder `dir`, its subfolders in parallel, and deletes it.
fn remove_open_dir(dir: &Handle, cancel: &AtomicBool, failed: &Failure) {
    let items = match read_all(dir) {
        Ok(items) => items,
        Err(e) => return failed.note(e),
    };
    let names = &items.names;
    items.entries.par_iter().for_each(|&(start, len, attrs, tag)| {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let name = &names[start as usize..start as usize + len as usize];
        let folder = attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0 && !is_link(attrs, tag);
        if folder {
            match open(Some(dir), name, DELETE | FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES, FILE_DIRECTORY_FILE) {
                Ok(sub) => remove_checked(&sub, cancel, failed),
                Err(e) => failed.note(e),
            }
        } else {
            // A file, or a link deleted as itself. NON_DIRECTORY_FILE would refuse a link to
            // a folder, so it is only asked for files.
            let options = if attrs & FILE_ATTRIBUTE_DIRECTORY.0 == 0 { FILE_NON_DIRECTORY_FILE } else { NTCREATEFILE_CREATE_OPTIONS(0) };
            match open(Some(dir), name, DELETE, options).and_then(|h| delete_open(&h)) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => failed.note(e),
            }
        }
    });
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    if let Err(e) = delete_open(dir) {
        failed.note(e);
    }
}

/// Removes an opened folder after checking that it is still a folder and not a link that
/// was put in its place since its parent was read.
fn remove_checked(h: &Handle, cancel: &AtomicBool, failed: &Failure) {
    match attributes(h) {
        Ok((attrs, tag)) if is_link(attrs, tag) => {
            if let Err(e) = delete_open(h) {
                failed.note(e);
            }
        }
        Ok(_) => remove_open_dir(h, cancel, failed),
        Err(e) => failed.note(e),
    }
}

/// Deletes the folder at `path` and everything in it. `path` must be a folder, not a link.
/// Returns the first error; whatever was not deleted is still there.
pub fn remove_dir(path: &Path, cancel: &AtomicBool) -> io::Result<()> {
    let nt = crate::backend::fslist::nt_root(&path.to_string_lossy());
    let name: Vec<u16> = std::ffi::OsStr::new(&nt).encode_wide().collect();
    let root = open(None, &name, DELETE | FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES, FILE_DIRECTORY_FILE)?;
    let failed = Failure(Mutex::new(None));
    remove_checked(&root, cancel, &failed);
    drop(root);
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "Stopped."));
    }
    match failed.0.into_inner().ok().flatten() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::windows::fs::symlink_dir;
    use std::path::PathBuf;
    use std::process::Command;
    use std::time::Instant;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kds-fastdel-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn removes_nested_folders_read_only_files_and_long_paths() {
        let d = temp("nested");
        let top = d.join("node_modules");
        let mut deep = top.clone();
        for i in 0..30 {
            deep = deep.join(format!("level-{i:02}-with-a-longish-name"));
        }
        fs::create_dir_all(crate::backend::fslist::long_path(&deep.to_string_lossy())).unwrap();
        fs::write(crate::backend::fslist::long_path(&deep.join("deep.txt").to_string_lossy()), b"x").unwrap();
        for i in 0..50 {
            let p = top.join(format!("pkg{i}")).join("lib");
            fs::create_dir_all(&p).unwrap();
            fs::write(p.join("index.js"), b"module.exports = 1").unwrap();
        }
        let ro = top.join("pkg0").join("readonly.txt");
        fs::write(&ro, b"x").unwrap();
        let mut perm = fs::metadata(&ro).unwrap().permissions();
        perm.set_readonly(true);
        fs::set_permissions(&ro, perm).unwrap();
        remove_dir(&top, &AtomicBool::new(false)).unwrap();
        assert!(!top.exists());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn links_and_junctions_are_removed_but_not_followed() {
        let d = temp("links");
        let outside = d.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"keep").unwrap();
        let top = d.join("cache");
        fs::create_dir_all(&top).unwrap();
        fs::write(top.join("a.txt"), b"a").unwrap();
        // A junction needs no rights; a symbolic link needs Developer Mode or admin.
        let ok = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(top.join("junction"))
            .arg(&outside)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "mklink /J failed");
        let _ = symlink_dir(&outside, top.join("symlink"));
        remove_dir(&top, &AtomicBool::new(false)).unwrap();
        assert!(!top.exists());
        assert!(outside.join("keep.txt").exists(), "what a junction points at is left alone");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_junction_given_as_the_folder_is_not_followed() {
        let d = temp("rootlink");
        let outside = d.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"keep").unwrap();
        let j = d.join("j");
        assert!(Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&j).arg(&outside).output().unwrap().status.success());
        remove_dir(&j, &AtomicBool::new(false)).unwrap();
        assert!(!j.exists());
        assert!(outside.join("keep.txt").exists());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn cancel_stops_early() {
        let d = temp("cancel");
        fs::write(d.join("a.txt"), b"a").unwrap();
        let err = remove_dir(&d, &AtomicBool::new(true)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert!(d.join("a.txt").exists());
        fs::remove_dir_all(&d).unwrap();
    }

    /// A node_modules-like tree: `packages` packages of `files` small files in a few
    /// folders each.
    fn make_tree(top: &Path, packages: usize, files: usize) -> usize {
        (0..packages).into_par_iter().for_each(|p| {
            for f in 0..files {
                let dir = top.join(format!("pkg-{p}")).join(["lib", "dist", "src", "types"][f % 4]);
                if f < 4 {
                    fs::create_dir_all(&dir).unwrap();
                }
                fs::write(dir.join(format!("file-{f}.js")), vec![b'x'; 1500]).unwrap();
            }
        });
        packages * files
    }

    /// Compares this with std's remove_dir_all on the same tree. Run with
    /// `cargo test --release fastdelete::tests::bench -- --ignored --nocapture`;
    /// KDS_BENCH_DIR picks the drive and KDS_BENCH_RUNS the thread counts (0 is std).
    #[test]
    #[ignore]
    fn bench() {
        let base = std::env::var("KDS_BENCH_DIR").map(PathBuf::from).unwrap_or_else(|_| std::env::temp_dir());
        let (packages, files) = (600, 80);
        // 0 is std's remove_dir_all. Every tree is made first, so a virus scanner still
        // looking at new files slows each run alike.
        let runs: Vec<usize> = std::env::var("KDS_BENCH_RUNS")
            .unwrap_or_else(|_| "0,8,0,8".into())
            .split(',')
            .filter_map(|r| r.trim().parse().ok())
            .collect();
        let trees: Vec<PathBuf> = runs.iter().enumerate().map(|(i, t)| base.join(format!("kds-bench-{i}-{t}"))).collect();
        let mut n = 0;
        for t in &trees {
            n = make_tree(t, packages, files);
        }
        std::thread::sleep(std::time::Duration::from_secs(45));
        for (t, &threads) in trees.iter().zip(&runs) {
            let start = Instant::now();
            if threads == 0 {
                fs::remove_dir_all(t).unwrap();
            } else {
                let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
                pool.install(|| remove_dir(t, &AtomicBool::new(false))).unwrap();
            }
            let what = if threads == 0 { "std".to_string() } else { format!("parallel on {threads} threads") };
            println!("{n} files: {what} {:.2} s", start.elapsed().as_secs_f64());
            assert!(!t.exists());
        }
    }
}
