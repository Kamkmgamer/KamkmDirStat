//! Inspects which running processes currently hold open handles or locks on a local file or
//! folder ("Who is using this?").
//!
//! - Windows: Uses the Restart Manager API (`RmStartSession` / `RmRegisterResources` / `RmGetList`).
//! - Linux: Scans `/proc/<pid>/{fd,cwd,maps}` against the canonical target path.
//! - macOS: Queries `lsof -F pcn`.

use std::path::{Path, PathBuf};

/// One process currently using or locking a file/folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileLockEntry {
    pub pid: u32,
    pub name: String,
    pub detail: String,
    pub app_type: String,
    pub is_self: bool,
}

/// Complete inspection report for one target path.
#[derive(Debug, Clone)]
pub struct FileLockReport {
    pub target: PathBuf,
    pub scanned_files: usize,
    pub locks: Vec<FileLockEntry>,
    pub note: Option<String>,
}

/// Finds processes currently holding open handles to `path` (or up to 64 files inside a folder).
pub fn find_file_locks(path: &Path) -> Result<FileLockReport, String> {
    if !path.exists() {
        return Err(format!("Path does not exist: {}", path.display()));
    }
    platform::find_file_locks(path)
}

#[cfg(windows)]
mod platform {
    use super::{FileLockEntry, FileLockReport};
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use windows::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
    use windows::Win32::System::RestartManager::{
        CCH_RM_SESSION_KEY, RM_APP_TYPE, RM_PROCESS_INFO, RmConsole, RmCritical, RmEndSession,
        RmExplorer, RmGetList, RmMainWindow, RmOtherWindow, RmRegisterResources, RmService,
        RmStartSession,
    };
    use windows::core::{PCWSTR, PWSTR};

    const MAX_FOLDER_FILES: usize = 64;
    const MAX_FOLDER_DEPTH: usize = 4;

    struct RmSession(u32);
    impl Drop for RmSession {
        fn drop(&mut self) {
            unsafe {
                let _ = RmEndSession(self.0);
            }
        }
    }

    fn collect_targets(root: &Path) -> (Vec<PathBuf>, bool) {
        if !root.is_dir() {
            return (vec![root.to_path_buf()], false);
        }
        let mut files = Vec::new();
        let mut stack = vec![(root.to_path_buf(), 0usize)];
        let mut truncated = false;
        while let Some((dir, depth)) = stack.pop() {
            let Ok(iter) = fs::read_dir(&dir) else {
                continue;
            };
            for item in iter.flatten() {
                let path = item.path();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.is_file() {
                    files.push(path);
                    if files.len() >= MAX_FOLDER_FILES {
                        truncated = true;
                        return (files, truncated);
                    }
                } else if meta.is_dir() && depth < MAX_FOLDER_DEPTH {
                    stack.push((path, depth + 1));
                }
            }
        }
        (files, truncated)
    }

