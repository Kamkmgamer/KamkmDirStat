//! Opening an NTFS volume for direct reading, ported from `volume_windows.go` and
//! `volume_other.go`.

use super::NtfsError;

/// Opens the NTFS volume whose root folder is `root`, such as `C:\`, for direct reading.
/// Folders inside a drive are listed normally instead: reading the whole table to scan one
/// folder would be slower. Fails with [`NtfsError::NotNtfs`] for folders and other file
/// systems and with [`NtfsError::NeedsAdmin`] when Windows refuses without administrator
/// rights.
#[cfg(windows)]
pub fn open_volume(root: &str) -> Result<std::fs::File, NtfsError> {
    use std::os::windows::io::FromRawHandle;
    use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, GENERIC_READ, MAX_PATH};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_SEQUENTIAL_SCAN, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, GetVolumeInformationW, GetVolumeNameForVolumeMountPointW,
        GetVolumePathNameW, OPEN_EXISTING,
    };
    use windows::core::PCWSTR;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }
    fn from_wide(b: &[u16]) -> String {
        let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        String::from_utf16_lossy(&b[..end])
    }
    let other = |e: windows::core::Error| NtfsError::Other(e.message().trim_end().to_string());

    let mut root = crate::backend::scanner::clean_path(root);
    if !root.ends_with('\\') {
        root.push('\\');
    }
    let p = wide(&root);
    let mut buf = vec![0u16; MAX_PATH as usize + 1];
    unsafe { GetVolumePathNameW(PCWSTR(p.as_ptr()), &mut buf) }.map_err(other)?;
    if !from_wide(&buf).eq_ignore_ascii_case(&root) {
        return Err(NtfsError::NotNtfs); // a folder, not the top of a drive
    }
    let mut fs_name = vec![0u16; MAX_PATH as usize + 1];
    unsafe { GetVolumeInformationW(PCWSTR(p.as_ptr()), None, None, None, None, Some(&mut fs_name)) }
        .map_err(other)?;
    if from_wide(&fs_name) != "NTFS" {
        return Err(NtfsError::NotNtfs);
    }
    // \\?\Volume{...}\ also works for drives mounted in folders; drop the final backslash
    // to open the volume rather than its root folder.
    let bytes = root.as_bytes();
    let device = if bytes.len() == 3 && bytes[1] == b':' {
        format!(r"\\.\{}", root.trim_end_matches('\\'))
    } else {
        let mut name = vec![0u16; MAX_PATH as usize + 1];
        unsafe { GetVolumeNameForVolumeMountPointW(PCWSTR(p.as_ptr()), &mut name) }.map_err(other)?;
        from_wide(&name).trim_end_matches('\\').to_string()
    };
    let d = wide(&device);
    let h = unsafe {
        CreateFileW(
            PCWSTR(d.as_ptr()),
            GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_SEQUENTIAL_SCAN,
            None,
        )
    };
    match h {
        Ok(h) => Ok(unsafe { std::fs::File::from_raw_handle(h.0) }),
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => Err(NtfsError::NeedsAdmin),
        Err(e) => Err(other(e)),
    }
}

/// Direct NTFS reading is only used on Windows; other systems list folders.
#[cfg(not(windows))]
pub fn open_volume(_root: &str) -> Result<std::fs::File, NtfsError> {
    Err(NtfsError::NotNtfs)
}
