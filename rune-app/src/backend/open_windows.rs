//! Windows parts of opening files, ported from `open_windows.go` and `cleanup_windows.go`.

use std::os::windows::process::CommandExt;
use std::process::Command;

use windows::Win32::Foundation::GetLastError;
use windows::Win32::System::Com::COINIT_DISABLE_OLE1DDE;
use windows::Win32::UI::Shell::{ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::PCWSTR;

use crate::backend::cleanup::platform::{ComThread, wide};

/// Inspect only a plain folder link. Programs and links with arguments still go
/// through the normal confirmation dialog. Never ask the shell to run the link.
pub(crate) fn shortcut_folder(path: &str) -> Option<String> {
    use windows::core::Interface;
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, IPersistFile, STGM_READ};
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    let _com = ComThread::init(COINIT_DISABLE_OLE1DDE);
    let mut target = vec![0u16; 32768];
    let mut args = [0u16; 1024];
    // SAFETY: COM is initialized for this worker. Input is NUL-terminated, and
    // GetArguments and GetPath receive the actual lengths of the output slices.
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let file: IPersistFile = link.cast().ok()?;
        file.Load(PCWSTR(wide(path).as_ptr()), STGM_READ).ok()?;
        link.GetArguments(&mut args).ok()?;
        if args[0] != 0 { return None; }
        link.GetPath(&mut target, std::ptr::null_mut(), 0).ok()?;
    }
    let path = String::from_utf16(&target[..target.iter().position(|&u| u == 0)?]).ok()?;
    let folder = std::path::Path::new(&path);
    let local_disk = matches!(
        folder.components().next(),
        Some(std::path::Component::Prefix(prefix))
            if matches!(prefix.kind(), std::path::Prefix::Disk(_))
    );
    (local_disk && folder.is_absolute() && folder.is_dir()).then_some(path)
}

#[test]
fn folder_shortcuts_resolve_without_launching() {
    use windows::core::Interface;
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, IPersistFile};
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    let _com = ComThread::init(COINIT_DISABLE_OLE1DDE);
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("sample folder");
    std::fs::create_dir(&target).unwrap();
    let path = dir.path().join("folder.lnk");
    let name = path.to_str().unwrap();
    // SAFETY: Both calls use NUL-terminated names in this test's private directory.
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
        link.SetPath(PCWSTR(wide(target.to_str().unwrap()).as_ptr())).unwrap();
        let file: IPersistFile = link.cast().unwrap();
        file.Save(PCWSTR(wide(name).as_ptr()), true).unwrap();
    }
    let resolved = shortcut_folder(name).expect("folder shortcut resolves");
    assert_eq!(
        std::fs::canonicalize(&resolved).unwrap(),
        std::fs::canonicalize(&target).unwrap()
    );
}

const SE_ERR_NOASSOC: isize = 31;
const ERROR_NO_ASSOCIATION: u32 = 1155;

fn shell_execute(verb: Option<&str>, file: &[u16]) -> Result<(), (isize, u32)> {
    let verb = verb.map(wide);
    let verb_ptr = verb.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr()));
    // SAFETY: both strings are NUL-terminated and outlive the call.
    let h = unsafe { ShellExecuteW(None, verb_ptr, PCWSTR(file.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL) };
    let code = h.0 as isize;
    if code > 32 {
        return Ok(());
    }
    // SAFETY: reads this thread's last error.
    let last = unsafe { GetLastError() }.0;
    Err((code, last))
}

fn describe(code: isize, last: u32) -> String {
    let err = if last != 0 { last as i32 } else { code as i32 };
    crate::backend::cleanup::os_error_text(&std::io::Error::from_raw_os_error(err))
}

/// Opens p as Explorer does on a double-click, or with reveal shows it selected in an
/// Explorer window.
pub(super) fn launch(p: &str, reveal: bool) -> Result<(), String> {
    // The shell needs COM on the calling thread, and some handlers need a single-threaded
    // apartment.
    let _com = ComThread::init(COINIT_DISABLE_OLE1DDE);
    let file = wide(p);
    if reveal {
        // SAFETY: `file` is NUL-terminated; the item list is freed below.
        let pidl = unsafe { ILCreateFromPathW(PCWSTR(file.as_ptr())) };
        if !pidl.is_null() {
            // SAFETY: `pidl` is a valid absolute item list from ILCreateFromPathW.
            let r = unsafe { SHOpenFolderAndSelectItems(pidl, None, 0) };
            // SAFETY: frees the list allocated above, once.
            unsafe { ILFree(Some(pidl)) };
            if r.is_ok() {
                return Ok(());
            }
        }
        return Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{p}\""))
            .spawn()
            .map(|_| ())
            .map_err(|e| crate::backend::cleanup::os_error_text(&e));
    }
    match shell_execute(None, &file) {
        Ok(()) => Ok(()),
        Err((code, last)) if code == SE_ERR_NOASSOC || last == ERROR_NO_ASSOCIATION => {
            // No program is set for this type: let the user choose one, as Explorer does.
            shell_execute(Some("openas"), &file).map_err(|(c, l)| describe(c, l))
        }
        Err((code, last)) => Err(describe(code, last)),
    }
}

/// Shows the Windows "Open with" dialog for p.
pub(super) fn open_with(p: &str) -> Result<(), String> {
    let _com = ComThread::init(windows::Win32::System::Com::COINIT(0));
    shell_execute(Some("openas"), &wide(p)).map_err(|(c, l)| describe(c, l))
}
