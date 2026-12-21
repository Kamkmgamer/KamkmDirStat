//! The disks and volumes of this computer, ported from `internal/drives`, plus
//! administrator rights and restarting as administrator (`elevate_windows.go`).

use serde::{Deserialize, Serialize};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::time::Duration;

/// What kind of drive it is. Only fixed drives are ticked at first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DriveKind {
    Fixed,
    Removable,
    Network,
    Optical,
    Ram,
    /// Linux /boot and EFI partitions: listed, but not ticked at first.
    Boot,
}

/// A disk or volume offered for a local scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveInfo {
    pub path: String,
    pub label: String,
    pub fs: String,
    pub kind: DriveKind,
    pub total: u64,
    pub used: u64,
    pub free: u64,
    /// Ticked for scanning: fixed drives at first.
    pub selected: bool,
}

impl DriveInfo {
    fn new(path: String, label: String, fs: String, kind: DriveKind, total: u64, free: u64) -> Self {
        DriveInfo {
            path,
            label,
            fs,
            kind,
            total,
            used: total.saturating_sub(free),
            free,
            selected: kind == DriveKind::Fixed,
        }
    }

}

/// The drives the demo scenes show instead of this machine's own.
pub fn demo_drives() -> Vec<DriveInfo> {
    const GIB: u64 = 1 << 30;
    if cfg!(windows) {
        vec![
            DriveInfo::new("C:\\".into(), "Windows".into(), "NTFS".into(), DriveKind::Fixed, 476 * GIB, 212 * GIB),
            DriveInfo::new("D:\\".into(), "Games".into(), "NTFS".into(), DriveKind::Fixed, 931 * GIB, 388 * GIB),
        ]
    } else {
        vec![DriveInfo::new("/".into(), String::new(), "ext4".into(), DriveKind::Fixed, 476 * GIB, 212 * GIB)]
    }
}

impl DriveInfo {
    #[allow(dead_code)] // public API the UI wires up later
    pub fn is_ntfs(&self) -> bool {
        self.fs.eq_ignore_ascii_case("ntfs")
    }
}

/// The drives that are ready to scan, in the system's order, with fixed drives ticked.
///
/// - Windows: lettered drives that are ready (empty card readers and optical drives without
///   a disc are left out), with their labels and kinds.
/// - Linux: mounted disk file systems from /proc/self/mountinfo; pseudo file systems, snap
///   packages and repeated mounts of the same device are left out.
/// - macOS: the data volume ("Macintosh HD") and other mounted disks; the read-only system
///   volume and other system volumes are left out.
pub fn list_drives() -> Vec<DriveInfo> {
    imp::list()
}

/// Serialize refreshes on one worker. The sender also serves as the lifetime
/// of the watcher. Bursts of device notifications need only one pending read.
pub fn watch(mut publish: impl FnMut(Vec<DriveInfo>) + Send + 'static) -> std::io::Result<SyncSender<()>> {
    let (request, events) = mpsc::sync_channel(1);
    std::thread::Builder::new().name("drive-watch".into()).spawn(move || {
        let mut mounts = imp::mounts();
        publish(list_drives());
        let mut retry = false;
        loop {
            let delay = Duration::from_secs(if retry { 1 } else { 2 });
            let requested = match events.recv_timeout(delay) {
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => false,
                Ok(()) => {
                    std::thread::sleep(Duration::from_millis(120));
                    let _ = events.try_recv();
                    true
                }
            };
            let current = imp::mounts();
            let changed = current != mounts;
            if !requested && !changed && !retry {
                continue;
            }
            mounts = current;
            // Windows can announce a drive letter before its media is readable.
            retry = cfg!(windows) && (requested || changed);
            let drives = list_drives();
            if !drives.is_empty() {
                publish(drives);
            }
        }
    })?;
    Ok(request)
}

