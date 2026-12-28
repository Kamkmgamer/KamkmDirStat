//! The background indexer and the Windows API, ported from `service_windows.go`.
//!
//! The background indexer is this program running as a Windows service under the system
//! account, which may read drives directly. It keeps live indexes of every drive and
//! answers searches over a named pipe that only the user who set it up and administrators
//! may open. Setting it up copies the program to Program Files, where other users cannot
//! replace it.

use super::indexer::DriveIndexer;
use super::pipe::{self, PipeConn, PipeListener};
use super::{IndexServiceReply, IndexServiceRequest, Status};
use crate::backend::drives::is_elevated;
use crate::backend::search::{self, Query, QueryResult};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, mpsc};
use std::time::{Duration, Instant};
use windows::Win32::System::Services::*;
use windows::core::{PCWSTR, PWSTR};

pub const INDEX_SERVICE_NAME: &str = "KamkmDirStatIndex";
pub const INDEX_PIPE_NAME: &str = r"\\.\pipe\KamkmDirStatIndex";
/// In Program Files.
const INDEX_SERVICE_DIR: &str = "KamkmDirStat Index";
const INDEX_SERVICE_EXE: &str = "KamkmDirStatIndex.exe";

/// The messages for the exit codes of the elevated helper that sets the service up.
pub fn setup_failure(code: u32) -> Option<&'static str> {
    Some(match code {
        2 => "The background indexer could not be copied to Program Files.",
        3 => "The background indexer could not be registered with Windows.",
        4 => "The background indexer was set up but did not start. Check that no security program blocks it.",
        5 => "The background indexer could not be removed.",
        6 => "The account to give access to is not valid.",
        _ => return None,
    })
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// This window's own indexes, used when the background indexer does not answer.
static APP_INDEX: LazyLock<Arc<DriveIndexer>> = LazyLock::new(|| Arc::new(DriveIndexer::new(false, None)));

/// Identifies this program file: the start of its SHA-256 in hex, or "" if it cannot be
/// read. A service whose build differs is outdated.
pub fn build_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        use sha2::{Digest, Sha256};
        let Ok(exe) = std::env::current_exe() else { return String::new() };
        let Ok(mut f) = std::fs::File::open(exe) else { return String::new() };
        let mut h = Sha256::new();
        let mut buf = vec![0u8; 1 << 16];
        loop {
            match f.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => h.update(&buf[..n]),
                Err(_) => return String::new(),
            }
        }
        h.finalize()[..12].iter().map(|b| format!("{b:02x}")).collect()
    })
}

// ---------------------------------------------------------------------------------------
// The service control manager

/// A service control manager handle, closed when dropped.
struct Sc(SC_HANDLE);

impl Drop for Sc {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseServiceHandle(self.0);
        }
    }
}

fn open_scm(access: u32) -> Option<Sc> {
    unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), access) }.ok().map(Sc)
}

fn open_service(scm: &Sc, access: u32) -> Option<Sc> {
    let name = wide(INDEX_SERVICE_NAME);
    unsafe { OpenServiceW(scm.0, PCWSTR(name.as_ptr()), access) }.ok().map(Sc)
}

fn query_status(s: &Sc) -> Option<SERVICE_STATUS_PROCESS> {
    let mut st = SERVICE_STATUS_PROCESS::default();
    let size = std::mem::size_of::<SERVICE_STATUS_PROCESS>();
    // SAFETY: the slice covers st exactly.
    let buf = unsafe { std::slice::from_raw_parts_mut(&mut st as *mut _ as *mut u8, size) };
    let mut need = 0u32;
    unsafe { QueryServiceStatusEx(s.0, SC_STATUS_PROCESS_INFO, Some(buf), &mut need) }.ok()?;
    Some(st)
}

/// The service's state and process id, without needing administrator rights. The state
/// is "" when it is not set up.
pub fn query_index_service() -> (String, u32) {
    let Some(scm) = open_scm(SC_MANAGER_CONNECT) else { return (String::new(), 0) };
    let Some(s) = open_service(&scm, SERVICE_QUERY_STATUS) else { return (String::new(), 0) };
    let Some(st) = query_status(&s) else { return ("stopped".into(), 0) };
    match st.dwCurrentState {
        SERVICE_RUNNING => ("running".into(), st.dwProcessId),
        SERVICE_STOPPED => ("stopped".into(), 0),
        _ => ("starting".into(), st.dwProcessId),
    }
}

