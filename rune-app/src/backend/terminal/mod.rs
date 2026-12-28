//! Integrated PTY terminal backend: local shells (Windows ConPTY / Unix `openpty`),
//! interactive SSH PTY shells over `russh`, and the VT100/TrueColor emulator.

pub mod pty;
pub mod vt;

use crate::backend::sshc::{Session as SshSession, SshPtyWriter};
pub use pty::{ShellProfile, available_shells, default_shell};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;
pub use vt::{AbsPos, CellFlags, CursorStyle, MouseMode, SearchMatch, Selection, TermColor, TermRow, TerminalGrid};

/// Whether a terminal session runs locally or over an SSH connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionKind {
    Local { shell_id: String, shell_label: String },
    Ssh { target: String },
    Demo,
}

enum BackendWriter {
    Local(Arc<pty::PtyHandle>),
    Ssh(SshPtyWriter),
    None,
}

impl BackendWriter {
    fn write_all(&self, bytes: &[u8]) {
        match self {
            BackendWriter::Local(h) => {
                let _ = h.write_all(bytes);
            }
            BackendWriter::Ssh(w) => {
                let _ = w.write_all(bytes);
            }
            BackendWriter::None => {}
        }
    }

    fn resize(&self, cols: u16, rows: u16) {
        match self {
            BackendWriter::Local(h) => {
                let _ = h.resize(cols, rows);
            }
            BackendWriter::Ssh(w) => {
                w.resize(cols as u32, rows as u32);
            }
            BackendWriter::None => {}
        }
    }

    fn exit_code(&self) -> Option<i32> {
        match self {
            BackendWriter::Local(h) => h.exit_code(),
            BackendWriter::Ssh(w) => w.exit_code(),
            BackendWriter::None => None,
        }
    }

    fn kill(&self) {
        match self {
            BackendWriter::Local(h) => h.kill(),
            BackendWriter::Ssh(w) => w.close(),
            BackendWriter::None => {}
        }
    }
}

/// Shared state read by the UI and updated by the PTY background pump thread.
pub struct TerminalCore {
    pub grid: TerminalGrid,
    pub alive: bool,
    pub exit_code: Option<i32>,
    pub initial_cwd: Option<String>,
    pub last_output_at: Instant,
}

/// Coalesced off-thread PTY resize signal so `ResizePseudoConsole` (which blocks on Windows
/// ConPTY IPC) never stalls the UI render thread.
struct ResizeSignal {
    state: Mutex<(Option<(u16, u16)>, bool)>,
    wake: Condvar,
}

impl ResizeSignal {
    fn new(writer: Arc<BackendWriter>) -> Arc<Self> {
        let sig = Arc::new(Self {
            state: Mutex::new((None, false)),
            wake: Condvar::new(),
        });
        let worker_sig = sig.clone();
        let _ = std::thread::Builder::new()
            .name("kamkm-pty-resize".into())
            .spawn(move || {
                let mut last_sent: Option<(u16, u16)> = None;
                loop {
                    let next = {
                        let mut guard = match worker_sig.state.lock() {
                            Ok(g) => g,
                            Err(_) => break,
                        };
                        while guard.0.is_none() && !guard.1 {
                            guard = match worker_sig.wake.wait(guard) {
                                Ok(g) => g,
                                Err(_) => return,
                            };
                        }
                        if guard.1 {
                            break;
                        }
                        guard.0.take()
                    };
                    if let Some((cols, rows)) = next
                        && last_sent != Some((cols, rows))
                    {
                        writer.resize(cols, rows);
                        last_sent = Some((cols, rows));
                    }
                }
            });
        sig
    }

    fn request(&self, cols: u16, rows: u16) {
        if let Ok(mut guard) = self.state.lock() {
            if !guard.1 {
                guard.0 = Some((cols, rows));
                self.wake.notify_one();
            }
        }
    }

    fn stop(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.1 = true;
            guard.0 = None;
            self.wake.notify_all();
        }
    }
}

/// One live (or exited) terminal session.
pub struct TerminalSession {
    pub id: u64,
    pub kind: SessionKind,
    pub short_name: String,
    pub core: Arc<Mutex<TerminalCore>>,
    writer: Arc<BackendWriter>,
    resize_sig: Option<Arc<ResizeSignal>>,
    dirty: Arc<AtomicBool>,
    wake_pending: Arc<AtomicBool>,
}

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

