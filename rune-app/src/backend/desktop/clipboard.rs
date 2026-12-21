use std::ffi::{OsString, c_void};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::ptr::null_mut;

type Handle = *mut c_void;

const CF_HDROP: u32 = 15;
const GMEM_MOVEABLE: u32 = 2;
const DROPEFFECT_COPY: u32 = 1;
const DROPEFFECT_MOVE: u32 = 2;
const DROPFILES_SIZE: usize = 20;

#[link(name = "user32")]
unsafe extern "system" {
    fn OpenClipboard(owner: Handle) -> i32;
    fn CloseClipboard() -> i32;
    fn EmptyClipboard() -> i32;
    fn IsClipboardFormatAvailable(format: u32) -> i32;
    fn GetClipboardData(format: u32) -> Handle;
    fn SetClipboardData(format: u32, memory: Handle) -> Handle;
    fn RegisterClipboardFormatW(name: *const u16) -> u32;
    fn CreateWindowExW(
        ex_style: u32,
        class: *const u16,
        name: *const u16,
        style: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: Handle,
        menu: Handle,
        instance: Handle,
        param: Handle,
    ) -> Handle;
    fn DestroyWindow(window: Handle) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GlobalAlloc(flags: u32, size: usize) -> Handle;
    fn GlobalFree(memory: Handle) -> Handle;
    fn GlobalLock(memory: Handle) -> Handle;
    fn GlobalUnlock(memory: Handle) -> i32;
    fn GlobalSize(memory: Handle) -> usize;
    fn MultiByteToWideChar(
        page: u32,
        flags: u32,
        input: *const u8,
        input_len: i32,
        output: *mut u16,
        output_len: i32,
    ) -> i32;
}

fn last_error(action: &str) -> String {
    format!("{action}: {}", io::Error::last_os_error())
}

struct OwnerWindow(Handle);
impl OwnerWindow {
    fn new() -> Result<Self, String> {
        let class: Vec<_> = "STATIC".encode_utf16().chain([0]).collect();
        // HWND_MESSAGE creates a message-only window. Clipboard writes need a real HWND.
        let window = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                std::ptr::null(),
                0,
                0,
                0,
                0,
                0,
                -3isize as Handle,
                null_mut(),
                null_mut(),
                null_mut(),
            )
        };
        if window.is_null() {
            return Err(last_error("Create clipboard owner window"));
        }
        Ok(Self(window))
    }
}

impl Drop for OwnerWindow {
    fn drop(&mut self) {
        unsafe { DestroyWindow(self.0) };
    }
}

struct Clipboard;
impl Clipboard {
    fn open(owner: Handle) -> Result<Self, String> {
        for attempt in 0..5 {
            if unsafe { OpenClipboard(owner) } != 0 {
                return Ok(Self);
            }
            if attempt < 4 {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        Err(last_error("Open clipboard"))
    }

    fn read<T>(&self, format: u32, parse: impl FnOnce(&[u8]) -> T) -> Result<Option<T>, String> {
        if unsafe { IsClipboardFormatAvailable(format) } == 0 {
            return Ok(None);
        }
        let handle = unsafe { GetClipboardData(format) };
        if handle.is_null() {
            return Err(last_error("Get clipboard data"));
        }
        let size = unsafe { GlobalSize(handle) };
        if size == 0 || size > isize::MAX as usize {
            return Err("Invalid clipboard data size".into());
        }
        let lock = LockedMemory::new(handle)?;
        // The clipboard owns this block and remains open until parsing and unlocking finish.
        let bytes = unsafe { std::slice::from_raw_parts(lock.pointer.cast(), size) };
        Ok(Some(parse(bytes)))
    }

    fn clear(&self) -> Result<(), String> {
        if unsafe { EmptyClipboard() } == 0 {
            return Err(last_error("Empty clipboard"));
        }
        Ok(())
    }

    fn publish(&self, format: u32, mut memory: ClipboardMemory) -> Result<(), String> {
        if unsafe { SetClipboardData(format, memory.0) }.is_null() {
            return Err(last_error("Set clipboard data"));
        }
        memory.0 = null_mut(); // Ownership transferred to the clipboard.
        Ok(())
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe { CloseClipboard() };
    }
}

struct LockedMemory {
    handle: Handle,
    pointer: Handle,
}

impl LockedMemory {
    fn new(handle: Handle) -> Result<Self, String> {
        let pointer = unsafe { GlobalLock(handle) };
        if pointer.is_null() {
            return Err(last_error("Lock clipboard data"));
        }
        Ok(Self { handle, pointer })
    }
}

impl Drop for LockedMemory {
    fn drop(&mut self) {
        unsafe { GlobalUnlock(self.handle) };
    }
}

struct ClipboardMemory(Handle);
impl ClipboardMemory {
    fn new(bytes: &[u8]) -> Result<Self, String> {
        let handle = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) };
        if handle.is_null() {
            return Err(last_error("Allocate clipboard data"));
        }
        let memory = Self(handle);
        let lock = LockedMemory::new(handle)?;
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), lock.pointer.cast(), bytes.len()) };
        Ok(memory)
    }
}