// ---------------------------------------------------------------------------------------
// Talking to the background indexer

/// Reads one line, of any length, ending in '\n'.
fn read_reply_line(r: &mut impl BufRead) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    r.read_until(b'\n', &mut line)?;
    if line.last() != Some(&b'\n') {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected EOF"));
    }
    Ok(line)
}

fn io_text(e: &io::Error) -> String {
    crate::backend::fslist::error_message(e)
}

/// Sends one request to the background indexer. It checks that the pipe belongs to the
/// service, so another program cannot pose as it.
fn call_service(
    req: &IndexServiceRequest,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<IndexServiceReply, String> {
    let (state, pid) = query_index_service();
    if state != "running" {
        return Err("The background indexer is not running.".into());
    }
    call_pipe(INDEX_PIPE_NAME, Some(pid), req, Instant::now() + timeout, cancel)
}

/// Sends `req` over pipe `name` and reads the answer. With `pid`, the pipe's server must
/// be that process.
fn call_pipe(
    name: &str,
    pid: Option<u32>,
    req: &IndexServiceRequest,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> Result<IndexServiceReply, String> {
    let cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    let mut conn = pipe::dial(name, deadline, cancel).map_err(|e| {
        if cancelled() {
            search::CANCELLED.to_string()
        } else {
            format!("The background indexer could not be reached: {}", io_text(&e))
        }
    })?;
    if let Some(pid) = pid {
        match conn.server_pid() {
            Ok(server) if server == pid => {}
            _ => return Err("Another program answered in place of the background indexer.".into()),
        }
    }
    let mut line = serde_json::to_vec(req).map_err(|e| e.to_string())?;
    line.push(b'\n');
    conn.write_all(&line).map_err(|e| if cancelled() { search::CANCELLED.to_string() } else { io_text(&e) })?;
    let mut r = BufReader::with_capacity(1 << 16, conn);
    let reply = read_reply_line(&mut r)
        .map_err(|e| e.to_string())
        .and_then(|b| serde_json::from_slice::<IndexServiceReply>(&b).map_err(|e| e.to_string()));
    reply.map_err(|e| {
        if cancelled() { search::CANCELLED.to_string() } else { format!("The background indexer did not answer: {e}") }
    })
}

/// Searches every drive, with the background indexer when it runs and with this window's
/// own indexes otherwise.
pub fn search(q: &Query, cancel: Option<&AtomicBool>) -> Result<QueryResult, String> {
    if query_index_service().0 == "running" {
        let req = IndexServiceRequest { op: "search".into(), query: Some(q.clone()), ..Default::default() };
        if let Ok(reply) = call_service(&req, Duration::from_secs(120), cancel) {
            if !reply.error.is_empty() {
                return Err(reply.error);
            }
            if let Some(r) = reply.result {
                if APP_INDEX.loaded() {
                    std::thread::spawn(drop_app_indexes);
                }
                return Ok(r);
            }
        }
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(search::CANCELLED.to_string());
        }
    }
    APP_INDEX.search(q, cancel)
}

/// Frees this window's own indexes once the service answers instead.
fn drop_app_indexes() {
    if APP_INDEX.loaded() {
        APP_INDEX.stop(Duration::from_secs(60));
    }
}

#[derive(Default)]
struct SetupState {
    running: String,
    err: String,
}

static SETUP_STATE: Mutex<SetupState> = Mutex::new(SetupState { running: String::new(), err: String::new() });

/// The status of the indexes this window keeps itself.
fn app_index_status() -> Status {
    Status { supported: true, admin: is_elevated(), source: "app".into(), drives: APP_INDEX.states(), ..Default::default() }
}

pub fn current() -> Status {
    let (setup, setup_err) = {
        let s = lock(&SETUP_STATE);
        (s.running.clone(), s.err.clone())
    };
    let (mut state, _) = query_index_service();
    let mut st;
    if state == "running" {
        let req = IndexServiceRequest { op: "status".into(), ..Default::default() };
        match call_service(&req, Duration::from_secs(3), None) {
            Ok(IndexServiceReply { status: Some(s), build, .. }) => {
                st = s;
                st.source = "service".into();
                st.outdated = build != build_id();
                if APP_INDEX.loaded() {
                    std::thread::spawn(drop_app_indexes);
                }
            }
            other => {
                st = app_index_status();
                state = "unreachable".into();
                if let Err(e) = other {
                    st.note = e;
                }
            }
        }
    } else {
        st = app_index_status();
    }
    st.supported = true;
    st.admin = is_elevated();
    st.service = state;
    st.setup = setup;
    st.setup_err = setup_err;
    st
}

pub fn refresh(root: &str) -> Result<(), String> {
    if query_index_service().0 == "running" {
        let req = IndexServiceRequest { op: "refresh".into(), root: root.to_string(), ..Default::default() };
        let reply = call_service(&req, Duration::from_secs(5), None)?;
        if !reply.error.is_empty() {
            return Err(reply.error);
        }
        return Ok(());
    }
    APP_INDEX.refresh_drive(root)
}

pub fn setup_service(install: bool) -> Result<(), String> {
    let mut g = lock(&SETUP_STATE);
    if !g.running.is_empty() {
        return Err("The background indexer is still being set up.".into());
    }
    let sid = pipe::current_user_sid()?;
    g.running = if install { "install" } else { "remove" }.into();
    g.err.clear();
    drop(g);
    std::thread::spawn(move || {
        let err = if is_elevated() {
            let code = if install { install_index_service(&sid) } else { uninstall_index_service() };
            (code != 0).then(|| setup_failure(code).unwrap_or_default().to_string())
        } else {
            let args: Vec<String> = if install {
                vec!["--install-index-service".into(), sid]
            } else {
                vec!["--uninstall-index-service".into()]
            };
            run_elevated(&args).err()
        };
        if err.is_none() && install {
            // The app's own indexes are no longer needed.
            APP_INDEX.stop(Duration::from_secs(60));
        }
        let mut g = lock(&SETUP_STATE);
        g.running.clear();
        if let Some(e) = err {
            g.err = e;
        }
    });
    Ok(())
}

pub fn stop() {
    APP_INDEX.stop(Duration::from_secs(10));
}

// ---------------------------------------------------------------------------------------
// Setting it up

/// Quotes an argument as Windows programs parse their command line, like Go's
/// `syscall.EscapeArg`.
pub fn escape_arg(s: &str) -> String {
    if s.is_empty() {
        return "\"\"".into();
    }
    if !s.contains([' ', '\t', '"']) {
        return s.to_string();
    }
    let mut out = String::from("\"");
    let mut slashes = 0;
    for c in s.chars() {
        match c {
            '\\' => {
                slashes += 1;
                out.push('\\');
            }
            '"' => {
                out.extend(std::iter::repeat_n('\\', slashes + 1));
                out.push('"');
                slashes = 0;
            }
            _ => {
                slashes = 0;
                out.push(c);
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', slashes));
    out.push('"');
    out
}

/// Runs this program with administrator rights and the given arguments, and waits for it
/// to finish.
fn run_elevated(args: &[String]) -> Result<(), String> {
    use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED};
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize};
    use windows::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
    use windows::Win32::UI::Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }.is_ok();
    let res = (|| {
        let exe = std::env::current_exe().map_err(|e| io_text(&e))?;
        let params = args.iter().map(|a| escape_arg(a)).collect::<Vec<_>>().join(" ");
        let dir = exe.parent().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
        let (verb, file, params, dir) = (wide("runas"), wide(&exe.to_string_lossy()), wide(&params), wide(&dir));
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(params.as_ptr()),
            lpDirectory: PCWSTR(dir.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        if let Err(e) = unsafe { ShellExecuteExW(&mut info) } {
            if e.code() == ERROR_CANCELLED.to_hresult() {
                return Err("Administrator approval was not given.".to_string());
            }
            return Err(e.message().trim_end().to_string());
        }
        if info.hProcess.is_invalid() || info.hProcess.0.is_null() {
            return Err("The setup did not start.".to_string());
        }
        let process = info.hProcess;
        unsafe { WaitForSingleObject(process, INFINITE) };
        let mut code = 0u32;
        let got = unsafe { GetExitCodeProcess(process, &mut code) };
        unsafe {
            let _ = CloseHandle(process);
        }
        got.map_err(|e| e.message().trim_end().to_string())?;
        if code != 0 {
            return Err(match setup_failure(code) {
                Some(msg) => msg.to_string(),
                None => format!("The setup failed (code {code})."),
            });
        }
        Ok(())
    })();
    if com {
        unsafe { CoUninitialize() };
    }
    res
}

/// Where the service saves its indexes: the system account's own folder, which other users
/// cannot open.
pub fn service_data_dir() -> PathBuf {
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut buf = vec![0u16; 512];
    let n = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
    let sys = if n > 0 && n < buf.len() { String::from_utf16_lossy(&buf[..n]) } else { r"C:\Windows\System32".into() };
    Path::new(&sys).join(r"config\systemprofile\AppData\Local\KamkmDirStat\drives")
}

/// `%ProgramFiles%\KamkmDirStat Index\KamkmDirStatIndex.exe`.
pub fn service_exe_path() -> Result<PathBuf, String> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    let p = unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None) }.map_err(|e| e.message())?;
    let pf = unsafe { p.to_string() };
    unsafe { CoTaskMemFree(Some(p.0 as *const _)) };
    let pf = pf.map_err(|e| e.to_string())?;
    Ok(Path::new(&pf).join(INDEX_SERVICE_DIR).join(INDEX_SERVICE_EXE))
}

