//! Named pipes and account names for the background indexer, in place of the go-winio
//! pipes and `windows` SID helpers the Go app uses.
//!
//! Pipes are opened for overlapped I/O, so every wait can end on a deadline, a cancel
//! flag or the listener closing.

use std::io;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED,
    ERROR_PIPE_NOT_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, LocalFree, WAIT_OBJECT_0,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW,
    SDDL_REVISION_1,
};
use windows::Win32::Security::{IsValidSid, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_SHARE_MODE, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_ANONYMOUS, SECURITY_SQOS_PRESENT, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeServerProcessId, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};
use windows::core::{PCWSTR, PWSTR};

const POLL: Duration = Duration::from_millis(50);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn win_io(e: windows::core::Error) -> io::Error {
    let code = e.code().0 as u32;
    if code & 0xFFFF_0000 == 0x8007_0000 {
        io::Error::from_raw_os_error((code & 0xFFFF) as i32)
    } else {
        io::Error::other(e.message())
    }
}

fn is(e: &windows::core::Error, code: windows::Win32::Foundation::WIN32_ERROR) -> bool {
    e.code() == code.to_hresult()
}

/// A handle closed when dropped.
struct Owned(HANDLE);

// SAFETY: pipe and event handles may be used and closed from any thread.
unsafe impl Send for Owned {}
unsafe impl Sync for Owned {}

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

fn new_event() -> io::Result<Owned> {
    unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map(Owned).map_err(win_io)
}

/// Starts an overlapped operation on `h` and waits for it, giving up when `stop` says so.
fn overlapped(
    h: HANDLE,
    event: HANDLE,
    start: impl FnOnce(*mut OVERLAPPED) -> windows::core::Result<()>,
    stop: &dyn Fn() -> Option<io::Error>,
) -> io::Result<u32> {
    let mut ov = OVERLAPPED { hEvent: event, ..Default::default() };
    unsafe {
        let _ = ResetEvent(event);
    }
    if let Err(e) = start(&mut ov) {
        if !is(&e, ERROR_IO_PENDING) {
            return Err(win_io(e));
        }
    }
    loop {
        if unsafe { WaitForSingleObject(event, POLL.as_millis() as u32) } == WAIT_OBJECT_0 {
            break;
        }
        if let Some(err) = stop() {
            let mut n = 0u32;
            unsafe {
                let _ = CancelIoEx(h, Some(&ov));
                let _ = GetOverlappedResult(h, &ov, &mut n, true);
            }
            return Err(err);
        }
    }
    let mut n = 0u32;
    unsafe { GetOverlappedResult(h, &ov, &mut n, false) }.map_err(win_io)?;
    Ok(n)
}

/// One end of a pipe connection. Reads and writes give up at the deadline (with
/// [`io::ErrorKind::TimedOut`]) or when the cancel flag is set (with
/// [`io::ErrorKind::Interrupted`]).
pub struct PipeConn<'a> {
    h: Owned,
    event: Owned,
    pub deadline: Option<Instant>,
    pub cancel: Option<&'a AtomicBool>,
}

impl PipeConn<'_> {
    fn stop_reason(&self) -> Option<io::Error> {
        if self.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Some(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        if self.deadline.is_some_and(|d| Instant::now() >= d) {
            return Some(io::Error::new(io::ErrorKind::TimedOut, "i/o timeout"));
        }
        None
    }

    /// The process id of the pipe's server.
    pub fn server_pid(&self) -> io::Result<u32> {
        let mut pid = 0u32;
        unsafe { GetNamedPipeServerProcessId(self.h.0, &mut pid) }.map_err(win_io)?;
        Ok(pid)
    }
}

impl io::Read for PipeConn<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let len = buf.len().min(u32::MAX as usize);
        let h = self.h.0;
        let r = overlapped(
            h,
            self.event.0,
            |ov| unsafe { ReadFile(h, Some(&mut buf[..len]), None, Some(ov)) },
            &|| self.stop_reason(),
        );
        match r {
            Ok(n) => Ok(n as usize),
            Err(e)
                if e.raw_os_error().is_some_and(|c| {
                    c == ERROR_BROKEN_PIPE.0 as i32 || c == ERROR_PIPE_NOT_CONNECTED.0 as i32 || c == ERROR_NO_DATA.0 as i32
                }) =>
            {
                Ok(0) // the other end closed
            }
            Err(e) => Err(e),
        }
    }
}

impl io::Write for PipeConn<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let len = buf.len().min(u32::MAX as usize);
        let h = self.h.0;
        let n = overlapped(
            h,
            self.event.0,
            |ov| unsafe { WriteFile(h, Some(&buf[..len]), None, Some(ov)) },
            &|| self.stop_reason(),
        )?;
        Ok(n as usize)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Opens the client end of pipe `name`, retrying while every instance is busy.
pub fn dial<'a>(name: &str, deadline: Instant, cancel: Option<&'a AtomicBool>) -> io::Result<PipeConn<'a>> {
    let p = wide(name);
    loop {
        let r = unsafe {
            CreateFileW(
                PCWSTR(p.as_ptr()),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                // The server may not act as this user.
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS,
                None,
            )
        };
        match r {
            Ok(h) => return Ok(PipeConn { h: Owned(h), event: new_event()?, deadline: Some(deadline), cancel }),
            Err(e) if is(&e, ERROR_PIPE_BUSY) => {
                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
                }
                if Instant::now() >= deadline {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out waiting for the pipe"));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(win_io(e)),
        }
    }
}

/// A security descriptor made from SDDL text.
struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

