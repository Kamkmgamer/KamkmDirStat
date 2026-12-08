//! Process identity outside Windows (the Go app's `identity_other.go`). Signatures and
//! publishers come from Windows Authenticode, so here a process stays unidentified.

use super::history_store::HistProcess;

/// Signature and publisher identity currently come from Windows Authenticode only.
pub fn identify_process(p: HistProcess) -> HistProcess {
    p
}

/// Whether a process that left the busiest-process list still runs, if that can be told.
pub fn process_alive(p: &HistProcess) -> Option<bool> {
    #[cfg(target_os = "linux")]
    {
        if p.pid <= 0 {
            return None;
        }
        Some(std::path::Path::new(&format!("/proc/{}", p.pid)).exists())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = p;
        None
    }
}

/// The path of a running process's executable, when it can be read.
pub fn process_image_path(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link(format!("/proc/{pid}/exe")).ok().map(|p| p.to_string_lossy().into_owned())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_is_unknown() {
        let p = identify_process(HistProcess { cmd: "/usr/sbin/sshd".into(), ..Default::default() });
        assert!(p.signed.is_none() && p.publisher.is_empty());
    }
}
