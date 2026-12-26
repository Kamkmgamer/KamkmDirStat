//! Native pseudo-terminal (PTY) spawning for Windows (ConPTY) and Unix (`openpty`).

use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// A discoverable local shell profile the user can launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellProfile {
    pub id: String,
    pub label: String,
    pub short_label: String,
    pub program: String,
    pub args: Vec<String>,
}

/// Discovers installed shells on the current OS, ordered with the best default first.
pub fn available_shells() -> Vec<ShellProfile> {
    #[cfg(windows)]
    {
        windows_shells()
    }
    #[cfg(unix)]
    {
        unix_shells()
    }
    #[cfg(not(any(windows, unix)))]
    {
        Vec::new()
    }
}

/// Returns the preferred default shell profile for this machine.
pub fn default_shell() -> ShellProfile {
    available_shells().into_iter().next().unwrap_or_else(|| {
        #[cfg(windows)]
        {
            ShellProfile {
                id: "powershell".into(),
                label: "Windows PowerShell".into(),
                short_label: "powershell".into(),
                program: "powershell.exe".into(),
                args: vec!["-NoLogo".into()],
            }
        }
        #[cfg(not(windows))]
        {
            ShellProfile {
                id: "sh".into(),
                label: "Shell".into(),
                short_label: "sh".into(),
                program: "/bin/sh".into(),
                args: Vec::new(),
            }
        }
    })
}

#[cfg(windows)]
fn find_on_path(exe: &str) -> Option<PathBuf> {
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(exe);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(windows)]
fn windows_shells() -> Vec<ShellProfile> {
    let mut out = Vec::new();

    // 1. PowerShell 7+ (pwsh)
    let pwsh = find_on_path("pwsh.exe").or_else(|| {
        [
            r"C:\Program Files\PowerShell\7\pwsh.exe",
            r"C:\Program Files\PowerShell\7-preview\pwsh.exe",
        ]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
    });
    if let Some(path) = pwsh {
        out.push(ShellProfile {
            id: "pwsh".into(),
            label: "PowerShell 7".into(),
            short_label: "pwsh".into(),
            program: path.to_string_lossy().into_owned(),
            args: vec!["-NoLogo".into()],
        });
    }

    // 2. Windows PowerShell 5.1
    let win_ps = find_on_path("powershell.exe")
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"));
    out.push(ShellProfile {
        id: "powershell".into(),
        label: "Windows PowerShell".into(),
        short_label: "powershell".into(),
        program: win_ps.to_string_lossy().into_owned(),
        args: vec!["-NoLogo".into()],
    });

    // 3. Command Prompt
    let cmd = std::env::var("COMSPEC").unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".into());
    out.push(ShellProfile {
        id: "cmd".into(),
        label: "Command Prompt".into(),
        short_label: "cmd".into(),
        program: cmd,
        args: Vec::new(),
    });

    // 4. Git Bash (if installed)
    let git_bash = [
        r"C:\Program Files\Git\bin\bash.exe",
        r"D:\Program Files\Git\bin\bash.exe",
        r"C:\Program Files (x86)\Git\bin\bash.exe",
    ]
    .iter()
    .map(PathBuf::from)
    .find(|p| p.is_file())
    .or_else(|| {
        find_on_path("git.exe").and_then(|g| {
            let root = g.parent()?.parent()?;
            let bash = root.join("bin").join("bash.exe");
            bash.is_file().then_some(bash)
        })
    });
    if let Some(path) = git_bash {
        out.push(ShellProfile {
            id: "git-bash".into(),
            label: "Git Bash".into(),
            short_label: "bash".into(),
            program: path.to_string_lossy().into_owned(),
            args: vec!["--login".into(), "-i".into()],
        });
    }

    // 5. WSL (if installed)
    if let Some(wsl) = find_on_path("wsl.exe") {
        out.push(ShellProfile {
            id: "wsl".into(),
            label: "WSL".into(),
            short_label: "wsl".into(),
            program: wsl.to_string_lossy().into_owned(),
            args: Vec::new(),
        });
    }

    out
}