impl Drop for ClipboardMemory {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { GlobalFree(self.0) };
        }
    }
}

fn effect_format() -> Result<u32, String> {
    let name: Vec<_> = "Preferred DropEffect".encode_utf16().chain([0]).collect();
    let format = unsafe { RegisterClipboardFormatW(name.as_ptr()) };
    if format == 0 {
        return Err(last_error("Register Preferred DropEffect"));
    }
    Ok(format)
}

/// Publish fully qualified filesystem paths as a Windows Shell copy or cut.
pub fn put_files(paths: &[PathBuf], moving: bool) -> Result<(), String> {
    let files = ClipboardMemory::new(&encode_drop(paths)?)?;
    let effect = if moving {
        DROPEFFECT_MOVE
    } else {
        DROPEFFECT_COPY
    };
    let effect = ClipboardMemory::new(&effect.to_le_bytes())?;
    let effect_format = effect_format()?;
    let window = OwnerWindow::new()?;
    let clipboard = Clipboard::open(window.0)?;
    clipboard.clear()?;
    clipboard.publish(effect_format, effect)?;
    if let Err(error) = clipboard.publish(CF_HDROP, files) {
        return match clipboard.clear() {
            Ok(()) => Err(error),
            Err(clear_error) => Err(format!("{error}. {clear_error}")),
        };
    }
    Ok(())
}

/// Clear the Windows Shell clipboard if it currently holds a move (Cut) file list.
pub fn clear_files() -> Result<(), String> {
    let window = OwnerWindow::new()?;
    let clipboard = Clipboard::open(window.0)?;
    if clipboard.read(CF_HDROP, |_| ()).ok().flatten().is_none() {
        return Ok(());
    }
    let moving = clipboard
        .read(effect_format()?, prefers_move)?
        .unwrap_or(false);
    if moving {
        clipboard.clear()?;
    }
    Ok(())
}

/// Read filesystem paths from the Windows Shell clipboard and whether a move is preferred.
pub fn get_files() -> Result<Option<(Vec<PathBuf>, bool)>, String> {
    let clipboard = Clipboard::open(null_mut())?;
    let Some(paths) = clipboard.read(CF_HDROP, decode_drop)?.transpose()? else {
        return Ok(None);
    };
    if paths.is_empty() {
        return Ok(None);
    }
    let moving = clipboard
        .read(effect_format()?, prefers_move)?
        .unwrap_or(false);
    Ok(Some((paths, moving)))
}

fn prefers_move(bytes: &[u8]) -> bool {
    // Treat an ambiguous preference as a copy.
    bytes
        .first_chunk::<4>()
        .is_some_and(|value| u32::from_le_bytes(*value) == DROPEFFECT_MOVE)
}

fn encode_drop(paths: &[PathBuf]) -> Result<Vec<u8>, String> {
    if paths.is_empty() {
        return Err("Select at least one file or folder to copy or cut".into());
    }
    let mut bytes = vec![0; DROPFILES_SIZE];
    bytes[..4].copy_from_slice(&(DROPFILES_SIZE as u32).to_le_bytes());
    bytes[16..20].copy_from_slice(&1u32.to_le_bytes()); // DROPFILES.fWide
    for path in paths {
        if !path.is_absolute() {
            return Err("Clipboard file paths must be absolute".into());
        }
        for unit in path.as_os_str().encode_wide() {
            if unit == 0 {
                return Err("Clipboard file paths cannot contain a NUL".into());
            }
            bytes.extend(unit.to_le_bytes());
        }
        bytes.extend([0, 0]);
    }
    bytes.extend([0, 0]);
    Ok(bytes)
}

