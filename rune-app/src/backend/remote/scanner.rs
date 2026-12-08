//! The order of scan methods on a server (port of `scanner.go`'s `scanInto`).

use super::findscan::shell_scan;
use super::helper::helper_report_scan;
use super::report::remote_report_scan;
use super::sftpscan::sftp_scan;
use super::tree::RemoteTree;
use super::{CancelToken, ProgressFn, SCAN_CANCELLED, ScanOptions, ScanResult};
use crate::backend::sshc::{FileKind, Session};
use crate::backend::tree_store::posix_join;

/// Checks a remote path the way Go's `cleanRemotePath` does and cleans it (`path.Clean`).
/// Empty means "/".
pub fn clean_remote_path(p: &str) -> Result<String, String> {
    let p = p.trim();
    let p = if p.is_empty() { "/" } else { p };
    if !p.starts_with('/') {
        return Err("Enter an absolute remote path beginning with /.".into());
    }
    if p.contains(['\0', '\r', '\n']) {
        return Err("The remote path contains unsupported characters.".into());
    }
    Ok(posix_join(&[p.to_string()]))
}

/// Scans `tree.root_path()` on the server into `tree`, which the UI may read while it
/// runs. Methods are tried in Go's order: the native helper (with `server_report` and
/// `server_helper`), the Python report (with `server_report`), the streamed find script,
/// then the SFTP walk. On cancellation (`Err(SCAN_CANCELLED)`) or a lost connection the
/// tree keeps whatever was found. The session stays open; it may be shared.
///
/// A finished `shell`/`sftp` tree is still in memory; call [`RemoteTree::release_memory`]
/// to move it to a cache file (the [`super::RemoteMachine`] does).
pub fn scan_into(
    session: &Session,
    opts: &ScanOptions,
    tree: &RemoteTree,
    report: Option<ProgressFn>,
    cancel: &CancelToken,
) -> (ScanResult, Result<(), String>) {
    let mut result = ScanResult::default();
    let r = scan_steps(session, opts, tree, &mut result, report, cancel);
    tree.set_finished();
    let r = match r {
        Err(_) if cancel.is_cancelled() => Err(SCAN_CANCELLED.to_string()),
        other => other,
    };
    (result, r)
}

fn scan_steps(
    session: &Session,
    opts: &ScanOptions,
    tree: &RemoteTree,
    result: &mut ScanResult,
    report: Option<ProgressFn>,
    cancel: &CancelToken,
) -> Result<(), String> {
    if cancel.is_cancelled() {
        return Err(SCAN_CANCELLED.into());
    }
    // Open SFTP first: it gives clear errors for a bad path, and the channel is already held
    // if the server allows only one session and the shell scan is refused.
    let files = session.sftp();
    match &files {
        Ok(sftp) => {
            let info = sftp.stat(tree.root_path()).map_err(|e| {
                if cancel.is_cancelled() { SCAN_CANCELLED.to_string() } else { format!("open remote path: {e}") }
            })?;
            if info.kind != FileKind::Dir {
                return Err("The remote path must be a directory.".into());
            }
        }
        Err(_) if cancel.is_cancelled() => return Err(SCAN_CANCELLED.into()),
        Err(_) => {}
    }
    let close_sftp = |files: &Result<crate::backend::sshc::Sftp, String>| {
        if let Ok(s) = files {
            s.close();
        }
    };

    if opts.server_report && opts.server_helper {
        let (handled, r) = helper_report_scan(session, opts, tree, result, report, cancel);
        if handled {
            close_sftp(&files);
            return r;
        }
    }
    if opts.server_report {
        let (handled, r) = remote_report_scan(session, opts, tree, result, report, cancel);
        if handled {
            close_sftp(&files);
            return r;
        }
    }
    let (handled, r) = shell_scan(session, opts, tree, result, report, cancel);
    if handled || r.is_err() {
        close_sftp(&files);
        return r;
    }
    match files {
        Err(e) => Err(format!("The server allows neither the find command nor SFTP: {e}")),
        Ok(sftp) => {
            let keep = sftp.clone();
            let r = sftp_scan(session, sftp, opts, tree, result, report, cancel);
            keep.close();
            r
        }
    }
}
