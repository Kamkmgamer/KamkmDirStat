//! Windows parts of Clean up and Delete, ported from `cleanup_windows.go`: the Recycle Bin,
//! moving to it, links and junctions, and the shell's COM setup.

use std::fs;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;

use windows::Win32::Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW};
use windows::Win32::System::Com::{COINIT, COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::Shell::{
    FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FOF_WANTNUKEWARNING, SHEmptyRecycleBinW,
    SHFILEOPSTRUCTW, SHFileOperationW, SHQUERYRBINFO, SHQueryRecycleBinW,
};
use windows::core::PCWSTR;

use super::os_error_text;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
const MAX_PATH: usize = 260;

/// Runs programs without a console window.
pub(crate) fn hide_window(cmd: &mut Command) {
    cmd.creation_flags(CREATE_NO_WINDOW);
}

/// A NUL-terminated UTF-16 string.
pub(crate) fn wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

/// The `\\?\` form of a full path, which has no length limit.
fn long_path(p: &str) -> String {
    if p.starts_with(r"\\?\") {
        p.to_string()
    } else if let Some(rest) = p.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{rest}")
    } else {
        format!(r"\\?\{p}")
    }
}

/// Junctions and symbolic links, which the scanner does not follow either. Other reparse
/// points, such as OneDrive's cloud files, are ordinary folders.
pub(crate) fn is_link(p: &Path, meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        return false;
    }
    let name = wide(&long_path(&p.to_string_lossy()));
    let mut d = WIN32_FIND_DATAW::default();
    // SAFETY: `name` is NUL-terminated and outlives the call; `d` is a valid out pointer.
    let Ok(h) = (unsafe { FindFirstFileW(PCWSTR(name.as_ptr()), &mut d) }) else {
        // It cannot be looked at, so it is not followed either.
        return true;
    };
    // SAFETY: `h` is a valid find handle.
    unsafe {
        let _ = FindClose(h);
    }
    d.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        && (d.dwReserved0 == IO_REPARSE_TAG_MOUNT_POINT || d.dwReserved0 == IO_REPARSE_TAG_SYMLINK)
}

/// Removes a file, or a link or junction to a folder (which is removed as a folder, leaving
/// its target alone). A read-only file is made writable first.
pub(crate) fn remove_entry(p: &Path, meta: &fs::Metadata) -> io::Result<()> {
    let remove = || {
        if meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 { fs::remove_dir(p) } else { fs::remove_file(p) }
    };
    match remove() {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied && meta.file_attributes() & FILE_ATTRIBUTE_READONLY != 0 => {
            make_writable(p, meta);
            remove()
        }
        r => r,
    }
}

/// Clears the read-only flag.
pub(crate) fn make_writable(p: &Path, meta: &fs::Metadata) {
    if meta.file_attributes() & FILE_ATTRIBUTE_READONLY != 0 {
        let mut perm = meta.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        let _ = fs::set_permissions(p, perm);
    }
}

/// COM set up on this thread for the shell, which some handlers need single-threaded.
pub(crate) struct ComThread(bool);

impl ComThread {
    pub(crate) fn init(extra: COINIT) -> Self {
        // SAFETY: plain COM initialisation; balanced in Drop when it succeeded.
        let hr = unsafe { CoInitializeEx(None, COINIT(COINIT_APARTMENTTHREADED.0 | extra.0)) };
        ComThread(hr.is_ok())
    }
}

impl Drop for ComThread {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: matches the successful CoInitializeEx in `init` on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// Bytes and items in the Recycle Bin of every drive.
pub(crate) fn recycle_bin_size() -> Result<(u64, u64), String> {
    let mut info = SHQUERYRBINFO { cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32, ..Default::default() };
    // SAFETY: a null root asks for every drive; `info` is a valid, sized out struct.
    unsafe { SHQueryRecycleBinW(PCWSTR::null(), &mut info) }
        .map_err(|e| format!("SHQueryRecycleBin failed: 0x{:08x}", e.code().0 as u32))?;
    Ok((info.i64Size.max(0) as u64, info.i64NumItems.max(0) as u64))
}

/// Empties the Recycle Bin of every drive, with no confirmation, progress window or sound.
pub(crate) fn empty_recycle_bin() -> Result<(), String> {
    let _com = ComThread::init(COINIT(0));
    const FLAGS: u32 = 0x1 | 0x2 | 0x4;
    // SAFETY: a null root empties every drive's bin.
    match unsafe { SHEmptyRecycleBinW(None, PCWSTR::null(), FLAGS) } {
        Ok(()) => Ok(()),
        // E_UNEXPECTED when the bin was already empty.
        Err(e) if e.code().0 as u32 == 0x8000_FFFF => Ok(()),
        Err(e) => Err(os_error_text(&io::Error::from_raw_os_error((e.code().0 as u32 & 0xFFFF) as i32))),
    }
}

/// Moves p to the Recycle Bin. Windows asks first when p is too large for the bin, rather
/// than deleting it for good.
pub(crate) fn move_to_trash(p: &str) -> Result<(), String> {
    move_many_to_trash(&[p])
}

/// Moves multiple paths to the Recycle Bin in a single `SHFileOperationW` shell transaction.
pub(crate) fn move_many_to_trash(paths: &[&str]) -> Result<(), String> {
    if paths.is_empty() {
        return Ok(());
    }
    let mut from: Vec<u16> = Vec::with_capacity(paths.iter().map(|p| p.len() + 1).sum::<usize>() + 1);
    for &p in paths {
        let before = from.len();
        from.extend(std::ffi::OsStr::new(p).encode_wide());
        if from.len() - before >= MAX_PATH {
            return Err("The path is too long for the Recycle Bin. Use Delete permanently instead.".into());
        }
        from.push(0);
    }
    // The list of paths ends with two zeros.
    from.push(0);
    let flags = FOF_ALLOWUNDO.0 | FOF_NOCONFIRMATION.0 | FOF_SILENT.0 | FOF_NOERRORUI.0 | FOF_WANTNUKEWARNING.0;
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        fFlags: flags as u16,
        ..Default::default()
    };
    let _com = ComThread::init(COINIT(0));
    // SAFETY: `op` points at `from`, which stays alive for the call.
    let r = unsafe { SHFileOperationW(&mut op) };
    if op.fAnyOperationsAborted.as_bool() {
        return Err("Cancelled.".into());
    }
    if r != 0 {
        return Err(format!("Windows could not move it to the Recycle Bin (error 0x{r:x}). A program may have it open."));
    }
    Ok(())
}