impl TerminalSession {
    /// Spawns a local shell in a native PTY.
    pub fn spawn_local(
        shell: &ShellProfile,
        cwd: Option<&Path>,
        cols: u16,
        rows: u16,
        theme_rgb: ((u8, u8, u8), (u8, u8, u8)),
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self, String> {
        let cols = cols.max(2);
        let rows = rows.max(1);
        let (reader, handle) = pty::spawn_local_pty(shell, cwd, cols, rows)?;
        let handle = Arc::new(handle);
        let writer = Arc::new(BackendWriter::Local(handle));
        let initial_cwd = cwd
            .filter(|p| p.is_dir())
            .map(|p| p.to_string_lossy().into_owned())
            .or_else(|| {
                dirs::home_dir()
                    .or_else(|| std::env::current_dir().ok())
                    .map(|p| p.to_string_lossy().into_owned())
            });
        let mut grid = TerminalGrid::new(cols as usize, rows as usize);
        grid.theme_fg_rgb = theme_rgb.0;
        grid.theme_bg_rgb = theme_rgb.1;
        grid.cwd = initial_cwd.clone();

        let core = Arc::new(Mutex::new(TerminalCore {
            grid,
            alive: true,
            exit_code: None,
            initial_cwd,
            last_output_at: Instant::now(),
        }));
        let dirty = Arc::new(AtomicBool::new(true));
        let wake_pending = Arc::new(AtomicBool::new(false));
        spawn_reader_thread(
            reader,
            core.clone(),
            writer.clone(),
            dirty.clone(),
            wake_pending.clone(),
            wake,
        );

        let resize_sig = Some(ResizeSignal::new(writer.clone()));
        Ok(Self {
            id: NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed),
            kind: SessionKind::Local {
                shell_id: shell.id.clone(),
                shell_label: shell.label.clone(),
            },
            short_name: shell.short_label.clone(),
            core,
            writer,
            resize_sig,
            dirty,
            wake_pending,
        })
    }

    /// Spawns an interactive remote PTY shell over an already-connected SSH [`SshSession`].
    pub fn spawn_ssh(
        session: &SshSession,
        label: String,
        initial_dir: Option<&str>,
        cols: u16,
        rows: u16,
        theme_rgb: ((u8, u8, u8), (u8, u8, u8)),
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self, String> {
        let cols = cols.max(2);
        let rows = rows.max(1);
        let channel = session.shell_pty(cols as u32, rows as u32)?;
        let (reader, ssh_writer) = channel.split();
        if let Some(dir) = initial_dir.filter(|d| !d.trim().is_empty() && *d != "/") {
            let escaped = dir.replace('\'', "'\\''");
            let cd_cmd = format!("cd '{escaped}' && clear\r");
            let _ = ssh_writer.write_all(cd_cmd.as_bytes());
        }
        let writer = Arc::new(BackendWriter::Ssh(ssh_writer));
        let mut grid = TerminalGrid::new(cols as usize, rows as usize);
        grid.theme_fg_rgb = theme_rgb.0;
        grid.theme_bg_rgb = theme_rgb.1;
        grid.cwd = initial_dir.map(str::to_owned);

        let core = Arc::new(Mutex::new(TerminalCore {
            grid,
            alive: true,
            exit_code: None,
            initial_cwd: initial_dir.map(str::to_owned),
            last_output_at: Instant::now(),
        }));
        let dirty = Arc::new(AtomicBool::new(true));
        let wake_pending = Arc::new(AtomicBool::new(false));
        spawn_reader_thread(
            reader,
            core.clone(),
            writer.clone(),
            dirty.clone(),
            wake_pending.clone(),
            wake,
        );

        let resize_sig = Some(ResizeSignal::new(writer.clone()));
        Ok(Self {
            id: NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed),
            kind: SessionKind::Ssh {
                target: label.clone(),
            },
            short_name: format!("ssh {label}"),
            core,
            writer,
            resize_sig,
            dirty,
            wake_pending,
        })
    }