/// Runs the service or its setup when the program was started for that, and reports
/// whether it was. It exits the process when it was.
pub fn handle_service_command(args: &[String]) -> bool {
    match args.first().map(String::as_str) {
        Some("--index-service") => {
            let user = if args.len() >= 3 && args[1] == "--user" { args[2].as_str() } else { "" };
            let code = if run_index_service(user).is_err() { 1 } else { 0 };
            std::process::exit(code);
        }
        Some("--install-index-service") => {
            if args.len() < 2 {
                std::process::exit(6);
            }
            std::process::exit(install_index_service(&args[1]) as i32);
        }
        Some("--uninstall-index-service") => std::process::exit(uninstall_index_service() as i32),
        _ => false,
    }
}

fn wait_for_state(s: &Sc, want: SERVICE_STATUS_CURRENT_STATE, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if query_status(s).is_some_and(|st| st.dwCurrentState == want) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    false
}

fn stop_service(s: &Sc) {
    if query_status(s).is_some_and(|st| st.dwCurrentState != SERVICE_STOPPED) {
        let mut st = SERVICE_STATUS::default();
        unsafe {
            let _ = ControlService(s.0, SERVICE_CONTROL_STOP, &mut st);
        }
        wait_for_state(s, SERVICE_STOPPED, Duration::from_secs(30));
    }
}

