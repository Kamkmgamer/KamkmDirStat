//! The SFTP walk (Go's `sftpScan`), the fallback for servers that do not allow shell
//! commands. It lists several folders at once over separate SFTP channels to hide some of
//! the network latency.

use super::tree::RemoteTree;
use super::{CancelToken, ProgressFn, RemoteProgress, SCAN_CANCELLED, ScanOptions, ScanResult};
use crate::backend::sshc::{FileKind, RemoteEntry, Session, Sftp};
use std::collections::VecDeque;
use std::sync::mpsc;
use std::time::Duration;

/// Folders listed at once, each over its own SFTP channel.
const PARALLEL: usize = 4;

struct Job {
    node: usize,
    path: String,
}

struct Listing {
    job: Job,
    result: Result<Vec<RemoteEntry>, String>,
    slot: usize,
}

/// One SFTP channel and the thread that lists folders over it.
struct Worker {
    sftp: Sftp,
    jobs: mpsc::Sender<Job>,
}

fn start_worker(sftp: Sftp, slot: usize, results: mpsc::Sender<Listing>) -> Worker {
    let (tx, rx) = mpsc::channel::<Job>();
    let client = sftp.clone();
    std::thread::Builder::new()
        .name("sftp-scan".into())
        .spawn(move || {
            while let Ok(job) = rx.recv() {
                let result = client.read_dir(&job.path);
                if results.send(Listing { job, result, slot }).is_err() {
                    return;
                }
            }
        })
        .expect("start an SFTP scan thread");
    Worker { sftp, jobs: tx }
}

pub(crate) fn sftp_scan(
    session: &Session,
    first: Sftp,
    opts: &ScanOptions,
    tree: &RemoteTree,
    result: &mut ScanResult,
    report: Option<ProgressFn>,
    cancel: &CancelToken,
) -> Result<(), String> {
    result.mode = "sftp".into();
    let (results_tx, results) = mpsc::channel::<Listing>();
    let mut workers = vec![start_worker(first, 0, results_tx.clone())];
    let mut free = vec![0usize];
    let mut can_open_more = true;
    let root_path = tree.root_path().to_string();
    let mut pending = VecDeque::from([Job { node: 0, path: root_path.clone() }]);
    let mut active = 0usize;
    let mut progress = RemoteProgress { mode: "sftp".into(), ..Default::default() };
    let outcome = (|| {
        while !pending.is_empty() || active > 0 {
            while !pending.is_empty() && active < PARALLEL {
                if free.is_empty() && can_open_more && workers.len() < PARALLEL {
                    match session.sftp() {
                        Ok(extra) => {
                            let slot = workers.len();
                            workers.push(start_worker(extra, slot, results_tx.clone()));
                            free.push(slot);
                        }
                        Err(_) => can_open_more = false,
                    }
                }
                let Some(slot) = free.pop() else { break };
                let job = pending.pop_front().expect("pending job");
                active += 1;
                if workers[slot].jobs.send(job).is_err() {
                    return Err("The SFTP scan stopped unexpectedly.".to_string());
                }
            }
            let item = loop {
                if cancel.is_cancelled() {
                    return Err(SCAN_CANCELLED.to_string());
                }
                match results.recv_timeout(Duration::from_millis(50)) {
                    Ok(item) => break item,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return Err("The SFTP scan stopped unexpectedly.".to_string());
                    }
                }
            };
            active -= 1;
            free.push(item.slot);
            progress.directories += 1;
            progress.current_path = item.job.path.clone();
            let parent = item.job.node;
            let dir_path = item.job.path;
            let live = tree.with_live(|t| {
                let entries = match item.result {
                    Ok(e) => e,
                    Err(err) => {
                        result.add_error(format!("{dir_path}: {err}"));
                        t.mark_incomplete(parent);
                        Vec::new()
                    }
                };
                for info in entries {
                    let name = info.name;
                    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) {
                        t.mark_incomplete(parent);
                        result.add_error(format!("Invalid remote entry in {dir_path}"));
                        continue;
                    }
                    if info.kind == FileKind::Symlink {
                        continue;
                    }
                    let p = super::findscan::join_remote(&dir_path, &name);
                    let is_dir = info.kind == FileKind::Dir;
                    if opts.skip_virtual
                        && root_path == "/"
                        && parent == 0
                        && is_dir
                        && matches!(name.as_str(), "proc" | "sys" | "dev")
                    {
                        result.skipped.push(p);
                        continue;
                    }
                    if is_dir {
                        let n = t.add_child(parent, name, true, 0);
                        pending.push_back(Job { node: n, path: p });
                    } else {
                        t.add_child(parent, name, false, info.size);
                        progress.files += 1;
                        progress.bytes = progress.bytes.saturating_add(info.size.min(i64::MAX as u64) as i64);
                    }
                }
            });
            if live.is_none() {
                return Err(SCAN_CANCELLED.to_string());
            }
            if let Some(report) = report {
                report(&progress);
            }
        }
        if cancel.is_cancelled() {
            return Err(SCAN_CANCELLED.to_string());
        }
        Ok(())
    })();
    result.files = progress.files;
    // The first channel belongs to the caller; close the extra ones. Their threads end
    // when their job queue closes, after any listing still running returns.
    for w in workers.iter().skip(1) {
        w.sftp.close();
    }
    outcome
}
