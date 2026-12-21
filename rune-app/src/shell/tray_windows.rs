//! The notification-area icon on Windows (Go: `backgroundWindow`), on a hidden top-level
//! window of its own thread. The same window receives the message a second launch broadcasts
//! ([`super::SHOW_WINDOW_MESSAGE`]) and Explorer's `TaskbarCreated`, after which the icon is
//! added again.
//!
//! Rune's own tray has no balloon notice, which the Go app shows the first time the window
//! is hidden, so the icon is made here with `Shell_NotifyIconW` as Go does.

use super::instance_windows::{register_message, wide};
use super::{TRAY_EXIT_LABEL, TRAY_NOTICE_MESSAGE, TRAY_NOTICE_TITLE, TRAY_OPEN_LABEL, TRAY_TOOLTIP};
use crate::ui::state::AppState;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DispatchMessageW, GetCursorPos,
    GetMessageW, GetSystemMetrics, HICON, IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTCOLOR, LR_SHARED, LoadIconW,
    LoadImageW, MF_STRING, MSG, MSGFLT_ALLOW, PostMessageW, RegisterClassW, SM_CXSMICON, SM_CYSMICON,
    SetForegroundWindow, SetMenuDefaultItem, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage,
    WINDOW_EX_STYLE, WM_APP, WM_CONTEXTMENU, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW,
    WS_EX_TOOLWINDOW, WS_OVERLAPPED, ChangeWindowMessageFilterEx,
    WM_DEVICECHANGE, DBT_DEVICEARRIVAL, DBT_DEVICEREMOVECOMPLETE, DBT_DEVNODES_CHANGED,
};
use windows::core::PCWSTR;

const TRAY_MESSAGE: u32 = WM_APP + 41;
const NOTICE_MESSAGE: u32 = WM_APP + 42;
const REMOVE_MESSAGE: u32 = WM_APP + 43;
const ICON_ID: u32 = 1;
const OPEN_COMMAND: usize = 1;
const EXIT_COMMAND: usize = 2;
/// The program icon's resource id, as winresource embeds it.
const ICON_RESOURCE: usize = 1;

static HWND_VALUE: AtomicIsize = AtomicIsize::new(0);
static ICON_ADDED: AtomicBool = AtomicBool::new(false);
/// Set once the app exits, so a restarted Explorer doesn't get the icon back.
static EXITING: AtomicBool = AtomicBool::new(false);
static SHOW_MSG: AtomicU32 = AtomicU32::new(0);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
static ICON: AtomicIsize = AtomicIsize::new(0);
static HANDLE: OnceLock<Mutex<rune::AppHandle<AppState>>> = OnceLock::new();

/// Whether the icon is in the notification area.
pub fn icon_shown() -> bool {
    ICON_ADDED.load(Ordering::SeqCst)
}

fn post(msg: u32) {
    let h = HWND_VALUE.load(Ordering::SeqCst);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(h as *mut _)), msg, WPARAM(0), LPARAM(0));
        }
    }
}

/// Shows the one-time notice beside the icon.
pub fn show_notice() {
    post(NOTICE_MESSAGE);
}

/// Takes the icon off the notification area now (the app is exiting).
pub fn remove_icon() {
    EXITING.store(true, Ordering::SeqCst);
    let h = HWND_VALUE.load(Ordering::SeqCst);
    if h != 0 && ICON_ADDED.swap(false, Ordering::SeqCst) {
        // Done here rather than posted: the process may end before the tray thread runs.
        let data = icon_data(HWND(h as *mut _));
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &data);
        }
        post(REMOVE_MESSAGE);
    }
}

fn with_app(f: impl FnOnce(&mut AppState, &mut rune::Tx) + Send + 'static) {
    if let Some(h) = HANDLE.get() {
        h.lock().unwrap_or_else(|e| e.into_inner()).update(f);
    }
}

/// Starts the tray thread and waits briefly for the icon, so the first close already knows
/// whether it can hide the window.
pub fn start(handle: rune::AppHandle<AppState>) {
    if HANDLE.set(Mutex::new(handle)).is_err() {
        return;
    }
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new().name("tray".into()).spawn(move || {
        let hwnd = match create_window() {
            Ok(h) => h,
            Err(e) => {
                eprintln!("Background mode is unavailable: {e}");
                let _ = ready_tx.send(());
                return;
            }
        };
        HWND_VALUE.store(hwnd.0 as isize, Ordering::SeqCst);
        if let Err(e) = add_icon(hwnd) {
            eprintln!("Background mode is unavailable: {e}");
        }
        let _ = ready_tx.send(());
        let mut msg = MSG::default();
        unsafe {
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    });
    if spawned.is_ok() {
        let _ = ready_rx.recv_timeout(Duration::from_secs(3));
    }
}

fn create_window() -> Result<HWND, String> {
    SHOW_MSG.store(register_message(&super::instance_names().1), Ordering::SeqCst);
    TASKBAR_CREATED.store(register_message("TaskbarCreated"), Ordering::SeqCst);
    let instance = unsafe { GetModuleHandleW(None) }.map_err(|e| e.to_string())?;
    let class = wide("KamkmDirStat.Tray");
    let wc = WNDCLASSW {
        lpfnWndProc: Some(wndproc),
        hInstance: instance.into(),
        lpszClassName: PCWSTR(class.as_ptr()),
        ..Default::default()
    };
    if unsafe { RegisterClassW(&wc) } == 0 {
        return Err("could not register the notification-area window".into());
    }
    let title = wide("KamkmDirStat");
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(WS_EX_TOOLWINDOW.0),
            PCWSTR(class.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
    .map_err(|e| format!("could not make the notification-area window: {e}"))?;
    // A copy started without administrator rights may still ask an elevated copy to show.
    for msg in [SHOW_MSG.load(Ordering::SeqCst), TASKBAR_CREATED.load(Ordering::SeqCst)] {
        if msg != 0 {
            unsafe {
                let _ = ChangeWindowMessageFilterEx(hwnd, msg, MSGFLT_ALLOW, None);
            }
        }
    }
    Ok(hwnd)
}

fn copy_wide(dst: &mut [u16], s: &str) {
    let n = dst.len() - 1;
    for (d, c) in dst.iter_mut().zip(s.encode_utf16().take(n)) {
        *d = c;
    }
}

fn icon_data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: ICON_ID,
        uCallbackMessage: TRAY_MESSAGE,
        ..Default::default()
    }
}