#[cfg(unix)]
fn unix_shells() -> Vec<ShellProfile> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();

    if let Ok(env_shell) = std::env::var("SHELL")
        && Path::new(&env_shell).is_file()
    {
        let short = Path::new(&env_shell)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("sh")
            .to_string();
        let label = match short.as_str() {
            "zsh" => "Zsh".into(),
            "bash" => "Bash".into(),
            "fish" => "Fish".into(),
            _ => short.clone(),
        };
        seen.insert(env_shell.clone());
        out.push(ShellProfile {
            id: short.clone(),
            label,
            short_label: short,
            program: env_shell,
            args: vec!["-l".into()],
        });
    }

    for (id, label, path) in [
        ("zsh", "Zsh", "/bin/zsh"),
        ("bash", "Bash", "/bin/bash"),
        ("fish", "Fish", "/usr/bin/fish"),
        ("fish-brew", "Fish", "/opt/homebrew/bin/fish"),
        ("sh", "Shell", "/bin/sh"),
    ] {
        if !seen.contains(path) && Path::new(path).is_file() {
            seen.insert(path.into());
            out.push(ShellProfile {
                id: id.into(),
                label: label.into(),
                short_label: Path::new(path)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("sh")
                    .into(),
                program: path.into(),
                args: if path.ends_with("/sh") {
                    Vec::new()
                } else {
                    vec!["-l".into()]
                },
            });
        }
    }

    out
}

/// Platform-specific blocking reader half of a local PTY.
pub struct PtyReader {
    file: std::fs::File,
}

impl Read for PtyReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read(buf)
    }
}

/// Platform-specific writer / resize / lifecycle handle for a local PTY.
pub struct PtyHandle {
    #[cfg(windows)]
    inner: win_pty::WinPty,
    #[cfg(unix)]
    inner: unix_pty::UnixPty,
}

impl PtyHandle {
    pub fn write_all(&self, data: &[u8]) -> io::Result<()> {
        self.inner.write_all(data)
    }

    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        self.inner.resize(cols, rows)
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.inner.exit_code()
    }

    pub fn kill(&self) {
        self.inner.kill();
    }
}

/// Spawns a local shell inside a native PTY, returning `(reader, handle)`.
pub fn spawn_local_pty(
    shell: &ShellProfile,
    cwd: Option<&Path>,
    cols: u16,
    rows: u16,
) -> Result<(PtyReader, PtyHandle), String> {
    let cols = cols.max(2);
    let rows = rows.max(1);
    #[cfg(windows)]
    {
        let (file, inner) = win_pty::spawn(shell, cwd, cols, rows)?;
        Ok((PtyReader { file }, PtyHandle { inner }))
    }
    #[cfg(unix)]
    {
        let (file, inner) = unix_pty::spawn(shell, cwd, cols, rows)?;
        Ok((PtyReader { file }, PtyHandle { inner }))
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (shell, cwd, cols, rows);
        Err("Local PTY is not supported on this platform.".into())
    }
}

#[cfg(windows)]
mod win_pty {
    use super::ShellProfile;
    use std::collections::BTreeMap;
    use std::ffi::{OsStr, c_void};
    use std::fs::File;
    use std::io::{self, Write};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::path::Path;
    use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use windows::Win32::Foundation::{CloseHandle, HANDLE, STILL_ACTIVE};
    use windows::Win32::System::Console::{
        COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole,
    };
    use windows::Win32::System::Pipes::CreatePipe;
    use windows::Win32::System::Threading::{
        CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
        EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE,
        InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcess,
        PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, PROCESS_TERMINATE,
        STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW, TerminateProcess,
        UpdateProcThreadAttribute, WaitForSingleObject,
    };
    use windows::core::{PCWSTR, PWSTR};

    const EXIT_STILL_RUNNING: i32 = i32::MIN;

    struct ConPtyBox(Option<HPCON>);
    // SAFETY: Win32 HPCON is a kernel handle safe to send/share behind a Mutex.
    unsafe impl Send for ConPtyBox {}
    unsafe impl Sync for ConPtyBox {}