/// Total and free bytes of the file system holding `path`, as `statfs` reports them.
#[cfg(unix)]
pub(crate) fn fs_space(path: &std::path::Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    #[cfg(target_os = "macos")]
    unsafe {
        let mut st: libc::statfs = std::mem::zeroed();
        if libc::statfs(c.as_ptr(), &mut st) != 0 {
            return None;
        }
        let bsize = u64::from(st.f_bsize);
        Some((st.f_blocks * bsize, st.f_bfree * bsize))
    }
    #[cfg(not(target_os = "macos"))]
    unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut st) != 0 {
            return None;
        }
        let bsize = st.f_frsize as u64;
        Some((st.f_blocks as u64 * bsize, st.f_bfree as u64 * bsize))
    }
}

#[cfg(windows)]
mod imp {
    use super::{DriveInfo, DriveKind};
    use windows::Win32::Foundation::MAX_PATH;
    use windows::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
    };
    use windows::core::PCWSTR;

    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    const DRIVE_REMOTE: u32 = 4;
    const DRIVE_CDROM: u32 = 5;
    const DRIVE_RAMDISK: u32 = 6;

    // Cheap fallback for missed broadcasts, including wake from sleep.
    pub fn mounts() -> u32 {
        unsafe { GetLogicalDrives() }
    }

    fn from_wide(b: &[u16]) -> String {
        let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        String::from_utf16_lossy(&b[..end])
    }

    /// The drives that are ready to scan. Empty card readers and optical drives without a
    /// disc are left out.
    pub fn list() -> Vec<DriveInfo> {
        let mask = mounts();
        let mut drives = Vec::new();
        for i in 0..26u8 {
            if mask & (1 << i) == 0 {
                continue;
            }
            let path = format!("{}:\\", char::from(b'A' + i));
            let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
            let p = PCWSTR(wide.as_ptr());
            let kind = match unsafe { GetDriveTypeW(p) } {
                DRIVE_FIXED => DriveKind::Fixed,
                DRIVE_REMOVABLE => DriveKind::Removable,
                DRIVE_REMOTE => DriveKind::Network,
                DRIVE_CDROM => DriveKind::Optical,
                DRIVE_RAMDISK => DriveKind::Ram,
                _ => continue,
            };
            let (mut free, mut total, mut total_free) = (0u64, 0u64, 0u64);
            if unsafe { GetDiskFreeSpaceExW(p, Some(&mut free), Some(&mut total), Some(&mut total_free)) }.is_err() {
                continue; // not ready
            }
            let mut label = vec![0u16; MAX_PATH as usize + 1];
            let mut fs_name = vec![0u16; MAX_PATH as usize + 1];
            let _ = unsafe { GetVolumeInformationW(p, Some(&mut label), None, None, None, Some(&mut fs_name)) };
            drives.push(DriveInfo::new(path, from_wide(&label), from_wide(&fs_name), kind, total, total_free));
        }
        drives
    }
}