/// Copies this program to Program Files and runs it as the service. `sid` is the user who
/// may search through it besides administrators. It must run elevated. Returns the exit
/// code: 0, or a key of [`setup_failure`].
fn install_index_service(sid: &str) -> u32 {
    if pipe::valid_sid(sid).is_none() {
        return 6;
    }
    let Ok(dst) = service_exe_path() else { return 2 };
    let Some(scm) = open_scm(SC_MANAGER_ALL_ACCESS) else { return 3 };
    let existing = open_service(&scm, SERVICE_ALL_ACCESS);
    if let Some(s) = &existing {
        stop_service(s);
    }
    if copy_service_exe(&dst).is_err() {
        return 2;
    }
    let bin = [dst.to_string_lossy().into_owned(), "--index-service".into(), "--user".into(), sid.to_string()]
        .iter()
        .map(|a| escape_arg(a))
        .collect::<Vec<_>>()
        .join(" ");
    let bin = wide(&bin);
    let delayed = SERVICE_DELAYED_AUTO_START_INFO { fDelayedAutostart: true.into() };
    let s = if let Some(s) = existing {
        let account = wide("LocalSystem");
        let ok = unsafe {
            ChangeServiceConfigW(
                s.0,
                ENUM_SERVICE_TYPE(SERVICE_NO_CHANGE),
                SERVICE_AUTO_START,
                SERVICE_ERROR(SERVICE_NO_CHANGE),
                PCWSTR(bin.as_ptr()),
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                PCWSTR(account.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
            )
        };
        if ok.is_err() {
            return 3;
        }
        s
    } else {
        let (name, display) = (wide(INDEX_SERVICE_NAME), wide("KamkmDirStat drive index"));
        let created = unsafe {
            CreateServiceW(
                scm.0,
                PCWSTR(name.as_ptr()),
                PCWSTR(display.as_ptr()),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                PCWSTR(bin.as_ptr()),
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                PCWSTR::null(),
                PCWSTR::null(),
            )
        };
        let Ok(h) = created else { return 3 };
        let s = Sc(h);
        let mut text = wide(
            "Keeps an index of the names of every file on this computer's drives, so KamkmDirStat can search them instantly.",
        );
        let desc = SERVICE_DESCRIPTIONW { lpDescription: PWSTR(text.as_mut_ptr()) };
        if unsafe { ChangeServiceConfig2W(s.0, SERVICE_CONFIG_DESCRIPTION, Some(&desc as *const _ as *const _)) }.is_err() {
            return 3;
        }
        s
    };
    if unsafe { ChangeServiceConfig2W(s.0, SERVICE_CONFIG_DELAYED_AUTO_START_INFO, Some(&delayed as *const _ as *const _)) }
        .is_err()
    {
        return 3;
    }
    let mut actions = [
        SC_ACTION { Type: SC_ACTION_RESTART, Delay: 10_000 },
        SC_ACTION { Type: SC_ACTION_RESTART, Delay: 30_000 },
        SC_ACTION { Type: SC_ACTION_RESTART, Delay: 5 * 60_000 },
    ];
    let failure = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: 24 * 60 * 60,
        cActions: actions.len() as u32,
        lpsaActions: actions.as_mut_ptr(),
        ..Default::default()
    };
    unsafe {
        let _ = ChangeServiceConfig2W(s.0, SERVICE_CONFIG_FAILURE_ACTIONS, Some(&failure as *const _ as *const _));
    }
    if unsafe { StartServiceW(s.0, None) }.is_err() {
        return 4;
    }
    if !wait_for_state(&s, SERVICE_RUNNING, Duration::from_secs(30)) {
        return 4;
    }
    0
}