    struct OwnedHandle(HANDLE);
    // SAFETY: Process/thread HANDLEs are process-global kernel handles.
    unsafe impl Send for OwnedHandle {}

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    pub struct WinPty {
        writer: Mutex<Option<File>>,
        hpc: Arc<Mutex<ConPtyBox>>,
        child_pid: AtomicU32,
        exit_status: Arc<AtomicI32>,
    }

    impl WinPty {
        pub fn write_all(&self, data: &[u8]) -> io::Result<()> {
            let mut guard = self
                .writer
                .lock()
                .map_err(|_| io::Error::other("pty writer lock poisoned"))?;
            let Some(file) = guard.as_mut() else {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "pty closed"));
            };
            file.write_all(data)
        }

        pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
            let guard = self
                .hpc
                .lock()
                .map_err(|_| io::Error::other("pty handle lock poisoned"))?;
            let Some(hpc) = guard.0 else {
                return Ok(());
            };
            let size = COORD {
                X: cols.clamp(2, i16::MAX as u16) as i16,
                Y: rows.clamp(1, i16::MAX as u16) as i16,
            };
            unsafe { ResizePseudoConsole(hpc, size) }
                .map_err(|e| io::Error::other(e.to_string()))
        }

        pub fn exit_code(&self) -> Option<i32> {
            let code = self.exit_status.load(Ordering::Acquire);
            (code != EXIT_STILL_RUNNING).then_some(code)
        }

        pub fn kill(&self) {
            if let Ok(mut w) = self.writer.lock() {
                w.take();
            }
            let pid = self.child_pid.swap(0, Ordering::AcqRel);
            if pid != 0 {
                if let Ok(proc) = unsafe { OpenProcess(PROCESS_TERMINATE, false, pid) } {
                    unsafe {
                        let _ = TerminateProcess(proc, 1);
                        let _ = CloseHandle(proc);
                    }
                }
            }
            let hpc = self.hpc.lock().ok().and_then(|mut g| g.0.take());
            if let Some(c) = hpc {
                unsafe {
                    ClosePseudoConsole(c);
                }
            }
        }
    }

    impl Drop for WinPty {
        fn drop(&mut self) {
            self.kill();
        }
    }

    fn to_wide_null(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    fn build_cmdline(shell: &ShellProfile) -> Vec<u16> {
        let mut cmd = String::new();
        push_win_arg(&mut cmd, &shell.program);
        for arg in &shell.args {
            cmd.push(' ');
            push_win_arg(&mut cmd, arg);
        }
        to_wide_null(OsStr::new(&cmd))
    }

    fn push_win_arg(out: &mut String, arg: &str) {
        if !arg.is_empty() && !arg.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
            out.push_str(arg);
            return;
        }
        out.push('"');
        let mut backslashes = 0usize;
        for ch in arg.chars() {
            if ch == '\\' {
                backslashes += 1;
            } else if ch == '"' {
                for _ in 0..backslashes * 2 + 1 {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            } else {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
        for _ in 0..backslashes * 2 {
            out.push('\\');
        }
        out.push('"');
    }

    fn build_environment_block() -> Vec<u16> {
        // Case-insensitively sorted Unicode environment block required by CreateProcessW.
        let mut vars: BTreeMap<String, (String, String)> = BTreeMap::new();
        for (k, v) in std::env::vars() {
            if k.is_empty() || k.contains('=') {
                continue;
            }
            vars.insert(k.to_ascii_uppercase(), (k, v));
        }
        for (k, v) in [
            ("TERM", "xterm-256color"),
            ("COLORTERM", "truecolor"),
            ("TERM_PROGRAM", "KamkmDirStat"),
        ] {
            vars.insert(k.to_string(), (k.to_string(), v.to_string()));
        }
        let mut block = Vec::with_capacity(4096);
        for (_, (k, v)) in vars {
            block.extend(OsStr::new(&k).encode_wide());
            block.push(b'=' as u16);
            block.extend(OsStr::new(&v).encode_wide());
            block.push(0);
        }
        block.push(0);
        block
    }

    pub fn spawn(
        shell: &ShellProfile,
        cwd: Option<&Path>,
        cols: u16,
        rows: u16,
    ) -> Result<(File, WinPty), String> {
        let mut pty_in_read = HANDLE::default();
        let mut pty_in_write = HANDLE::default();
        let mut pty_out_read = HANDLE::default();
        let mut pty_out_write = HANDLE::default();

        unsafe {
            CreatePipe(&mut pty_in_read, &mut pty_in_write, None, 0)
                .map_err(|e| format!("Could not create terminal input pipe: {e}"))?;
            if let Err(e) = CreatePipe(&mut pty_out_read, &mut pty_out_write, None, 0) {
                let _ = CloseHandle(pty_in_read);
                let _ = CloseHandle(pty_in_write);
                return Err(format!("Could not create terminal output pipe: {e}"));
            }
        }

        let size = COORD {
            X: cols.clamp(2, i16::MAX as u16) as i16,
            Y: rows.clamp(1, i16::MAX as u16) as i16,
        };
        let hpc = match unsafe { CreatePseudoConsole(size, pty_in_read, pty_out_write, 0) } {
            Ok(h) => h,
            Err(e) => {
                unsafe {
                    let _ = CloseHandle(pty_in_read);
                    let _ = CloseHandle(pty_in_write);
                    let _ = CloseHandle(pty_out_read);
                    let _ = CloseHandle(pty_out_write);
                }
                return Err(format!("Could not create Windows ConPTY: {e}"));
            }
        };

        // Allocate and populate PROC_THREAD_ATTRIBUTE_LIST with HPCON.
        let mut attr_size = 0usize;
        let _ = unsafe { InitializeProcThreadAttributeList(None, 1, None, &mut attr_size) };
        let mut attr_buf = vec![0u8; attr_size.max(64)];
        let attr_list = LPPROC_THREAD_ATTRIBUTE_LIST(attr_buf.as_mut_ptr().cast::<c_void>());
        if let Err(e) = unsafe {
            InitializeProcThreadAttributeList(Some(attr_list), 1, None, &mut attr_size)
        } {
            unsafe {
                ClosePseudoConsole(hpc);
                let _ = CloseHandle(pty_in_read);
                let _ = CloseHandle(pty_in_write);
                let _ = CloseHandle(pty_out_read);
                let _ = CloseHandle(pty_out_write);
            }
            return Err(format!("Could not initialize process attributes: {e}"));
        }

        if let Err(e) = unsafe {
            UpdateProcThreadAttribute(
                attr_list,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                Some(hpc.0 as *const c_void),
                std::mem::size_of::<HPCON>(),
                None,
                None,
            )
        } {
            unsafe {
                DeleteProcThreadAttributeList(attr_list);
                ClosePseudoConsole(hpc);
                let _ = CloseHandle(pty_in_read);
                let _ = CloseHandle(pty_in_write);
                let _ = CloseHandle(pty_out_read);
                let _ = CloseHandle(pty_out_write);
            }
            return Err(format!("Could not attach pseudo console to process: {e}"));
        }

        // Explicitly clear std handles with STARTF_USESTDHANDLES so Windows binds stdin/stdout/stderr
        // to the attached ConPTY even when the parent process itself has redirected stdio pipes.
        let mut si = STARTUPINFOEXW {
            StartupInfo: STARTUPINFOW {
                cb: std::mem::size_of::<STARTUPINFOEXW>() as u32,
                dwFlags: STARTF_USESTDHANDLES,
                ..Default::default()
            },
            lpAttributeList: attr_list,
        };
        let mut pi = PROCESS_INFORMATION::default();

        let mut cmdline = build_cmdline(shell);
        let env_block = build_environment_block();
        let cwd_wide = cwd
            .filter(|p| p.is_dir())
            .map(|p| to_wide_null(p.as_os_str()));
        let cwd_ptr = cwd_wide
            .as_ref()
            .map(|w| PCWSTR(w.as_ptr()))
            .unwrap_or(PCWSTR::null());

        let created = unsafe {
            CreateProcessW(
                PCWSTR::null(),
                Some(PWSTR(cmdline.as_mut_ptr())),
                None,
                None,
                false,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                Some(env_block.as_ptr().cast::<c_void>()),
                cwd_ptr,
                &mut si.StartupInfo,
                &mut pi,
            )
        };

        unsafe {
            DeleteProcThreadAttributeList(attr_list);
            // Close our copies of the ConPTY side pipes so EOF propagates immediately on shell exit.
            let _ = CloseHandle(pty_in_read);
            let _ = CloseHandle(pty_out_write);
        }

        if let Err(e) = created {
            unsafe {
                ClosePseudoConsole(hpc);
                let _ = CloseHandle(pty_in_write);
                let _ = CloseHandle(pty_out_read);
            }
            return Err(format!("Could not start {}: {e}", shell.label));
        }

        let reader = unsafe { File::from_raw_handle(pty_out_read.0) };
        let writer = unsafe { File::from_raw_handle(pty_in_write.0) };
        let hpc_shared = Arc::new(Mutex::new(ConPtyBox(Some(hpc))));
        let exit_status = Arc::new(AtomicI32::new(EXIT_STILL_RUNNING));

        // ConPTY keeps its output pipe open after the child exits until ClosePseudoConsole is
        // called. Watch the child process so typing `exit` closes ConPTY cleanly and delivers EOF.
        let watch_hpc = hpc_shared.clone();
        let watch_exit = exit_status.clone();
        let proc_owned = OwnedHandle(pi.hProcess);
        let thread_owned = OwnedHandle(pi.hThread);
        let _ = std::thread::Builder::new()
            .name("kamkm-pty-wait".into())
            .spawn(move || {
                let proc_owned = proc_owned;
                let _thread_guard = thread_owned;
                unsafe {
                    WaitForSingleObject(proc_owned.0, INFINITE);
                }
                let mut code = 0u32;
                if unsafe { GetExitCodeProcess(proc_owned.0, &mut code) }.is_ok()
                    && code != STILL_ACTIVE.0 as u32
                {
                    watch_exit.store(code as i32, Ordering::Release);
                }
                let hpc_to_close = watch_hpc.lock().ok().and_then(|mut g| g.0.take());
                if let Some(c) = hpc_to_close {
                    unsafe {
                        ClosePseudoConsole(c);
                    }
                }
            });

        let handle = WinPty {
            writer: Mutex::new(Some(writer)),
            hpc: hpc_shared,
            child_pid: AtomicU32::new(pi.dwProcessId),
            exit_status,
        };
        Ok((reader, handle))
    }
}

#[cfg(unix)]
mod unix_pty {
    use super::ShellProfile;
    use std::ffi::CString;
    use std::fs::File;
    use std::io::{self, Write};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicI32, Ordering};

    pub struct UnixPty {
        master_write: Mutex<Option<File>>,
        child_pid: AtomicI32,
        exit_status: AtomicI32,
    }

    impl UnixPty {
        pub fn write_all(&self, data: &[u8]) -> io::Result<()> {
            let mut guard = self
                .master_write
                .lock()
                .map_err(|_| io::Error::other("pty lock poisoned"))?;
            let Some(file) = guard.as_mut() else {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "pty closed"));
            };
            file.write_all(data)
        }

        pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
            let guard = self
                .master_write
                .lock()
                .map_err(|_| io::Error::other("pty lock poisoned"))?;
            let Some(file) = guard.as_ref() else {
                return Ok(());
            };
            let ws = libc::winsize {
                ws_row: rows.max(1),
                ws_col: cols.max(2),
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            let rc = unsafe { libc::ioctl(file.as_raw_fd(), libc::TIOCSWINSZ, &ws) };
            if rc == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }

        pub fn exit_code(&self) -> Option<i32> {
            let cached = self.exit_status.load(Ordering::Acquire);
            if cached != i32::MIN {
                return Some(cached);
            }
            let pid = self.child_pid.load(Ordering::Acquire);
            if pid <= 0 {
                return None;
            }
            let mut status = 0;
            let got = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
            if got == pid {
                let code = if libc::WIFEXITED(status) {
                    libc::WEXITSTATUS(status)
                } else if libc::WIFSIGNALED(status) {
                    128 + libc::WTERMSIG(status)
                } else {
                    0
                };
                self.exit_status.store(code, Ordering::Release);
                self.child_pid.store(0, Ordering::Release);
                Some(code)
            } else {
                None
            }
        }

        pub fn kill(&self) {
            if let Ok(mut w) = self.master_write.lock() {
                w.take();
            }
            let pid = self.child_pid.swap(0, Ordering::AcqRel);
            if pid > 0 {
                unsafe {
                    libc::kill(-pid, libc::SIGHUP);
                    libc::kill(pid, libc::SIGHUP);
                }
            }
        }
    }

    impl Drop for UnixPty {
        fn drop(&mut self) {
            self.kill();
        }
    }

    pub fn spawn(
        shell: &ShellProfile,
        cwd: Option<&Path>,
        cols: u16,
        rows: u16,
    ) -> Result<(File, UnixPty), String> {
        let mut master_fd: libc::c_int = -1;
        let mut slave_fd: libc::c_int = -1;
        let mut ws = libc::winsize {
            ws_row: rows.max(1),
            ws_col: cols.max(2),
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut ws,
            )
        };
        if rc != 0 {
            return Err(format!("openpty failed: {}", io::Error::last_os_error()));
        }

        let prog = CString::new(shell.program.as_str())
            .map_err(|_| "Shell path contains an interior NUL byte".to_string())?;
        let mut c_args = Vec::with_capacity(shell.args.len() + 1);
        c_args.push(prog.clone());
        for a in &shell.args {
            if let Ok(cs) = CString::new(a.as_str()) {
                c_args.push(cs);
            }
        }
        let mut argv: Vec<*const libc::c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
        argv.push(std::ptr::null());
        let cwd_c = cwd
            .filter(|p| p.is_dir())
            .and_then(|p| CString::new(p.as_os_str().as_bytes()).ok());

        let pid = unsafe { libc::fork() };
        if pid < 0 {
            unsafe {
                libc::close(master_fd);
                libc::close(slave_fd);
            }
            return Err(format!("fork failed: {}", io::Error::last_os_error()));
        }

        if pid == 0 {
            // Child process
            unsafe {
                libc::close(master_fd);
                libc::setsid();
                libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0);
                libc::dup2(slave_fd, 0);
                libc::dup2(slave_fd, 1);
                libc::dup2(slave_fd, 2);
                if slave_fd > 2 {
                    libc::close(slave_fd);
                }
                if let Some(dir) = cwd_c {
                    libc::chdir(dir.as_ptr());
                }
                let set_env = |k: &[u8], v: &[u8]| {
                    libc::setenv(k.as_ptr().cast(), v.as_ptr().cast(), 1);
                };
                set_env(b"TERM\0", b"xterm-256color\0");
                set_env(b"COLORTERM\0", b"truecolor\0");
                set_env(b"TERM_PROGRAM\0", b"KamkmDirStat\0");
                libc::execvp(prog.as_ptr(), argv.as_ptr());
                libc::_exit(127);
            }
        }

        unsafe {
            libc::close(slave_fd);
        }
        let dup_fd = unsafe { libc::dup(master_fd) };
        if dup_fd < 0 {
            unsafe {
                libc::close(master_fd);
            }
            return Err(format!("dup failed: {}", io::Error::last_os_error()));
        }
        let reader = unsafe { File::from_raw_fd(master_fd) };
        let writer = unsafe { File::from_raw_fd(dup_fd) };
        let handle = UnixPty {
            master_write: Mutex::new(Some(writer)),
            child_pid: AtomicI32::new(pid),
            exit_status: AtomicI32::new(i32::MIN),
        };
        Ok((reader, handle))
    }
}