/// Linux mountinfo parsing; compiled everywhere for the tests.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod linux {
    use super::{DriveInfo, DriveKind};
    use std::collections::HashMap;

    fn disk_kind(fs_type: &str) -> Option<DriveKind> {
        Some(match fs_type {
            "ext2" | "ext3" | "ext4" | "xfs" | "btrfs" | "f2fs" | "zfs" | "jfs" | "reiserfs" | "bcachefs"
            | "vfat" | "exfat" | "ntfs" | "ntfs3" | "fuseblk" | "hfsplus" => DriveKind::Fixed,
            "nfs" | "nfs4" | "cifs" | "smb3" | "fuse.sshfs" | "9p" => DriveKind::Network,
            _ => return None,
        })
    }

    /// The drives in a /proc/self/mountinfo text. `space` gives a mount's total and free
    /// bytes, or None to leave it out.
    pub fn parse_mountinfo(text: &str, space: impl Fn(&str) -> Option<(u64, u64)>) -> Vec<DriveInfo> {
        let mut drives: Vec<DriveInfo> = Vec::new();
        let mut seen: HashMap<String, usize> = HashMap::new(); // device -> index in drives
        for line in text.lines() {
            // id parent major:minor root mountpoint options [optional...] - fstype source superoptions
            let Some((left, right)) = line.split_once(" - ") else { continue };
            let fields: Vec<&str> = left.split_whitespace().collect();
            let tail: Vec<&str> = right.split_whitespace().collect();
            if fields.len() < 5 || tail.len() < 2 {
                continue;
            }
            let (device, root, mount, fs_type) =
                (fields[2], unescape_mount(fields[3]), unescape_mount(fields[4]), tail[0]);
            let Some(mut kind) = disk_kind(fs_type) else { continue };
            if root != "/"
                || mount.starts_with("/snap/")
                || mount.starts_with("/var/lib/")
                || mount.starts_with("/proc")
                || mount.starts_with("/sys")
                || mount.starts_with("/run/user/")
            {
                continue;
            }
            if kind == DriveKind::Fixed && (mount.starts_with("/media/") || mount.starts_with("/run/media/")) {
                kind = DriveKind::Removable;
            } else if mount == "/boot" || mount == "/boot/efi" || mount == "/efi" {
                kind = DriveKind::Boot; // listed, but not selected at first
            }
            let Some((total, free)) = space(&mount) else { continue };
            if total == 0 {
                continue;
            }
            let d = DriveInfo::new(mount.clone(), drive_label(&mount), fs_type.to_string(), kind, total, free);
            if let Some(&i) = seen.get(device) {
                if mount.len() < drives[i].path.len() {
                    drives[i] = d;
                }
                continue;
            }
            seen.insert(device.to_string(), drives.len());
            drives.push(d);
        }
        drives
    }

    pub fn drive_label(mount: &str) -> String {
        match mount {
            "/" => "System".into(),
            "/home" => "Home".into(),
            "/boot" => "Boot".into(),
            "/boot/efi" | "/efi" => "EFI".into(),
            _ => std::path::Path::new(mount)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| mount.to_string()),
        }
    }

    /// Decodes the octal escapes mountinfo uses for spaces and other characters.
    pub fn unescape_mount(s: &str) -> String {
        if !s.contains('\\') {
            return s.to_string();
        }
        let b = s.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'\\'
                && i + 3 < b.len()
                && (b'0'..=b'3').contains(&b[i + 1])
            {
                out.push(((b[i + 1] - b'0') << 6) | ((b[i + 2].wrapping_sub(b'0')) << 3) | b[i + 3].wrapping_sub(b'0'));
                i += 4;
                continue;
            }
            out.push(b[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::DriveInfo;

    pub fn mounts() -> Option<Vec<u8>> {
        std::fs::read("/proc/self/mountinfo").ok()
    }

    pub fn list() -> Vec<DriveInfo> {
        let Ok(text) = std::fs::read_to_string("/proc/self/mountinfo") else {
            return Vec::new();
        };
        super::linux::parse_mountinfo(&text, |mount| super::fs_space(std::path::Path::new(mount)))
    }
}

/// macOS volume rules; compiled everywhere for the tests.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod mac {
    use super::DriveKind;

    pub const MNT_DONTBROWSE: u32 = 0x0010_0000;

    /// Whether a mounted volume is offered, with its kind and label. The read-only system
    /// volume at / is left out: user files live on the data volume.
    pub fn classify(mount: &str, fs_type: &str, flags: u32) -> Option<(DriveKind, String)> {
        let kind = match fs_type {
            "apfs" | "hfs" | "exfat" | "msdos" | "ntfs" => {
                if mount.starts_with("/Volumes/") { DriveKind::Removable } else { DriveKind::Fixed }
            }
            "smbfs" | "afpfs" | "nfs" | "webdav" => DriveKind::Network,
            _ => return None,
        };
        let label = if mount == "/System/Volumes/Data" {
            "Macintosh HD".to_string()
        } else if mount == "/" || mount.starts_with("/System/Volumes/") || mount.starts_with("/Library/Developer/") {
            return None; // system, recovery, VM and simulator volumes
        } else {
            std::path::Path::new(mount)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| mount.to_string())
        };
        if flags & MNT_DONTBROWSE != 0 && mount != "/System/Volumes/Data" {
            return None;
        }
        Some((kind, label))
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::DriveInfo;

    pub fn mounts() -> Vec<String> {
        list().into_iter().map(|d| d.path).collect()
    }

    fn c_str(b: &[libc::c_char]) -> String {
        let bytes: Vec<u8> = b.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// The Mac's data volume and other mounted disks.
    pub fn list() -> Vec<DriveInfo> {
        let mut drives = Vec::new();
        let n = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
        if n <= 0 {
            return drives;
        }
        let mut list: Vec<libc::statfs> = vec![unsafe { std::mem::zeroed() }; n as usize];
        let size = (list.len() * std::mem::size_of::<libc::statfs>()) as libc::c_int;
        let n = unsafe { libc::getfsstat(list.as_mut_ptr(), size, libc::MNT_NOWAIT) };
        if n <= 0 {
            return drives;
        }
        for st in &list[..(n as usize).min(list.len())] {
            let mount = c_str(&st.f_mntonname);
            let fs_type = c_str(&st.f_fstypename);
            let Some((kind, label)) = super::mac::classify(&mount, &fs_type, st.f_flags) else { continue };
            let bsize = u64::from(st.f_bsize);
            drives.push(DriveInfo::new(mount, label, fs_type, kind, st.f_blocks * bsize, st.f_bfree * bsize));
        }
        drives
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod imp {
    use super::{DriveInfo, DriveKind};

    pub fn mounts() {}

    pub fn list() -> Vec<DriveInfo> {
        vec![DriveInfo::new("/".into(), "System".into(), String::new(), DriveKind::Fixed, 0, 0)]
    }
}

/// The argument a copy started by [`launch_elevated`] gets, so it waits for this one to
/// exit before claiming the single-instance lock.
pub const RESTARTED_ARG: &str = "--restarted";

/// See [`RESTARTED_ARG`].
#[allow(dead_code)] // public API the UI wires up later
pub fn restarted_arg() -> &'static str {
    RESTARTED_ARG
}

/// Whether this process was started by [`launch_elevated`] (its first argument is
/// [`RESTARTED_ARG`]).
#[allow(dead_code)] // public API the UI wires up later
pub fn was_restarted() -> bool {
    std::env::args().nth(1).as_deref() == Some(RESTARTED_ARG)
}

/// Whether the app runs with administrator rights (Windows); false elsewhere.
#[cfg(windows)]
pub fn is_elevated() -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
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

/// Starts another copy of the app as administrator, passing [`RESTARTED_ARG`]. It returns an
/// error if the user declines the Windows prompt. The caller should then exit so the new
/// copy can take over.
#[cfg(windows)]
pub fn launch_elevated() -> Result<(), String> {
    use windows::Win32::Foundation::{ERROR_CANCELLED, GetLastError};
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::PCWSTR;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }
    let exe = std::env::current_exe().map_err(|e| crate::backend::fslist::error_message(&e))?;
    let dir = exe.parent().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
    let (verb, file, args, dir) = (wide("runas"), wide(&exe.to_string_lossy()), wide(RESTARTED_ARG), wide(&dir));
    let res = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR(args.as_ptr()),
            PCWSTR(dir.as_ptr()),
            SW_SHOWNORMAL,
        )
    };
    if (res.0 as isize) > 32 {
        return Ok(());
    }
    let err = unsafe { GetLastError() };
    if err == ERROR_CANCELLED {
        return Err("Administrator access was not granted.".into());
    }
    Err(crate::backend::fslist::error_message(&std::io::Error::from_raw_os_error(err.0 as i32)))
}

