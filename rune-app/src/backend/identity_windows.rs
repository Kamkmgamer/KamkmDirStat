//! Who signed a program, checked with Windows Authenticode (a port of the Go app's
//! `internal/history/identity_windows.go`), plus the small process lookups the history needs
//! for processes on this computer.

use super::history_store::HistProcess;
use std::collections::HashMap;
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_INVALID_PARAMETER, FILETIME, GENERIC_READ, HANDLE, HWND, STILL_ACTIVE,
};
use windows::Win32::Security::Cryptography::Catalog::{
    CATALOG_INFO, CryptCATAdminAcquireContext2, CryptCATAdminCalcHashFromFileHandle2,
    CryptCATAdminEnumCatalogFromHash, CryptCATAdminReleaseCatalogContext, CryptCATCatalogInfoFromContext,
};
use windows::Win32::Security::Cryptography::{CERT_NAME_SIMPLE_DISPLAY_TYPE, CertGetNameStringW};
use windows::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_CATALOG_INFO, WINTRUST_DATA, WINTRUST_DATA_0,
    WINTRUST_DATA_UNION_CHOICE, WINTRUST_FILE_INFO, WTD_CACHE_ONLY_URL_RETRIEVAL, WTD_CHOICE_CATALOG,
    WTD_CHOICE_FILE, WTD_REVOCATION_CHECK_NONE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE,
    WTD_STATEACTION_VERIFY, WTD_UI_NONE, WTHelperGetProvCertFromChain, WTHelperGetProvSignerFromChain,
    WTHelperProvDataFromStateData, WinVerifyTrust,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_BEGIN, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING, SetFilePointerEx,
};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::core::{PCWSTR, PWSTR};

#[derive(Clone, PartialEq, Eq, Hash)]
struct IdentityKey {
    path: String,
    size: u64,
    mod_time: u128,
}

#[derive(Clone, Default)]
struct Identity {
    publisher: String,
    signed: Option<bool>,
}

static IDENTITIES: Mutex<Option<HashMap<IdentityKey, Identity>>> = Mutex::new(None);

struct CatAdminSlot {
    tried: bool,
    handle: isize,
}

impl CatAdminSlot {
    const fn new() -> Self {
        Self { tried: false, handle: 0 }
    }

    fn get(&mut self, sha256: bool) -> isize {
        if !self.tried {
            self.tried = true;
            let alg_buf: Vec<u16>;
            let alg = if sha256 {
                alg_buf = "SHA256".encode_utf16().chain(std::iter::once(0)).collect();
                PCWSTR(alg_buf.as_ptr())
            } else {
                PCWSTR::null()
            };
            let mut admin: isize = 0;
            if unsafe { CryptCATAdminAcquireContext2(&mut admin, None, alg, None, None) }.is_ok() {
                self.handle = admin;
            }
        }
        self.handle
    }
}

static CAT_ADMIN_SHA256: Mutex<CatAdminSlot> = Mutex::new(CatAdminSlot::new());
static CAT_ADMIN_SHA1: Mutex<CatAdminSlot> = Mutex::new(CatAdminSlot::new());

/// Checks the executable on disk (`p.cmd`) and fills in `publisher` and `signed`. Paths that
/// cannot be read stay unknown (`signed: None`); `Some(false)` means Windows examined the file
/// but did not verify a signature. Results are cached by path, size and modification time.
pub fn identify_process(mut p: HistProcess) -> HistProcess {
    let path = p.cmd.trim();
    if path.is_empty() || path == "." {
        return p;
    }
    let Ok(meta) = std::fs::metadata(path) else { return p };
    if meta.is_dir() {
        return p;
    }
    let key = IdentityKey {
        path: p.executable(),
        size: meta.len(),
        mod_time: meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    };
    let cached = IDENTITIES.lock().ok().and_then(|m| m.as_ref().and_then(|m| m.get(&key).cloned()));
    let identity = match cached {
        Some(i) => i,
        None => {
            let i = verify_executable(Path::new(path));
            if let Ok(mut m) = IDENTITIES.lock() {
                let m = m.get_or_insert_with(HashMap::new);
                if m.len() >= 2048 {
                    m.clear();
                }
                m.insert(key, i.clone());
            }
            i
        }
    };
    p.publisher = identity.publisher;
    p.signed = identity.signed;
    p
}