fn decode_drop(bytes: &[u8]) -> Result<Vec<PathBuf>, String> {
    const INVALID_DROP: &str = "Malformed clipboard file list";
    let header = bytes.get(..DROPFILES_SIZE).ok_or(INVALID_DROP)?;
    let offset = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
    let data = bytes
        .get(offset..)
        .filter(|_| offset >= DROPFILES_SIZE)
        .ok_or(INVALID_DROP)?;
    let wide = header[16..20] != [0; 4];
    // GlobalSize may include allocator padding. Stop at the first list terminator.
    let units = data.chunks_exact(if wide { 2 } else { 1 }).map(|chunk| {
        if wide {
            u16::from_le_bytes([chunk[0], chunk[1]])
        } else {
            u16::from(chunk[0])
        }
    });
    let mut paths = Vec::new();
    let mut name = Vec::new();
    for unit in units {
        if unit != 0 {
            name.push(unit);
            continue;
        }
        if name.is_empty() {
            return Ok(paths);
        }
        let path = if wide {
            PathBuf::from(OsString::from_wide(&name))
        } else {
            let bytes: Vec<_> = name.iter().map(|&unit| unit as u8).collect();
            PathBuf::from(decode_ansi(&bytes)?)
        };
        if !path.is_absolute() {
            return Err("Clipboard contains a file path that is not absolute".into());
        }
        paths.push(path);
        name.clear();
    }
    Err(INVALID_DROP.into())
}

fn decode_ansi(bytes: &[u8]) -> Result<OsString, String> {
    let len = i32::try_from(bytes.len()).map_err(|_| "Clipboard path is too long")?;
    // DROPFILES with fWide unset uses the Windows ANSI code page (CP_ACP).
    let count = unsafe { MultiByteToWideChar(0, 0, bytes.as_ptr(), len, null_mut(), 0) };
    if count == 0 {
        return Err(last_error("Decode clipboard path"));
    }
    let mut units = vec![0; count as usize];
    if unsafe { MultiByteToWideChar(0, 0, bytes.as_ptr(), len, units.as_mut_ptr(), count) } != count
    {
        return Err(last_error("Decode clipboard path"));
    }
    Ok(OsString::from_wide(&units))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_file_list_round_trips() {
        let paths = [
            PathBuf::from(r"C:\café🚀"),
            PathBuf::from(r"\\server\share\folder"),
        ];
        let mut data = encode_drop(&paths).unwrap();
        data.extend([0xAA, 0xFF, 0x11]);
        assert_eq!(decode_drop(&data).unwrap(), paths);
    }

    #[test]
    fn reads_ansi_file_list() {
        let mut data = vec![0; DROPFILES_SIZE];
        data[..4].copy_from_slice(&(DROPFILES_SIZE as u32).to_le_bytes());
        data.extend(b"D:\\folder\0E:\\file.txt\0\0");
        assert_eq!(
            decode_drop(&data).unwrap(),
            [PathBuf::from(r"D:\folder"), PathBuf::from(r"E:\file.txt")]
        );
    }

    #[test]
    fn rejects_invalid_input_and_truncation() {
        assert!(encode_drop(&[]).is_err());
        assert!(encode_drop(&[PathBuf::from("relative")]).is_err());
        assert!(encode_drop(&[PathBuf::from("C:\\bad\0name")]).is_err());
        let mut data = encode_drop(&[PathBuf::from(r"C:\folder")]).unwrap();
        data.pop();
        assert!(decode_drop(&data).is_err());
        data[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_drop(&data).is_err());
    }

    #[test]
    fn ambiguous_or_missing_move_effect_defaults_to_copy() {
        assert!(prefers_move(&DROPEFFECT_MOVE.to_le_bytes()));
        assert!(!prefers_move(&DROPEFFECT_COPY.to_le_bytes()));
        assert!(!prefers_move(
            &(DROPEFFECT_COPY | DROPEFFECT_MOVE).to_le_bytes()
        ));
        assert!(!prefers_move(&[2]));
    }
}