#[cfg(not(windows))]
pub fn launch_elevated() -> Result<(), String> {
    Err("Restarting as administrator is only available on Windows.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watcher_reads_initial_drives_and_coalesces_refresh_requests() {
        let (tx, rx) = mpsc::channel();
        let watch = watch(move |drives| { let _ = tx.send(drives); }).unwrap();
        let first = rx.recv_timeout(Duration::from_secs(15)).unwrap();
        assert!(!first.is_empty());
        for _ in 0..10 {
            let _ = watch.try_send(());
        }
        let refreshed = rx.recv_timeout(Duration::from_secs(15)).unwrap();
        assert!(refreshed.iter().any(|d| first.iter().any(|prev| prev.path == d.path)));
        drop(watch);
        assert!(matches!(rx.recv_timeout(Duration::from_secs(2)), Err(RecvTimeoutError::Disconnected)));
    }

    #[test]
    fn list_finds_the_system_drive() {
        let drives = list_drives();
        assert!(!drives.is_empty(), "no drives found");
        for d in &drives {
            assert!(!d.path.is_empty() && d.free <= d.total && d.used == d.total - d.free, "bad drive {d:?}");
            assert_eq!(d.selected, d.kind == DriveKind::Fixed);
            #[cfg(not(windows))]
            assert!(d.total > 0 && std::fs::metadata(&d.path).is_ok(), "bad drive {d:?}");
        }
        #[cfg(windows)]
        {
            let system = format!("{}\\", std::env::var("SystemDrive").unwrap_or("C:".into()).to_uppercase());
            let d = drives
                .iter()
                .find(|d| d.path.eq_ignore_ascii_case(&system))
                .unwrap_or_else(|| panic!("system drive {system} missing from {drives:?}"));
            assert!(d.total > 0 && d.kind == DriveKind::Fixed && d.selected, "bad system drive {d:?}");
        }
    }

    #[test]
    fn mountinfo_rules() {
        let text = r"22 1 0:21 / /proc rw,nosuid - proc proc rw
23 1 0:22 / /sys rw - sysfs sysfs rw
25 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw
26 25 8:1 / /boot/efi rw - vfat /dev/sda1 rw
27 25 8:3 / /home rw - ext4 /dev/sda3 rw
28 25 8:3 /sub /mnt/bind rw - ext4 /dev/sda3 rw
29 25 7:1 / /snap/core/123 ro - squashfs /dev/loop1 ro
30 25 8:17 / /media/me/USB\040Stick rw - exfat /dev/sdb1 rw
31 25 0:40 / /mnt/nas rw - nfs4 nas:/export rw
32 25 0:41 / /run/user/1000 rw - tmpfs tmpfs rw
33 25 8:2 / /var/lib/docker/x rw - ext4 /dev/sda2 rw
34 25 8:4 / /data/again rw - xfs /dev/sda4 rw
35 25 8:4 / /data rw - xfs /dev/sda4 rw
36 25 8:5 / /empty rw - ext4 /dev/sda5 rw
";
        let drives = linux::parse_mountinfo(text, |m| if m == "/empty" { Some((0, 0)) } else { Some((1000, 400)) });
        let got: Vec<_> = drives.iter().map(|d| (d.path.as_str(), d.label.as_str(), d.kind, d.selected)).collect();
        assert_eq!(
            got,
            [
                ("/", "System", DriveKind::Fixed, true),
                ("/boot/efi", "EFI", DriveKind::Boot, false),
                ("/home", "Home", DriveKind::Fixed, true),
                ("/media/me/USB Stick", "USB Stick", DriveKind::Removable, false),
                ("/mnt/nas", "nas", DriveKind::Network, false),
                ("/data", "data", DriveKind::Fixed, true),
            ]
        );
        assert_eq!(drives[0].used, 600);
        assert_eq!(linux::unescape_mount(r"/a\040b\134c"), r"/a b\c");
    }

    #[test]
    fn mac_volume_rules() {
        use DriveKind::*;
        assert_eq!(mac::classify("/", "apfs", 0), None);
        assert_eq!(mac::classify("/System/Volumes/Data", "apfs", mac::MNT_DONTBROWSE), Some((Fixed, "Macintosh HD".into())));
        assert_eq!(mac::classify("/System/Volumes/VM", "apfs", 0), None);
        assert_eq!(mac::classify("/Library/Developer/CoreSimulator/Volumes/iOS", "apfs", 0), None);
        assert_eq!(mac::classify("/Volumes/USB", "exfat", 0), Some((Removable, "USB".into())));
        assert_eq!(mac::classify("/Volumes/share", "smbfs", 0), Some((Network, "share".into())));
        assert_eq!(mac::classify("/Volumes/Hidden", "apfs", mac::MNT_DONTBROWSE), None);
        assert_eq!(mac::classify("/dev", "devfs", 0), None);
    }

    #[test]
    fn restarted_argument() {
        assert_eq!(restarted_arg(), "--restarted");
        assert!(!was_restarted());
    }
}
