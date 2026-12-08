//! The local monitor on Linux runs the same sampler as servers, remote_monitor.py, as a
//! child process with KAMKM_LOCAL=1 (port of internal/monitor/local_linux.go).
//!
//! The synchronous [`end_process`] and [`drop_caches`] carry out the script's actions
//! in-process with the same rules and messages, for callers that do not run a session.

#![allow(dead_code)]

use super::monitor::{MonitorAction, RunContext, RunError};
use super::monitor_proto::{ProtocolOptions, REMOTE_MONITOR_SCRIPT, run_protocol};
use super::monitor_unix::{SudoFlavor, privilege, run_sudo};
use std::collections::HashSet;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const EXITED: &str = "The process had already exited.";

/// Runs the local monitor: python3 with the embedded script.
pub fn run_local(ctx: &RunContext) -> Result<(), RunError> {
    let spawned = Command::new("python3")
        .args(["-u", "-c", REMOTE_MONITOR_SCRIPT])
        .env("KAMKM_LOCAL", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(RunError::Failed(
                "Monitoring this computer needs Python 3. Install the python3 package and try again.".into(),
            ));
        }
        Err(e) => return Err(RunError::Failed(e.to_string())),
    };
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(RunError::Failed("Could not talk to the monitor.".into()));
    };
    let child: Arc<Mutex<Child>> = Arc::new(Mutex::new(child));
    let abort: Arc<dyn Fn() + Send + Sync> = {
        let child = child.clone();
        Arc::new(move || {
            let _ = child.lock().unwrap().kill();
        })
    };
    {
        let abort = abort.clone();
        ctx.cancel.on_cancel(move || abort());
    }
    let opts = ProtocolOptions { local_app_pid: Some(std::process::id()), ..Default::default() };
    let result = run_protocol(stdout, stdin, abort.clone(), "this computer", ctx, &opts);
    // The sampler exits when its input closes, which happens as the writer finishes.
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let exited = matches!(child.lock().unwrap().try_wait(), Ok(Some(_)) | Err(_));
        if exited {
            break;
        }
        if Instant::now() >= deadline {
            abort();
            let _ = child.lock().unwrap().wait();
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    result
}

/// Parent PID and start time (clock ticks after boot) from /proc/PID/stat.
fn read_stat(pid: u32) -> Option<(u32, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = stat.get(stat.rfind(')')? + 2..)?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    Some((fields.get(1)?.parse().ok()?, fields.get(19)?.parse().ok()?))
}

/// The start time token samples report for a process.
pub fn process_start(pid: u32) -> Option<u64> {
    read_stat(pid).map(|(_, start)| start)
}

/// This app and every process above it, plus init.
fn protected_pids() -> HashSet<u32> {
    let mut pids: HashSet<u32> = [0, 1].into();
    let mut pid = std::process::id();
    while pid > 1 && pids.insert(pid) {
        match read_stat(pid) {
            Some((ppid, _)) => pid = ppid,
            None => break,
        }
    }
    pids
}

fn level() -> &'static str {
    static LEVEL: OnceLock<String> = OnceLock::new();
    LEVEL.get_or_init(|| privilege(&["sudo", "wheel", "admin"], true))
}

/// Ends a process with the rules of the script's end_process.
pub fn end_process(a: &MonitorAction) -> Result<String, String> {
    let sig = match a.signal.as_str() {
        "TERM" => libc::SIGTERM,
        "KILL" => libc::SIGKILL,
        _ => return Err("Invalid request to end a process.".into()),
    };
    if a.pid <= 0 || a.pid > u32::MAX as i64 {
        return Err("Invalid request to end a process.".into());
    }
    let pid = a.pid as u32;
    if protected_pids().contains(&pid) {
        return Err("This process is part of the system or this monitoring session and cannot be ended here.".into());
    }
    let Some((ppid, start)) = read_stat(pid) else {
        return Ok(EXITED.into());
    };
    if start as i64 != a.start {
        return Ok(EXITED.into());
    }
    if pid == 2 || ppid == 2 {
        return Err("Kernel threads cannot be ended.".into());
    }
    if unsafe { libc::kill(pid as libc::pid_t, sig) } != 0 {
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::ESRCH) => return Ok(EXITED.into()),
            Some(libc::EPERM) => {
                let level = level();
                if level == "none" {
                    return Err(
                        "You can only end your own processes. Connect as root or a sudo user to end this one.".into()
                    );
                }
                run_sudo(level, &["kill", "-s", &a.signal, &pid.to_string()], &a.password, SudoFlavor::Linux)?;
            }
            _ => return Err(err.to_string()),
        }
    }
    let verb = if sig == libc::SIGKILL { "Force-ended" } else { "Asked to end" };
    Ok(format!("{verb} process {pid}."))
}

