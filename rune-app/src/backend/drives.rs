//! Local drive discovery (Windows drive types + sysinfo disks).

use serde::{Deserialize, Serialize};
use sysinfo::Disks;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DriveKind {
    Fixed,
    Removable,
    Network,
    Optical,
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriveInfo {
    pub path: String,
    pub label: String,
    pub fs: String,
    pub kind: DriveKind,
    pub total: u64,
    pub used: u64,
    pub free: u64,
    pub selected: bool,
}

impl DriveInfo {
    pub fn is_ntfs(&self) -> bool {
        self.fs.eq_ignore_ascii_case("ntfs")
    }
}

pub fn list_drives() -> Vec<DriveInfo> {
    let disks = Disks::new_with_refreshed_list();
    let mut out = Vec::new();
    for d in disks.list() {
        let mount = d.mount_point().to_string_lossy().to_string();
        if mount.is_empty() {
            continue;
        }
        let total = d.total_space();
        let free = d.available_space();
        let used = total.saturating_sub(free);
        let label = d.name().to_string_lossy().to_string();
        let fs = d.file_system().to_string_lossy().to_string();
        let kind = classify_drive(&mount, d.is_removable());
        let selected = kind == DriveKind::Fixed;
        out.push(DriveInfo {
            path: mount,
            label,
            fs,
            kind,
            total,
            used,
            free,
            selected,
        });
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

#[cfg(windows)]
fn classify_drive(path: &str, removable: bool) -> DriveKind {
    use windows::Win32::Storage::FileSystem::GetDriveTypeW;
    use windows::core::PCWSTR;
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let dt = unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) };
    match dt {
        2 => DriveKind::Removable,
        3 => DriveKind::Fixed,
        4 => DriveKind::Network,
        5 => DriveKind::Optical,
        _ => {
            if removable {
                DriveKind::Removable
            } else {
                DriveKind::Other
            }
        }
    }
}

#[cfg(not(windows))]
fn classify_drive(_path: &str, removable: bool) -> DriveKind {
    if removable {
        DriveKind::Removable
    } else {
        DriveKind::Fixed
    }
}

#[cfg(windows)]
pub fn is_elevated() -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elev = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elev as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elev.TokenIsElevated != 0
    }
}

#[cfg(not(windows))]
pub fn is_elevated() -> bool {
    false
}

#[cfg(windows)]
pub fn launch_elevated() -> Result<(), String> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::PCWSTR;

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let verb: Vec<u16> = "runas\0".encode_utf16().collect();
    let file: Vec<u16> = exe
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let res = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (res.0 as isize) <= 32 {
        Err("Administrator elevation was cancelled or failed.".into())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
pub fn launch_elevated() -> Result<(), String> {
    Err("Elevation restart is only supported on Windows.".into())
}