    fn wide_z(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn from_wide_buf(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len]).trim().to_owned()
    }

    fn app_type_label(ty: RM_APP_TYPE) -> &'static str {
        if ty == RmMainWindow {
            "Desktop app"
        } else if ty == RmOtherWindow {
            "Windowed app"
        } else if ty == RmService {
            "Windows service"
        } else if ty == RmExplorer {
            "Windows Explorer"
        } else if ty == RmConsole {
            "Console app"
        } else if ty == RmCritical {
            "Critical system"
        } else {
            "Background process"
        }
    }

    pub(super) fn find_file_locks(path: &Path) -> Result<FileLockReport, String> {
        let (targets, truncated) = collect_targets(path);
        if targets.is_empty() {
            return Ok(FileLockReport {
                target: path.to_path_buf(),
                scanned_files: 0,
                locks: Vec::new(),
                note: Some("This folder contains no files to check for locks.".into()),
            });
        }

        let mut session_handle = 0u32;
        let mut session_key = [0u16; (CCH_RM_SESSION_KEY as usize) + 1];
        let start_err = unsafe {
            RmStartSession(
                &mut session_handle,
                Some(0),
                PWSTR(session_key.as_mut_ptr()),
            )
        };
        if start_err != ERROR_SUCCESS {
            return Err(format!(
                "Could not start Windows Restart Manager session (error {}).",
                start_err.0
            ));
        }
        let session = RmSession(session_handle);

        let wide_paths: Vec<Vec<u16>> = targets.iter().map(|p| wide_z(p)).collect();
        let ptrs: Vec<PCWSTR> = wide_paths.iter().map(|w| PCWSTR(w.as_ptr())).collect();
        let reg_err = unsafe { RmRegisterResources(session.0, Some(&ptrs), None, None) };
        if reg_err != ERROR_SUCCESS {
            return Err(format!(
                "Could not register path with Restart Manager (error {}).",
                reg_err.0
            ));
        }

        let mut needed = 0u32;
        let mut count = 0u32;
        let mut reboot_reasons = 0u32;
        let mut infos: Vec<RM_PROCESS_INFO> = Vec::new();

        let mut got_list = false;
        for _ in 0..4 {
            let err = unsafe {
                RmGetList(
                    session.0,
                    &mut needed,
                    &mut count,
                    if infos.is_empty() {
                        None
                    } else {
                        Some(infos.as_mut_ptr())
                    },
                    &mut reboot_reasons,
                )
            };
            if err == ERROR_SUCCESS {
                infos.truncate(count as usize);
                got_list = true;
                break;
            }
            if err == ERROR_MORE_DATA {
                let next_cap = (needed as usize).saturating_add(4);
                infos = vec![RM_PROCESS_INFO::default(); next_cap];
                count = next_cap as u32;
                continue;
            }
            return Err(format!(
                "Could not query open file handles (error {}).",
                err.0
            ));
        }
        if !got_list {
            return Err("Open handle list changed repeatedly while querying.".into());
        }

        let me = std::process::id();
        let mut by_pid: BTreeMap<u32, FileLockEntry> = BTreeMap::new();
        for info in infos {
            let pid = info.Process.dwProcessId;
            if pid == 0 {
                continue;
            }
            let app_name = from_wide_buf(&info.strAppName);
            let svc_name = from_wide_buf(&info.strServiceShortName);
            let name = if !app_name.is_empty() {
                app_name
            } else if !svc_name.is_empty() {
                svc_name.clone()
            } else {
                format!("PID {pid}")
            };
            let detail = if !svc_name.is_empty() && svc_name != name {
                format!("Service: {svc_name}")
            } else {
                format!("Session {}", info.TSSessionId)
            };
            by_pid.entry(pid).or_insert(FileLockEntry {
                pid,
                name,
                detail,
                app_type: app_type_label(info.ApplicationType).into(),
                is_self: pid == me,
            });
        }

        let note = if truncated {
            Some(format!(
                "Checked the first {MAX_FOLDER_FILES} files inside this folder (Restart Manager)."
            ))
        } else if path.is_dir() {
            Some(format!(
                "Checked {} file(s) inside this folder (Restart Manager).",
                targets.len()
            ))
        } else {
            None
        };

        Ok(FileLockReport {
            target: path.to_path_buf(),
            scanned_files: targets.len(),
            locks: by_pid.into_values().collect(),
            note,
        })
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::{FileLockEntry, FileLockReport};
    use rayon::prelude::*;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
        if needle.is_empty() {
            return true;
        }
        let first = needle[0];
        let mut pos = 0;
        while pos + needle.len() <= haystack.len() {
            let Some(rel) = haystack[pos..].iter().position(|&b| b == first) else {
                return false;
            };
            let idx = pos + rel;
            if idx + needle.len() <= haystack.len() && &haystack[idx..idx + needle.len()] == needle {
                return true;
            }
            pos = idx + 1;
        }
        false
    }

    pub(super) fn find_file_locks(path: &Path) -> Result<FileLockReport, String> {
        let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let is_dir = canonical.is_dir();
        let target_bytes = canonical.to_string_lossy().into_owned().into_bytes();
        let me = std::process::id();

        let proc_dir = fs::read_dir("/proc").map_err(|e| format!("Could not read /proc: {e}"))?;
        let pids: Vec<(u32, PathBuf)> = proc_dir
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let pid = name.parse::<u32>().ok()?;
                Some((pid, entry.path()))
            })
            .collect();

        let matches = |candidate: &Path| {
            if is_dir {
                candidate == canonical || candidate.starts_with(&canonical)
            } else {
                candidate == canonical
            }
        };

        let found: Vec<(u32, FileLockEntry)> = pids
            .into_par_iter()
            .filter_map(|(pid, pdir)| {
                let mut matched_how: Option<String> = None;

                if let Ok(cwd) = fs::read_link(pdir.join("cwd")) {
                    if matches(&cwd) {
                        matched_how = Some(format!("cwd: {}", cwd.display()));
                    }
                }
                if matched_how.is_none() {
                    if let Ok(fds) = fs::read_dir(pdir.join("fd")) {
                        for fd in fds.flatten() {
                            if let Ok(link) = fs::read_link(fd.path()) {
                                if matches(&link) {
                                    matched_how =
                                        Some(format!("fd {}", fd.file_name().to_string_lossy()));
                                    break;
                                }
                            }
                        }
                    }
                }
                if matched_how.is_none() {
                    if let Ok(maps) = fs::read(pdir.join("maps")) {
                        if contains_bytes(&maps, &target_bytes) {
                            matched_how = Some("memory-mapped".into());
                        }
                    }
                }

                let detail = matched_how?;
                let comm = fs::read_to_string(pdir.join("comm"))
                    .map(|s| s.trim().to_owned())
                    .unwrap_or_else(|_| format!("PID {pid}"));
                Some((
                    pid,
                    FileLockEntry {
                        pid,
                        name: comm,
                        detail,
                        app_type: "Process".into(),
                        is_self: pid == me,
                    },
                ))
            })
            .collect();

        let by_pid: BTreeMap<u32, FileLockEntry> = found.into_iter().collect();

        Ok(FileLockReport {
            target: canonical,
            scanned_files: 1,
            locks: by_pid.into_values().collect(),
            note: Some("Processes owned by other users may require elevated privileges to inspect.".into()),
        })
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{FileLockEntry, FileLockReport};
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::process::Command;

    pub(super) fn find_file_locks(path: &Path) -> Result<FileLockReport, String> {
        let mut cmd = Command::new("lsof");
        cmd.args(["-F", "pcn"]);
        if path.is_dir() {
            cmd.arg("+d");
        } else {
            cmd.arg("--");
        }
        cmd.arg(path);
        let out = cmd
            .output()
            .map_err(|e| format!("Could not run lsof: {e}"))?;
        let text = String::from_utf8_lossy(&out.stdout);
        let me = std::process::id();
        let mut by_pid: BTreeMap<u32, FileLockEntry> = BTreeMap::new();
        let mut cur_pid = 0u32;
        let mut cur_cmd = String::new();

        for line in text.lines() {
            if let Some(rest) = line.strip_prefix('p') {
                cur_pid = rest.parse().unwrap_or(0);
                cur_cmd.clear();
            } else if let Some(rest) = line.strip_prefix('c') {
                cur_cmd = rest.to_owned();
            } else if let Some(rest) = line.strip_prefix('n') {
                if cur_pid != 0 {
                    by_pid.entry(cur_pid).or_insert_with(|| FileLockEntry {
                        pid: cur_pid,
                        name: if cur_cmd.is_empty() {
                            format!("PID {cur_pid}")
                        } else {
                            cur_cmd.clone()
                        },
                        detail: rest.to_owned(),
                        app_type: "Open handle".into(),
                        is_self: cur_pid == me,
                    });
                }
            }
        }

        Ok(FileLockReport {
            target: path.to_path_buf(),
            scanned_files: 1,
            locks: by_pid.into_values().collect(),
            note: None,
        })
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod platform {
    use super::FileLockReport;
    use std::path::Path;

    pub(super) fn find_file_locks(_path: &Path) -> Result<FileLockReport, String> {
        Err("File handle inspection is not supported on this platform.".into())
    }
}