    /// Creates a deterministic in-memory demo session (used by headless scenes and UI tests).
    pub fn demo(cols: u16, rows: u16) -> Self {
        let mut grid = TerminalGrid::new(cols.max(20) as usize, rows.max(6) as usize);
        grid.title = "pwsh · KamkmDirStat".into();
        grid.cwd = Some(r"D:\projects\KamkmDirStat".into());
        grid.feed(
            concat!(
                "\x1b[34m╭─\x1b[0m \x1b[1;36mD:\\projects\\KamkmDirStat\x1b[0m ",
                "\x1b[32mfeat/archive-and-power-tools\x1b[0m \x1b[2mvia\x1b[0m \x1b[31m🦀 v1.98.1\x1b[0m\r\n",
                "\x1b[34m╰─❯\x1b[0m git status -sb\r\n",
                "\x1b[1;32m## feat/archive-and-power-tools...origin/feat/archive-and-power-tools\x1b[0m\r\n",
                "\x1b[32m M\x1b[0m rune-app/src/backend/terminal/vt.rs\r\n",
                "\x1b[32m M\x1b[0m rune-app/src/ui/terminal.rs\r\n",
                "\r\n",
                "\x1b[34m╰─❯\x1b[0m cargo check --manifest-path rune-app/Cargo.toml\r\n",
                "    \x1b[1;32mChecking\x1b[0m kamkmdirstat-rune v0.9.0 (D:\\projects\\KamkmDirStat\\rune-app)\r\n",
                "    \x1b[1;32mFinished\x1b[0m `dev` profile [unoptimized + debuginfo] target(s) in 1.42s\r\n",
                "\r\n",
                "\x1b[34m╰─❯\x1b[0m "
            )
            .as_bytes(),
        );
        let core = Arc::new(Mutex::new(TerminalCore {
            grid,
            alive: true,
            exit_code: None,
            initial_cwd: Some(r"D:\projects\KamkmDirStat".into()),
            last_output_at: Instant::now(),
        }));
        Self {
            id: NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed),
            kind: SessionKind::Demo,
            short_name: "pwsh".into(),
            core,
            writer: Arc::new(BackendWriter::None),
            resize_sig: None,
            dirty: Arc::new(AtomicBool::new(false)),
            wake_pending: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn write_bytes(&self, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.writer.write_all(bytes);
        }
    }

    /// Pastes text into the PTY, honoring bracketed paste mode (`?2004`) when enabled.
    pub fn paste_text(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        let bracketed = self
            .core
            .lock()
            .map(|c| c.grid.bracketed_paste)
            .unwrap_or(false);
        // Normalize CRLF/LF into CR for interactive shells.
        let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
        if bracketed {
            let mut buf = Vec::with_capacity(normalized.len() + 12);
            buf.extend_from_slice(b"\x1b[200~");
            buf.extend_from_slice(normalized.as_bytes());
            buf.extend_from_slice(b"\x1b[201~");
            self.write_bytes(&buf);
        } else {
            self.write_bytes(normalized.as_bytes());
        }
    }

    /// Resizes the VT grid immediately and dispatches the OS PTY resize asynchronously on
    /// the coalesced background resize worker so the UI thread never stalls on ConPTY IPC.
    pub fn resize(&self, cols: u16, rows: u16) {
        let cols = cols.clamp(2, 500);
        let rows = rows.clamp(1, 200);
        let changed = if let Ok(mut core) = self.core.lock() {
            if core.grid.cols() == cols as usize && core.grid.rows() == rows as usize {
                false
            } else {
                core.grid.resize(cols as usize, rows as usize);
                true
            }
        } else {
            false
        };
        if changed {
            if let Some(sig) = &self.resize_sig {
                sig.request(cols, rows);
            } else {
                self.writer.resize(cols, rows);
            }
            self.dirty.store(true, Ordering::Release);
        }
    }

    /// Updates theme RGB hints for OSC 10/11 queries.
    pub fn set_theme_rgb(&self, fg: (u8, u8, u8), bg: (u8, u8, u8)) {
        if let Ok(mut core) = self.core.lock() {
            core.grid.theme_fg_rgb = fg;
            core.grid.theme_bg_rgb = bg;
        }
    }