fn wide(s: &Path) -> Vec<u16> {
    s.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

/// Checks the file's own Authenticode signature and, when it has none, the catalogs Windows
/// uses to sign most of its own programs, such as cmd.exe and conhost.exe.
fn verify_executable(path: &Path) -> Identity {
    let path16 = wide(path);
    let mut file = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(path16.as_ptr()),
        ..Default::default()
    };
    let (mut signed, mut publisher) = verify_trust(WTD_CHOICE_FILE, WINTRUST_DATA_0 { pFile: &mut file });
    if !signed {
        (signed, publisher) = verify_catalog_signature(&path16);
    }
    Identity { publisher, signed: Some(signed) }
}

/// Runs WinVerifyTrust and, when the signature is valid, names its signer.
fn verify_trust(choice: WINTRUST_DATA_UNION_CHOICE, info: WINTRUST_DATA_0) -> (bool, String) {
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: choice,
        Anonymous: info,
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_REVOCATION_CHECK_NONE | WTD_CACHE_ONLY_URL_RETRIEVAL,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    let hwnd = HWND(-1isize as *mut c_void); // INVALID_HANDLE_VALUE: no UI
    let status = unsafe { WinVerifyTrust(hwnd, &mut action, &mut data as *mut _ as *mut c_void) };
    let publisher = if status == 0 { trust_signer(data.hWVTStateData) } else { String::new() };
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    unsafe {
        let _ = WinVerifyTrust(hwnd, &mut action, &mut data as *mut _ as *mut c_void);
    }
    (status == 0, publisher)
}

