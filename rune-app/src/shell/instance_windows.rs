//! One copy of the app at a time on Windows (Go: `claimSingleInstance`): a named mutex held for
//! the life of the process, and the registered window message a later launch broadcasts to
//! bring the running copy's window back.

use super::instance_names;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, LPARAM, WAIT_ABANDONED,
    WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, HWND_BROADCAST, PostMessageW, RegisterWindowMessageW,
};
use windows::core::PCWSTR;

pub(super) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The registered message id of `name`, or 0.
pub(super) fn register_message(name: &str) -> u32 {
    let w = wide(name);
    unsafe { RegisterWindowMessageW(PCWSTR(w.as_ptr())) }
}

/// The owned mutex. Dropping it releases and closes it; it must be dropped on the thread that
/// claimed it, as Windows mutexes belong to a thread.
pub struct MutexGuard {
    handle: isize,
}

impl Drop for MutexGuard {
    fn drop(&mut self) {
        let h = HANDLE(self.handle as *mut _);
        unsafe {
            let _ = ReleaseMutex(h);
            let _ = CloseHandle(h);
        }
    }
}

/// What claiming the mutex came to.
pub enum Claim {
    /// This process owns it now.
    Owned(MutexGuard),
    /// Another process owns it.
    Busy,
    /// Another process owns it with administrator rights, which this one lacks.
    Denied,
    /// The mutex could not be made; starting is better than refusing to.
    Unavailable,
}

/// Claims mutex `name`, waiting up to `wait_ms` for another owner to let go.
pub fn claim_named(name: &str, wait_ms: u32) -> Claim {
    let w = wide(name);
    let handle = match unsafe { CreateMutexW(None, false, PCWSTR(w.as_ptr())) } {
        Ok(h) => h,
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => return Claim::Denied,
        Err(_) => return Claim::Unavailable,
    };
    // Whether it already existed doesn't matter: the wait decides.
    let _existed = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    let event = unsafe { WaitForSingleObject(handle, wait_ms) };
    if event == WAIT_OBJECT_0 || event == WAIT_ABANDONED {
        return Claim::Owned(MutexGuard { handle: handle.0 as isize });
    }
    unsafe {
        let _ = CloseHandle(handle);
    }
    Claim::Busy
}

/// Claims the app's mutex ([`super::APP_MUTEX`]) for this process (see
/// `super::claim_single_instance`).
pub fn claim_app(restarted: bool) -> bool {
    let wait = if restarted { 15_000 } else { 0 };
    match claim_named(&instance_names().0, wait) {
        Claim::Owned(guard) => {
            // Held for the life of the process: it ends after every file is closed, and the
            // system lets go of the mutex with it.
            std::mem::forget(guard);
            true
        }
        Claim::Unavailable => true,
        Claim::Busy | Claim::Denied => {
            show_running_instance();
            false
        }
    }
}

/// Asks the running copy to show its window (Go: `showRunningInstance`).
pub fn show_running_instance() {
    let msg = register_message(&instance_names().1);
    if msg == 0 {
        return;
    }
    unsafe {
        // Let the running copy take the foreground, which Windows otherwise refuses it.
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let _ = PostMessageW(Some(HWND_BROADCAST), msg, WPARAM(0), LPARAM(0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::SHOW_WINDOW_MESSAGE;
    use windows::Win32::System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};

    fn exists(name: &str) -> bool {
        let w = wide(name);
        match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(w.as_ptr())) } {
            Ok(h) => {
                unsafe {
                    let _ = CloseHandle(h);
                }
                true
            }
            Err(_) => false,
        }
    }

    #[test]
    fn a_second_claim_is_refused_until_the_first_lets_go() {
        // A name of this test's own, so a running app (Go or Rust) is never disturbed.
        let name = format!(r"Local\KamkmDirStat.Test.{}.{}", std::process::id(), line!());
        assert!(!exists(&name));
        let first = match claim_named(&name, 0) {
            Claim::Owned(g) => g,
            _ => panic!("the first claim owns the mutex"),
        };
        assert!(exists(&name), "the mutex exists while it is held");

        // Another thread stands for a second launch.
        let n = name.clone();
        let second = std::thread::spawn(move || matches!(claim_named(&n, 0), Claim::Busy)).join().unwrap();
        assert!(second, "a second launch finds the mutex taken");

        // A restarted copy waits; it gets the mutex once the first lets go.
        let n = name.clone();
        let waiter = std::thread::spawn(move || matches!(claim_named(&n, 5_000), Claim::Owned(_)));
        std::thread::sleep(std::time::Duration::from_millis(150));
        drop(first);
        assert!(waiter.join().unwrap(), "a restarted copy takes over when the old one exits");
        assert!(!exists(&name), "the mutex goes with its last handle");
    }

    #[test]
    fn the_show_message_is_registered() {
        assert_ne!(register_message(SHOW_WINDOW_MESSAGE), 0);
        assert_eq!(register_message(SHOW_WINDOW_MESSAGE), register_message(SHOW_WINDOW_MESSAGE));
    }
}