/// Page cache plus buffers, as the script counts what dropping caches frees.
fn cache_bytes() -> u64 {
    let Ok(text) = std::fs::read_to_string("/proc/meminfo") else { return 0 };
    let field = |key: &str| -> i64 {
        text.lines()
            .find_map(|l| l.strip_prefix(key).and_then(|r| r.strip_prefix(':')))
            .and_then(|r| r.split_whitespace().next())
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(0)
            * 1024
    };
    let cached = (field("Cached") + field("SReclaimable") - field("Shmem")).max(0);
    (cached + field("Buffers")).max(0) as u64
}

/// Frees the page cache, as the script's drop_caches.
pub fn drop_caches(a: &MonitorAction) -> Result<String, String> {
    let level = level();
    if level == "none" {
        return Err("Freeing the cache needs root or sudo access.".into());
    }
    let before = cache_bytes();
    run_sudo(level, &["sh", "-c", "sync && echo 3 > /proc/sys/vm/drop_caches"], &a.password, SudoFlavor::Linux)?;
    let freed = before.saturating_sub(cache_bytes());
    Ok(format!("Cache freed. About {} MiB of cached memory was released.", freed >> 20))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::monitor::{MonitorSession, MonitorStatus, MonitorTarget};

    fn python_available() -> bool {
        Command::new("python3").arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok()
    }

    fn wait_status(session: &MonitorSession, what: &str, done: impl Fn(&MonitorStatus) -> bool) -> MonitorStatus {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let s = session.status();
            if done(&s) {
                return s;
            }
            assert!(s.running, "monitor stopped: {:?}", s.error);
            assert!(Instant::now() < deadline, "timed out waiting for {what}: {s:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn local_monitor_samples_and_ends_process() {
        if !python_available() {
            eprintln!("python3 is not installed; skipping");
            return;
        }
        let session = MonitorSession::new();
        session.start(MonitorTarget::local());
        let s = wait_status(&session, "two samples", |s| s.seq >= 2);
        let hello = s.hello.clone().unwrap();
        assert!(hello.platform == "linux" && !hello.user.is_empty() && !hello.privilege.is_empty(), "{hello:?}");
        let sample = s.sample.clone().unwrap();
        assert!(!sample.per_core.is_empty() && (0.0..=100.0).contains(&sample.cpu_pct));
        assert!(sample.mem_total > 0 && sample.mem_used > 0 && sample.mem_used <= sample.mem_total);
        assert!(sample.total_process_count >= 3 && !sample.processes.is_empty());
        assert!(sample.processes_complete, "local samples list every process");
        assert!(sample.processes.iter().any(|p| p.pid == std::process::id() && p.protected));

        let mut victim = Command::new("sleep").arg("60").spawn().unwrap();
        let start = process_start(victim.id()).unwrap();
        session.action(MonitorAction::end_process(1, victim.id(), start + 1, false, None)).unwrap();
        session.action(MonitorAction::end_process(2, victim.id(), start, false, None)).unwrap();
        let s = wait_status(&session, "both results", |s| s.result(1).is_some() && s.result(2).is_some());
        assert!(s.result(1).unwrap().message.contains("already exited"), "{:?}", s.result(1));
        assert!(s.result(2).unwrap().ok, "{:?}", s.result(2));
        let deadline = Instant::now() + Duration::from_secs(10);
        while victim.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "process still running after End");
            std::thread::sleep(Duration::from_millis(50));
        }
        session.stop();
    }

    #[test]
    fn first_sample_is_quick() {
        if !python_available() {
            return;
        }
        let began = Instant::now();
        let session = MonitorSession::new();
        session.start(MonitorTarget::local());
        wait_status(&session, "the first sample", |s| s.seq >= 1);
        assert!(began.elapsed() < Duration::from_millis(1500), "first sample took {:?}", began.elapsed());
    }

    #[test]
    fn native_end_refuses_protected_and_stale() {
        let me = std::process::id();
        let a = MonitorAction::end_process(1, me, process_start(me).unwrap(), true, None);
        assert!(end_process(&a).unwrap_err().contains("cannot be ended here"));
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let start = process_start(child.id()).unwrap();
        let stale = MonitorAction::end_process(1, child.id(), start + 1, true, None);
        assert_eq!(end_process(&stale).unwrap(), EXITED);
        let fresh = MonitorAction::end_process(1, child.id(), start, true, None);
        assert_eq!(end_process(&fresh).unwrap(), format!("Force-ended process {}.", child.id()));
        let _ = child.wait();
    }
}