    /// Clears both visible grid and scrollback.
    pub fn clear(&self) {
        if let Ok(mut core) = self.core.lock() {
            core.grid.clear_all();
        }
        self.dirty.store(true, Ordering::Release);
    }

    /// Sends a `cd` command into a local shell to sync with an Explorer folder.
    pub fn cd_to(&self, dir: &Path) {
        let path_str = dir.to_string_lossy();
        let cmd = match &self.kind {
            SessionKind::Local { shell_id, .. } if shell_id == "cmd" => {
                format!("cd /d \"{}\"\r", path_str.replace('"', "\"\""))
            }
            SessionKind::Local { shell_id, .. } if shell_id == "pwsh" || shell_id == "powershell" => {
                format!("Set-Location -LiteralPath '{}'\r", path_str.replace('\'', "''"))
            }
            _ => {
                format!("cd '{}'\r", path_str.replace('\'', "'\\''"))
            }
        };
        self.write_bytes(cmd.as_bytes());
    }

    /// Returns true if new output or state changes arrived since the last poll.
    pub fn take_dirty(&self) -> bool {
        self.wake_pending.store(false, Ordering::Release);
        self.dirty.swap(false, Ordering::AcqRel)
    }

    /// Display label for the tab strip.
    pub fn tab_title(&self) -> String {
        if let Ok(core) = self.core.lock() {
            let title = core.grid.title.trim();
            if !title.is_empty() {
                // Trim verbose Windows exe paths like `C:\Program Files\PowerShell\7\pwsh.exe`
                if let Some(stem) = Path::new(title).file_stem().and_then(|s| s.to_str())
                    && (title.contains(":\\") || title.ends_with(".exe"))
                {
                    if let Some(cwd) = core.grid.cwd.as_deref() {
                        let leaf = Path::new(cwd)
                            .file_name()
                            .and_then(|s| s.to_str())
                            .filter(|s| !s.is_empty())
                            .unwrap_or(cwd);
                        return format!("{stem} · {leaf}");
                    }
                    return stem.to_string();
                }
                return title.to_string();
            }
            if let Some(cwd) = core.grid.cwd.as_deref() {
                let leaf = Path::new(cwd)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(cwd);
                return format!("{} · {leaf}", self.short_name);
            }
        }
        self.short_name.clone()
    }

    /// Current working directory, if known.
    pub fn cwd(&self) -> Option<String> {
        self.core
            .lock()
            .ok()
            .and_then(|c| c.grid.cwd.clone().or_else(|| c.initial_cwd.clone()))
    }

    pub fn is_alive(&self) -> bool {
        self.core.lock().map(|c| c.alive).unwrap_or(false)
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.core.lock().ok().and_then(|c| c.exit_code)
    }

    pub fn is_ssh(&self) -> bool {
        matches!(self.kind, SessionKind::Ssh { .. })
    }

    /// Terminates the underlying PTY session cleanly.
    pub fn close(&self) {
        if let Some(sig) = &self.resize_sig {
            sig.stop();
        }
        self.writer.kill();
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        self.close();
    }
}

/// Formats dropped filesystem paths for pasting safely into the current shell.
pub fn quote_dropped_paths(paths: &[PathBuf], kind: &SessionKind) -> String {
    let is_cmd = matches!(kind, SessionKind::Local { shell_id, .. } if shell_id == "cmd");
    let mut out = String::new();
    for (i, p) in paths.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let s = p.to_string_lossy();
        if is_cmd {
            if s.contains(' ') {
                out.push('"');
                out.push_str(&s.replace('"', "\"\""));
                out.push('"');
            } else {
                out.push_str(&s);
            }
        } else if s.chars().any(|c| c.is_whitespace() || matches!(c, '\'' | '"' | '$' | '&' | ';' | '(' | ')' | '`')) {
            out.push('\'');
            out.push_str(&s.replace('\'', "''"));
            out.push('\'');
        } else {
            out.push_str(&s);
        }
    }
    out
}