/// Puts a copy of this program at `dst`, unless it is that copy.
fn copy_service_exe(dst: &Path) -> io::Result<()> {
    let src = std::env::current_exe()?;
    let same = |a: &Path, b: &Path| a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy());
    if same(&src, dst) {
        return Ok(());
    }
    let dir = dst.parent().ok_or_else(|| io::Error::other("no install folder"))?;
    if let Ok(info) = std::fs::symlink_metadata(dir) {
        if info.file_type().is_symlink() || !info.is_dir() {
            return Err(io::Error::other("the install folder is not a plain folder"));
        }
    }
    std::fs::create_dir_all(dir)?;
    let mut tmp = dst.as_os_str().to_owned();
    tmp.push(".new");
    let tmp = PathBuf::from(tmp);
    let mut res = std::fs::copy(&src, &tmp).map(|_| ());
    if res.is_ok() {
        // The old copy may take a moment to unlock after its service stops.
        for _ in 0..20 {
            res = std::fs::rename(&tmp, dst);
            if res.is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Stops and removes the service, its program and its indexes. It must run elevated.
fn uninstall_index_service() -> u32 {
    let Some(scm) = open_scm(SC_MANAGER_ALL_ACCESS) else { return 5 };
    if let Some(s) = open_service(&scm, SERVICE_ALL_ACCESS) {
        stop_service(&s);
        if unsafe { DeleteService(s.0) }.is_err() {
            return 5;
        }
    }
    if let Ok(dst) = service_exe_path() {
        for _ in 0..20 {
            match std::fs::remove_file(&dst) {
                Ok(()) => break,
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(_) => std::thread::sleep(Duration::from_millis(250)),
            }
        }
        if let Some(dir) = dst.parent() {
            let _ = std::fs::remove_dir(dir);
        }
    }
    let _ = std::fs::remove_dir_all(service_data_dir());
    0
}

// ---------------------------------------------------------------------------------------
// The service

static SERVICE_USER: OnceLock<String> = OnceLock::new();
static SERVICE_CONTROL: Mutex<Option<mpsc::Sender<u32>>> = Mutex::new(None);

fn run_index_service(user: &str) -> Result<(), String> {
    let _ = SERVICE_USER.set(user.to_string());
    let mut name = wide(INDEX_SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: PWSTR(name.as_mut_ptr()), lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // Fails unless the service control manager started this program.
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }.map_err(|_| "not started as a service".to_string())
}

unsafe extern "system" fn control_handler(
    control: u32,
    _event_type: u32,
    _event_data: *mut core::ffi::c_void,
    _context: *mut core::ffi::c_void,
) -> u32 {
    const NO_ERROR: u32 = 0;
    const ERROR_CALL_NOT_IMPLEMENTED: u32 = 120;
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            if let Some(tx) = lock(&SERVICE_CONTROL).as_ref() {
                let _ = tx.send(control);
            }
            NO_ERROR
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR,
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}

struct Reporter {
    h: SERVICE_STATUS_HANDLE,
    checkpoint: AtomicU32,
}

impl Reporter {
    fn report(&self, state: SERVICE_STATUS_CURRENT_STATE, accepts: u32, exit: Option<u32>, wait_hint: u32) {
        const ERROR_SERVICE_SPECIFIC_ERROR: u32 = 1066;
        let pending = state == SERVICE_START_PENDING || state == SERVICE_STOP_PENDING;
        let st = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: accepts,
            dwWin32ExitCode: if exit.is_some() { ERROR_SERVICE_SPECIFIC_ERROR } else { 0 },
            dwServiceSpecificExitCode: exit.unwrap_or(0),
            dwCheckPoint: if pending { self.checkpoint.fetch_add(1, Ordering::Relaxed) + 1 } else { 0 },
            dwWaitHint: wait_hint,
        };
        unsafe {
            let _ = SetServiceStatus(self.h, &st);
        }
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    use windows::Win32::System::Threading::{BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, SetPriorityClass};
    let (tx, rx) = mpsc::channel::<u32>();
    *lock(&SERVICE_CONTROL) = Some(tx);
    let name = wide(INDEX_SERVICE_NAME);
    let Ok(h) = (unsafe { RegisterServiceCtrlHandlerExW(PCWSTR(name.as_ptr()), Some(control_handler), None) }) else {
        return;
    };
    let rep = Reporter { h, checkpoint: AtomicU32::new(0) };
    rep.report(SERVICE_START_PENDING, 0, None, 10_000);
    // Reading drives in the background should not slow down what the user is doing.
    unsafe {
        let _ = SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS);
    }
    let ix = Arc::new(DriveIndexer::new(true, Some(service_data_dir())));
    let user = SERVICE_USER.get().cloned().unwrap_or_default();
    let listener = match PipeListener::listen(INDEX_PIPE_NAME, &pipe::pipe_security(&user)) {
        Ok(l) => Arc::new(l),
        Err(_) => {
            rep.report(SERVICE_STOPPED, 0, Some(1), 0);
            return;
        }
    };
    ix.active();
    {
        let (l, ix) = (Arc::clone(&listener), Arc::clone(&ix));
        std::thread::spawn(move || serve_pipe(&l, &ix));
    }
    rep.report(SERVICE_RUNNING, SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN, None, 0);
    // Stop, shutdown, or the handler going away.
    let _ = rx.recv();
    rep.report(SERVICE_STOP_PENDING, 0, None, 20_000);
    listener.close();
    ix.stop(Duration::from_secs(15));
    rep.report(SERVICE_STOPPED, 0, None, 0);
}

/// Answers clients until the listener closes, each on its own thread.
pub fn serve_pipe(l: &PipeListener, ix: &Arc<DriveIndexer>) {
    loop {
        match l.accept() {
            Ok(Some(conn)) => {
                let ix = Arc::clone(ix);
                std::thread::spawn(move || serve_conn(conn, &ix));
            }
            Ok(None) => return,
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// A connection the service answers on.
pub trait ServiceConn: Read + Write {
    fn set_deadline(&mut self, deadline: Instant);
}

impl ServiceConn for PipeConn<'_> {
    fn set_deadline(&mut self, deadline: Instant) {
        self.deadline = Some(deadline);
    }
}

/// The longest request line, as in Go.
const MAX_REQUEST: usize = 1 << 16;

/// Reads a request line, or None when the connection closed or the line is over 64 KB.
fn read_request(r: &mut impl BufRead) -> Option<Vec<u8>> {
    let mut line = Vec::new();
    loop {
        let buf = r.fill_buf().ok()?;
        if buf.is_empty() {
            return None;
        }
        if let Some(i) = buf.iter().position(|&b| b == b'\n') {
            line.extend_from_slice(&buf[..=i]);
            r.consume(i + 1);
            return (line.len() <= MAX_REQUEST).then_some(line);
        }
        let n = buf.len();
        line.extend_from_slice(buf);
        r.consume(n);
        if line.len() >= MAX_REQUEST {
            return None;
        }
    }
}

/// Answers the requests of one client, one line each, until it closes.
pub fn serve_conn<C: ServiceConn>(conn: C, ix: &Arc<DriveIndexer>) {
    let mut r = BufReader::with_capacity(MAX_REQUEST, conn);
    loop {
        r.get_mut().set_deadline(Instant::now() + Duration::from_secs(5 * 60));
        let Some(line) = read_request(&mut r) else { return };
        let reply = answer(&line, ix);
        let mut out = serde_json::to_vec(&reply).unwrap_or_default();
        out.push(b'\n');
        if r.get_mut().write_all(&out).is_err() {
            return;
        }
    }
}

/// The reply to one request line.
fn answer(line: &[u8], ix: &Arc<DriveIndexer>) -> IndexServiceReply {
    let mut reply = IndexServiceReply { build: build_id().to_string(), ..Default::default() };
    let Ok(req) = serde_json::from_slice::<IndexServiceRequest>(line) else {
        reply.error = "The request could not be read.".into();
        return reply;
    };
    match req.op.as_str() {
        "status" => {
            reply.status = Some(Status {
                supported: true,
                admin: true,
                source: "service".into(),
                drives: ix.states(),
                ..Default::default()
            });
        }
        "search" => match &req.query {
            None => reply.error = "No search was given.".into(),
            Some(q) => {
                // A search gives up after two minutes.
                let cancel = Arc::new(AtomicBool::new(false));
                let (done_tx, done_rx) = mpsc::channel::<()>();
                {
                    let cancel = Arc::clone(&cancel);
                    std::thread::spawn(move || {
                        if done_rx.recv_timeout(Duration::from_secs(120)) == Err(mpsc::RecvTimeoutError::Timeout) {
                            cancel.store(true, Ordering::Relaxed);
                        }
                    });
                }
                let res = ix.search(q, Some(&cancel));
                drop(done_tx);
                match res {
                    Ok(r) => reply.result = Some(r),
                    Err(e) => reply.error = e,
                }
            }
        },
        "refresh" => {
            if let Err(e) = ix.refresh_drive(&req.root) {
                reply.error = e;
            }
        }
        _ => reply.error = "The background indexer does not understand the request.".into(),
    }
    reply
}

#[cfg(test)]
pub(super) fn call_test_pipe(name: &str, pid: u32, req: &IndexServiceRequest) -> Result<IndexServiceReply, String> {
    // Generous, so the test holds up while other tests or builds load the machine.
    call_pipe(name, Some(pid), req, Instant::now() + Duration::from_secs(30), None)
}