unsafe impl Send for SecurityDescriptor {}
unsafe impl Sync for SecurityDescriptor {}

impl SecurityDescriptor {
    fn from_sddl(sddl: &str) -> io::Result<SecurityDescriptor> {
        let s = wide(sddl);
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(s.as_ptr()), SDDL_REVISION_1, &mut sd, None) }
            .map_err(win_io)?;
        Ok(SecurityDescriptor(sd))
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0.0)));
        }
    }
}

/// Whether `sddl` is a security descriptor Windows accepts.
#[cfg(test)]
pub fn sddl_valid(sddl: &str) -> bool {
    SecurityDescriptor::from_sddl(sddl).is_ok()
}

/// The server end of a pipe, accepting one client per instance.
pub struct PipeListener {
    name: Vec<u16>,
    sd: SecurityDescriptor,
    pending: Mutex<Option<Owned>>,
    closed: AtomicBool,
}

impl PipeListener {
    /// Creates pipe `name` with security descriptor `sddl`, as its first instance, so it
    /// fails if another program has made a pipe of that name already. Remote clients are
    /// refused.
    pub fn listen(name: &str, sddl: &str) -> io::Result<PipeListener> {
        let l = PipeListener {
            name: wide(name),
            sd: SecurityDescriptor::from_sddl(sddl)?,
            pending: Mutex::new(None),
            closed: AtomicBool::new(false),
        };
        let first = l.instance(true)?;
        *l.pending.lock().unwrap_or_else(|e| e.into_inner()) = Some(first);
        Ok(l)
    }

    fn instance(&self, first: bool) -> io::Result<Owned> {
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.sd.0.0,
            bInheritHandle: false.into(),
        };
        let mut mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first {
            mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        let h = unsafe {
            CreateNamedPipeW(
                PCWSTR(self.name.as_ptr()),
                mode,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                1 << 16,
                1 << 16,
                0,
                Some(&sa),
            )
        };
        if h.is_invalid() {
            return Err(io::Error::last_os_error());
        }
        Ok(Owned(h))
    }

    /// Waits for the next client. None once the listener is closed.
    pub fn accept(&self) -> io::Result<Option<PipeConn<'static>>> {
        if self.closed.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let pending = self.pending.lock().unwrap_or_else(|e| e.into_inner()).take();
        let h = match pending {
            Some(h) => h,
            None => self.instance(false)?,
        };
        let event = new_event()?;
        let mut ov = OVERLAPPED { hEvent: event.0, ..Default::default() };
        match unsafe { ConnectNamedPipe(h.0, Some(&mut ov)) } {
            // Connected at once, or a client connected between creating the instance and
            // now; either way no I/O is left pending.
            Ok(()) => {}
            Err(e) if is(&e, ERROR_PIPE_CONNECTED) => {}
            Err(e) if is(&e, ERROR_IO_PENDING) => loop {
                if unsafe { WaitForSingleObject(event.0, POLL.as_millis() as u32) } == WAIT_OBJECT_0 {
                    let mut n = 0u32;
                    unsafe { GetOverlappedResult(h.0, &ov, &mut n, false) }.map_err(win_io)?;
                    break;
                }
                if self.closed.load(Ordering::SeqCst) {
                    let mut n = 0u32;
                    unsafe {
                        let _ = CancelIoEx(h.0, Some(&ov));
                        let _ = GetOverlappedResult(h.0, &ov, &mut n, true);
                    }
                    return Ok(None);
                }
            },
            Err(e) => return Err(win_io(e)),
        }
        Ok(Some(PipeConn { h, event, deadline: None, cancel: None }))
    }

    /// Stops accepting clients; connections already made stay open.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

fn local_free_wstr(p: PWSTR) {
    unsafe {
        let _ = LocalFree(Some(HLOCAL(p.0 as *mut _)));
    }
}

fn sid_text(sid: PSID) -> Option<String> {
    let mut s = PWSTR::null();
    unsafe { ConvertSidToStringSidW(sid, &mut s) }.ok()?;
    let text = unsafe { s.to_string() }.ok();
    local_free_wstr(s);
    text
}

/// `sid` in Windows' own form if it is a valid account SID such as `S-1-5-21-…`.
pub fn valid_sid(sid: &str) -> Option<String> {
    let w = wide(sid);
    let mut p = PSID::default();
    unsafe { ConvertStringSidToSidW(PCWSTR(w.as_ptr()), &mut p) }.ok()?;
    let out = if unsafe { IsValidSid(p) }.as_bool() { sid_text(p) } else { None };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(p.0)));
    }
    out
}

/// The SID of the user this program runs as.
pub fn current_user_sid() -> Result<String, String> {
    use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).map_err(|e| e.message())?;
        let token = Owned(token);
        let mut need = 0u32;
        let _ = GetTokenInformation(token.0, TokenUser, None, 0, &mut need);
        let mut buf = vec![0u64; (need as usize).div_ceil(8).max(8)];
        GetTokenInformation(token.0, TokenUser, Some(buf.as_mut_ptr() as *mut _), (buf.len() * 8) as u32, &mut need)
            .map_err(|e| e.message())?;
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        sid_text(user.User.Sid).ok_or_else(|| "The account could not be read.".to_string())
    }
}

/// The pipe's security: the system, administrators and the given user may use it, and no
/// one over the network.
pub fn pipe_security(user: &str) -> String {
    let mut sd = String::from("D:P(D;;GA;;;NU)(A;;GA;;;SY)(A;;GA;;;BA)");
    if let Some(s) = valid_sid(user) {
        sd.push_str(&format!("(A;;GRGW;;;{s})"));
    }
    sd
}