fn spawn_reader_thread<R: Read + Send + 'static>(
    mut reader: R,
    core: Arc<Mutex<TerminalCore>>,
    writer: Arc<BackendWriter>,
    dirty: Arc<AtomicBool>,
    wake_pending: Arc<AtomicBool>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
) {
    let _ = std::thread::Builder::new()
        .name("kamkm-pty-read".into())
        .spawn(move || {
            let mut buf = [0u8; 32 * 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let replies = if let Ok(mut c) = core.lock() {
                            c.grid.feed(&buf[..n]);
                            c.last_output_at = Instant::now();
                            c.grid.take_replies()
                        } else {
                            break;
                        };
                        if !replies.is_empty() {
                            writer.write_all(&replies);
                        }
                        dirty.store(true, Ordering::Release);
                        // Coalesce UI wakes: 0ms latency on first byte, zero duplicate event-loop spam
                        // while a poll frame is already queued.
                        if let Some(wake_fn) = &wake
                            && !wake_pending.swap(true, Ordering::AcqRel)
                        {
                            wake_fn();
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            // Mark session exited and emit a subtle exit notice into the grid.
            let code = writer.exit_code();
            if let Ok(mut c) = core.lock() {
                c.alive = false;
                c.exit_code = code;
                let msg = match code {
                    Some(0) => "\r\n\x1b[2m[Process exited with code 0]\x1b[0m\r\n".to_string(),
                    Some(n) => format!("\r\n\x1b[31m[Process exited with code {n}]\x1b[0m\r\n"),
                    None => "\r\n\x1b[2m[Session closed]\x1b[0m\r\n".to_string(),
                };
                c.grid.feed(msg.as_bytes());
            }
            dirty.store(true, Ordering::Release);
            if let Some(wake_fn) = &wake {
                wake_fn();
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn real_pty_echo_and_exit_roundtrip() {
        #[cfg(windows)]
        let profile = ShellProfile {
            id: "cmd-test".into(),
            label: "Command Prompt".into(),
            short_label: "cmd".into(),
            program: std::env::var("COMSPEC").unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".into()),
            args: vec!["/C".into(), "echo KAMKM_PTY_OK".into()],
        };
        #[cfg(unix)]
        let profile = ShellProfile {
            id: "sh-test".into(),
            label: "Shell".into(),
            short_label: "sh".into(),
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "echo KAMKM_PTY_OK".into()],
        };

        let sess = TerminalSession::spawn_local(
            &profile,
            None,
            80,
            24,
            ((230, 232, 238), (17, 19, 24)),
            None,
        )
        .expect("spawn local PTY");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_marker = false;
        while Instant::now() < deadline {
            if let Ok(core) = sess.core.lock() {
                if !core.grid.search("KAMKM_PTY_OK").is_empty() {
                    saw_marker = true;
                }
                if saw_marker && !core.alive {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(saw_marker, "expected PTY output to contain KAMKM_PTY_OK");
        sess.close();
    }

    #[test]
    fn real_pty_interactive_input_resize_and_clean_exit() {
        #[cfg(windows)]
        let profile = ShellProfile {
            id: "cmd-interactive".into(),
            label: "Command Prompt".into(),
            short_label: "cmd".into(),
            program: std::env::var("COMSPEC").unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".into()),
            args: Vec::new(),
        };
        #[cfg(unix)]
        let profile = ShellProfile {
            id: "sh-interactive".into(),
            label: "Shell".into(),
            short_label: "sh".into(),
            program: "/bin/sh".into(),
            args: Vec::new(),
        };

        let sess = TerminalSession::spawn_local(
            &profile,
            None,
            90,
            24,
            ((230, 232, 238), (17, 19, 24)),
            None,
        )
        .expect("spawn interactive PTY");

        // Exercise live resize + interactive stdin write + stdout VT capture + clean exit.
        sess.resize(110, 30);
        sess.write_bytes(b"echo KAMKM_INTERACTIVE_42\r");

        let deadline = Instant::now() + Duration::from_secs(6);
        let mut saw_reply = false;
        while Instant::now() < deadline {
            if let Ok(core) = sess.core.lock()
                && !core.grid.search("KAMKM_INTERACTIVE_42").is_empty()
            {
                saw_reply = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(saw_reply, "expected interactive PTY to echo KAMKM_INTERACTIVE_42");

        sess.write_bytes(b"exit\r");
        let exit_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < exit_deadline {
            if !sess.is_alive() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(!sess.is_alive(), "expected PTY shell to exit cleanly after `exit`");
    }
}