/// Names the certificate that signed the file or its catalog: the first certificate in the
/// signer's chain.
fn trust_signer(state: HANDLE) -> String {
    unsafe {
        let provider = WTHelperProvDataFromStateData(state);
        if provider.is_null() {
            return String::new();
        }
        let signer = WTHelperGetProvSignerFromChain(provider, 0, false, 0);
        if signer.is_null() {
            return String::new();
        }
        let cert = WTHelperGetProvCertFromChain(signer, 0);
        if cert.is_null() || (*cert).pCert.is_null() {
            return String::new();
        }
        // The certificate belongs to WinVerifyTrust until its state is closed.
        let ctx = (*cert).pCert;
        let n = CertGetNameStringW(ctx, CERT_NAME_SIMPLE_DISPLAY_TYPE, 0, None, None);
        if n <= 1 {
            return String::new();
        }
        let mut buf = vec![0u16; n as usize];
        if CertGetNameStringW(ctx, CERT_NAME_SIMPLE_DISPLAY_TYPE, 0, None, Some(&mut buf)) <= 1 {
            return String::new();
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }
}

/// Looks the file's hash up in the system catalogs, trying SHA-256, which current catalogs
/// use, before SHA-1 for older ones.
fn verify_catalog_signature(path16: &[u16]) -> (bool, String) {
    let file = unsafe {
        CreateFileW(
            PCWSTR(path16.as_ptr()),
            GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    };
    let Ok(file) = file else { return (false, String::new()) };
    let mut result = (false, String::new());
    for (slot, sha256) in [(&CAT_ADMIN_SHA256, true), (&CAT_ADMIN_SHA1, false)] {
        let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        let admin = guard.get(sha256);
        if admin == 0 {
            continue;
        }
        let r = verify_catalog_hash(admin, file, path16);
        drop(guard);
        if r.0 {
            result = r;
            break;
        }
    }
    unsafe {
        let _ = CloseHandle(file);
    }
    result
}

fn verify_catalog_hash(admin: isize, file: HANDLE, path16: &[u16]) -> (bool, String) {
    unsafe {
        if SetFilePointerEx(file, 0, None, FILE_BEGIN).is_err() {
            return (false, String::new());
        }
        let mut hash = [0u8; 64];
        let mut size = hash.len() as u32;
        if CryptCATAdminCalcHashFromFileHandle2(admin, file, &mut size, Some(hash.as_mut_ptr()), None).is_err()
            || size == 0
            || size as usize > hash.len()
        {
            return (false, String::new());
        }
        let catalog = CryptCATAdminEnumCatalogFromHash(admin, &hash[..size as usize], None, None);
        if catalog == 0 {
            return (false, String::new());
        }
        let mut info = CATALOG_INFO { cbStruct: size_of::<CATALOG_INFO>() as u32, ..Default::default() };
        let r = if CryptCATCatalogInfoFromContext(catalog, &mut info, 0).is_err() {
            (false, String::new())
        } else {
            let tag: Vec<u16> = hash[..size as usize]
                .iter()
                .map(|b| format!("{b:02X}"))
                .collect::<String>()
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let mut member = WINTRUST_CATALOG_INFO {
                cbStruct: size_of::<WINTRUST_CATALOG_INFO>() as u32,
                pcwszCatalogFilePath: PCWSTR(info.wszCatalogFile.as_ptr()),
                pcwszMemberTag: PCWSTR(tag.as_ptr()),
                pcwszMemberFilePath: PCWSTR(path16.as_ptr()),
                hMemberFile: file,
                pbCalculatedFileHash: hash.as_mut_ptr(),
                cbCalculatedFileHash: size,
                hCatAdmin: admin,
                ..Default::default()
            };
            verify_trust(WTD_CHOICE_CATALOG, WINTRUST_DATA_0 { pCatalog: &mut member })
        };
        let _ = CryptCATAdminReleaseCatalogContext(admin, catalog, 0);
        r
    }
}

fn filetime_unix_secs(ft: FILETIME) -> f64 {
    let ticks = ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64;
    ticks as f64 / 1e7 - 11_644_473_600.0
}

/// Whether a process that left the busiest-process list still runs. `p.start` is its start
/// time in Unix seconds, so a later process that reuses the PID does not count.
pub fn process_alive(p: &HistProcess) -> Option<bool> {
    let pid = u32::try_from(p.pid).ok()?;
    if pid == 0 {
        return None;
    }
    unsafe {
        let handle = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => h,
            Err(e) if e.code() == ERROR_INVALID_PARAMETER.to_hresult() => return Some(false),
            Err(_) => return None,
        };
        let mut code = 0u32;
        let mut alive = None;
        if GetExitCodeProcess(handle, &mut code).is_ok() {
            alive = Some(code == STILL_ACTIVE.0 as u32);
        }
        if alive == Some(true) && p.start > 0 {
            let (mut created, mut exited, mut kernel, mut user) =
                (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
            if GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user).is_ok()
                && (filetime_unix_secs(created) - p.start as f64).abs() > 2.0
            {
                alive = Some(false); // the PID now belongs to another process
            }
        }
        let _ = CloseHandle(handle);
        alive
    }
}

/// The full path of a running process's executable, when Windows lets this app read it.
pub fn process_image_path(pid: u32) -> Option<String> {
    if pid == 0 || pid == 4 {
        return None; // System Idle Process and System have no image file
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = vec![0u16; 1024];
        let mut size = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut size).is_ok();
        let _ = CloseHandle(handle);
        if !ok || size == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..size as usize]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn system_root() -> String {
        std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into())
    }

    #[test]
    fn identity_system_library_is_signed() {
        let path = format!(r"{}\System32\kernel32.dll", system_root());
        let p = identify_process(HistProcess { cmd: path, ..Default::default() });
        assert_eq!(p.signed, Some(true), "Windows system library was not verified: {p:?}");
    }

    /// Most Windows programs carry no signature of their own; Windows signs them in its catalogs.
    #[test]
    fn identity_catalog_signed_and_unsigned() {
        for name in [r"System32\conhost.exe", r"System32\cmd.exe"] {
            let p = identify_process(HistProcess { cmd: format!(r"{}\{name}", system_root()), ..Default::default() });
            assert!(p.signed == Some(true) && !p.publisher.is_empty(), "catalog-signed {name} was not verified: {p:?}");
        }
        let dir = crate::backend::history_store::tests::TempDir::new("unsigned");
        let unsigned = dir.path().join("unsigned.exe");
        std::fs::write(&unsigned, b"MZ not a real program").unwrap();
        let p = identify_process(HistProcess { cmd: unsigned.to_string_lossy().into(), ..Default::default() });
        assert_eq!(p.signed, Some(false), "an unsigned file was reported as signed: {p:?}");
    }

    #[test]
    fn this_process_is_alive_and_has_a_path() {
        let pid = std::process::id();
        let path = process_image_path(pid).expect("own image path");
        assert!(path.to_lowercase().ends_with(".exe"), "{path}");
        let start = unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).unwrap();
            let (mut c, mut e, mut k, mut u) = Default::default();
            GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u).unwrap();
            let _ = CloseHandle(h);
            filetime_unix_secs(c)
        };
        let me = HistProcess { pid: pid as i64, start: start as i64, ..Default::default() };
        assert_eq!(process_alive(&me), Some(true));
        let reused = HistProcess { pid: pid as i64, start: start as i64 - 1000, ..Default::default() };
        assert_eq!(process_alive(&reused), Some(false), "a reused PID counted as the same process");
    }
}