fn load_icon() -> HICON {
    let cached = ICON.load(Ordering::SeqCst);
    if cached != 0 {
        return HICON(cached as *mut _);
    }
    let icon = unsafe {
        let (w, h) = (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON));
        GetModuleHandleW(None)
            .ok()
            .and_then(|m| {
                LoadImageW(Some(m.into()), PCWSTR(ICON_RESOURCE as *const u16), IMAGE_ICON, w, h, LR_DEFAULTCOLOR | LR_SHARED).ok()
            })
            .map(|h| HICON(h.0))
            .or_else(|| LoadIconW(None, IDI_APPLICATION).ok())
            .unwrap_or_default()
    };
    ICON.store(icon.0 as isize, Ordering::SeqCst);
    icon
}

fn add_icon(hwnd: HWND) -> Result<(), String> {
    let mut data = icon_data(hwnd);
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    data.hIcon = load_icon();
    copy_wide(&mut data.szTip, TRAY_TOOLTIP);
    if unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool() {
        ICON_ADDED.store(true, Ordering::SeqCst);
        Ok(())
    } else {
        Err("could not add the notification-area icon".into())
    }
}

fn notice(hwnd: HWND) {
    if !icon_shown() {
        return;
    }
    let mut data = icon_data(hwnd);
    data.uFlags = NIF_INFO;
    data.dwInfoFlags = NIIF_INFO;
    copy_wide(&mut data.szInfoTitle, TRAY_NOTICE_TITLE);
    copy_wide(&mut data.szInfo, TRAY_NOTICE_MESSAGE);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
    }
}

fn show_app() {
    with_app(|s, _| super::show_window(s));
}

fn show_menu(hwnd: HWND) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let (open, exit) = (wide(TRAY_OPEN_LABEL), wide(TRAY_EXIT_LABEL));
        let _ = AppendMenuW(menu, MF_STRING, OPEN_COMMAND, PCWSTR(open.as_ptr()));
        let _ = AppendMenuW(menu, MF_STRING, EXIT_COMMAND, PCWSTR(exit.as_ptr()));
        let _ = SetMenuDefaultItem(menu, OPEN_COMMAND as u32, 0);
        // Windows dismisses a notification-area menu on an outside click only when its window
        // is in the foreground, and the empty message afterwards is part of the same workaround.
        let _ = SetForegroundWindow(hwnd);
        let mut at = POINT::default();
        let _ = GetCursorPos(&mut at);
        let cmd = TrackPopupMenu(menu, TPM_RIGHTBUTTON | TPM_RETURNCMD, at.x, at.y, None, hwnd, None);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        match cmd.0 as usize {
            OPEN_COMMAND => show_app(),
            EXIT_COMMAND => with_app(|s, tx| super::exit(s, tx)),
            _ => {}
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let show_msg = SHOW_MSG.load(Ordering::SeqCst);
    let taskbar = TASKBAR_CREATED.load(Ordering::SeqCst);
    match msg {
        WM_DEVICECHANGE if matches!(wparam.0 as u32, DBT_DEVICEARRIVAL | DBT_DEVICEREMOVECOMPLETE | DBT_DEVNODES_CHANGED) => {
            with_app(|s, _| {
                if s.drive_watch.is_some() {
                    s.refresh_drives();
                }
            });
            LRESULT(1)
        }
        TRAY_MESSAGE => {
            match lparam.0 as u32 {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => show_app(),
                WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
                _ => {}
            }
            LRESULT(0)
        }
        NOTICE_MESSAGE => {
            notice(hwnd);
            LRESULT(0)
        }
        REMOVE_MESSAGE => LRESULT(0),
        m if m != 0 && m == show_msg => {
            show_app();
            LRESULT(0)
        }
        m if m != 0 && m == taskbar => {
            // Explorer (re)started: the icon must be added again, unless the app is exiting.
            if !EXITING.load(Ordering::SeqCst) {
                ICON_ADDED.store(false, Ordering::SeqCst);
                let _ = add_icon(hwnd);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
