//! Helpers shared by the Linux and macOS monitors: account names, the privilege level and
//! running a command as root through sudo, as remote_monitor.py and local_darwin.go do.
//! Passwords are passed to sudo on standard input for one command and never kept.

#![allow(dead_code)]

use std::ffi::CStr;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The account name of `uid`, or the number when it has none.
pub(crate) fn user_name(uid: u32) -> String {
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0 as libc::c_char; 16384];
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    let r = unsafe { libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), buf.len(), &mut result) };
    if r != 0 || result.is_null() || pwd.pw_name.is_null() {
        return uid.to_string();
    }
    unsafe { CStr::from_ptr(pwd.pw_name) }.to_string_lossy().into_owned()
}

fn group_name(gid: libc::gid_t) -> Option<String> {
    let mut grp: libc::group = unsafe { std::mem::zeroed() };
    let mut buf = vec![0 as libc::c_char; 16384];
    let mut result: *mut libc::group = std::ptr::null_mut();
    let r = unsafe { libc::getgrgid_r(gid, &mut grp, buf.as_mut_ptr(), buf.len(), &mut result) };
    if r != 0 || result.is_null() || grp.gr_name.is_null() {
        return None;
    }
    Some(unsafe { CStr::from_ptr(grp.gr_name) }.to_string_lossy().into_owned())
}

fn group_names() -> Vec<String> {
    let n = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
    let mut gids = vec![0 as libc::gid_t; n.max(0) as usize];
    let n = unsafe { libc::getgroups(gids.len() as libc::c_int, gids.as_mut_ptr()) };
    gids.truncate(n.max(0) as usize);
    gids.push(unsafe { libc::getegid() });
    gids.sort_unstable();
    gids.dedup();
    gids.into_iter().filter_map(group_name).collect()
}

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
        .unwrap_or(false)
}

pub(crate) fn effective_uid() -> u32 {
    unsafe { libc::geteuid() }
}

/// "root", "sudo" (no password needed), "sudo-password" or "none". sudo is probed only
/// for members of an administrator group, so ordinary accounts do not trigger "user NOT
/// in sudoers" reports.
pub(crate) fn privilege(admin_groups: &[&str], need_sudo_on_path: bool) -> String {
    if effective_uid() == 0 {
        return "root".into();
    }
    if need_sudo_on_path && !on_path("sudo") {
        return "none".into();
    }
    if !group_names().iter().any(|g| admin_groups.contains(&g.as_str())) {
        return "none".into();
    }
    match run(&["sudo", "-n", "true"], None, Duration::from_secs(5)) {
        Ok(out) if out.success => "sudo".into(),
        _ => "sudo-password".into(),
    }
}

struct Output {
    success: bool,
    code: Option<i32>,
    stderr: String,
}

enum RunFailure {
    Spawn(String),
    TimedOut(String),
}

/// Runs `argv` with `input` on standard input, stopping it after `timeout`.
fn run(argv: &[&str], input: Option<Vec<u8>>, timeout: Duration) -> Result<Output, RunFailure> {
    let mut child = Command::new(argv[0])
        .args(&argv[1..])
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| RunFailure::Spawn(e.to_string()))?;
    if let (Some(data), Some(mut stdin)) = (input, child.stdin.take()) {
        let _ = stdin.write_all(&data);
    }
    let mut stderr = child.stderr.take();
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(s) = stderr.as_mut() {
            let _ = s.read_to_string(&mut text);
        }
        text
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => break None,
        }
    };
    let Some(status) = status else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(RunFailure::TimedOut(reader.join().unwrap_or_default()));
    };
    Ok(Output { success: status.success(), code: status.code(), stderr: reader.join().unwrap_or_default() })
}

/// Whose wording `run_sudo` uses.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SudoFlavor {
    /// remote_monitor.py
    Linux,
    /// local_darwin.go
    Mac,
}

const SUDO_REFUSED: &str = "sudo refused the command. Check the password and that this account may use sudo.";

/// Runs `command` as root at privilege `level`. With "sudo-password" the password goes to
/// sudo on standard input.
pub(crate) fn run_sudo(level: &str, command: &[&str], password: &str, flavor: SudoFlavor) -> Result<(), String> {
    let mut argv: Vec<&str> = match level {
        "root" => Vec::new(),
        "sudo" => vec!["sudo", "-n", "--"],
        "sudo-password" => vec!["sudo", "-S", "-p", "", "--"],
        _ => {
            return Err(match flavor {
                SudoFlavor::Linux => "This account does not have root or sudo access.",
                SudoFlavor::Mac => "This account is not an administrator.",
            }
            .into());
        }
    };
    argv.extend_from_slice(command);
    let input = (level == "sudo-password").then(|| format!("{password}\n").into_bytes());
    let timeout = Duration::from_secs(if flavor == SudoFlavor::Linux { 20 } else { 30 });
    let (stderr, code) = match run(&argv, input, timeout) {
        Ok(out) if out.success => return Ok(()),
        Ok(out) => (out.stderr, out.code),
        Err(RunFailure::Spawn(e)) => return Err(e),
        Err(RunFailure::TimedOut(stderr)) => {
            if flavor == SudoFlavor::Linux {
                return Err("The privileged command timed out.".into());
            }
            (stderr, None)
        }
    };
    let last = stderr.trim().lines().last().unwrap_or("").trim().to_string();
    let exit = match code {
        Some(c) => format!("exit status {c}"),
        None => "signal: killed".to_string(),
    };
    match flavor {
        SudoFlavor::Linux => {
            let message = if last.is_empty() { exit } else { last.chars().take(300).collect() };
            if level != "root" && message.starts_with("sudo:") {
                return Err(SUDO_REFUSED.into());
            }
            Err(message)
        }
        SudoFlavor::Mac => {
            if level != "root" && (last.is_empty() || last.starts_with("sudo:")) {
                return Err(SUDO_REFUSED.into());
            }
            Err(if last.is_empty() { exit } else { last })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_of_this_account() {
        let me = user_name(effective_uid());
        assert!(!me.is_empty());
        assert_eq!(user_name(0), "root");
    }

    #[test]
    fn sudo_without_access_is_refused() {
        assert_eq!(
            run_sudo("none", &["true"], "", SudoFlavor::Linux).unwrap_err(),
            "This account does not have root or sudo access."
        );
        assert_eq!(run_sudo("none", &["true"], "", SudoFlavor::Mac).unwrap_err(), "This account is not an administrator.");
    }

    #[test]
    fn failing_commands_report_their_last_line() {
        let err = run_sudo("root", &["sh", "-c", "echo first >&2; echo 'no such thing' >&2; exit 3"], "", SudoFlavor::Linux);
        assert_eq!(err.unwrap_err(), "no such thing");
        assert_eq!(run_sudo("root", &["sh", "-c", "exit 4"], "", SudoFlavor::Linux).unwrap_err(), "exit status 4");
        assert!(run_sudo("root", &["true"], "", SudoFlavor::Mac).is_ok());
    }
}
