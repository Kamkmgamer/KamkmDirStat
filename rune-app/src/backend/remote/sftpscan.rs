//! The SFTP walk (Go's `sftpScan`), the fallback for servers that do not allow shell
//! commands. It multiplexes concurrent directory listings over up to [`PARALLEL`] SFTP
//! channels using Tokio tasks so high-latency links stay saturated even on `MaxSessions 1`
//! servers.

use super::tree::RemoteTree;
use super::{CancelToken, ProgressFn, RemoteProgress, SCAN_CANCELLED, ScanOptions, ScanResult};
use crate::backend::sshc::{FileKind, RemoteEntry, Session, Sftp};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;

/// Maximum SFTP channels opened concurrently when the server allows multiple sessions.
const PARALLEL: usize = 4;
/// Concurrent `read_dir` requests multiplexed per channel when multiple channels are open.
const MULTIPLEX_MULTI: usize = 32;
/// Concurrent `read_dir` requests on a single channel when the server refuses extra channels.
const MULTIPLEX_SINGLE: usize = 64;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(150);

struct Job {
    node: usize,
    path: String,
    retried: bool,
}

struct Listing {
    job: Job,
    result: Result<Vec<RemoteEntry>, String>,
    slot: usize,
}

fn is_handle_limit_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("limit") || lower.contains("too many")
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
    let root_path = tree.root_path().to_string();
    let mut progress = RemoteProgress { mode: "sftp".into(), ..Default::default() };

    let outcome = crate::backend::sshc::rt().block_on(async {
        let mut channels = vec![first];
        let mut in_flight = vec![0usize];
        let mut can_open_more = true;
        let mut cap_per_channel = MULTIPLEX_MULTI;
        let mut pending: Vec<Job> = vec![Job {
            node: 0,
            path: root_path.clone(),
            retried: false,
        }];
        let mut join_set: JoinSet<Listing> = JoinSet::new();
        let mut active = 0usize;
        let mut cancel_tick = tokio::time::interval(Duration::from_millis(25));
        cancel_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_report: Option<Instant> = None;
        let mut progress_dirty = false;

        let res: Result<(), String> = (async {
            while !pending.is_empty() || active > 0 {
                if cancel.is_cancelled() {
                    return Err(SCAN_CANCELLED.to_string());
                }

                // Dispatch up to `cap_per_channel` concurrent directory reads per SFTP channel,
                // opening additional channels up to `PARALLEL` as demand grows.
                while !pending.is_empty() {
                    if cancel.is_cancelled() {
                        return Err(SCAN_CANCELLED.to_string());
                    }
                    if can_open_more && channels.len() < PARALLEL && active >= channels.len() {
                        let opened = tokio::select! {
                            r = session.sftp_async() => Some(r),
                            _ = async {
                                while !cancel.is_cancelled() {
                                    cancel_tick.tick().await;
                                }
                            } => None,
                        };
                        match opened {
                            None => return Err(SCAN_CANCELLED.to_string()),
                            Some(Ok(extra)) => {
                                channels.push(extra);
                                in_flight.push(0);
                            }
                            Some(Err(_)) => {
                                can_open_more = false;
                                if channels.len() == 1 {
                                    cap_per_channel = cap_per_channel.max(MULTIPLEX_SINGLE);
                                }
                            }
                        }
                    }
                    // Pick the least-loaded channel below `cap_per_channel`.
                    let Some((slot, _)) = in_flight
                        .iter()
                        .enumerate()
                        .filter(|&(_, &n)| n < cap_per_channel)
                        .min_by_key(|&(_, &n)| n)
                    else {
                        break;
                    };
                    // DFS (pop_back) bounds pending queue memory to tree depth instead of width.
                    let job = pending.pop().expect("pending job");
                    in_flight[slot] += 1;
                    active += 1;
                    let client = channels[slot].clone();
                    join_set.spawn(async move {
                        let result = client.read_dir_async(&job.path).await;
                        Listing { job, result, slot }
                    });
                }

                let first_item = loop {
                    if cancel.is_cancelled() {
                        return Err(SCAN_CANCELLED.to_string());
                    }
                    tokio::select! {
                        joined = join_set.join_next() => {
                            match joined {
                                Some(Ok(item)) => break item,
                                Some(Err(_)) | None => {
                                    return Err("The SFTP scan stopped unexpectedly.".to_string());
                                }
                            }
                        }
                        _ = cancel_tick.tick() => continue,
                    }
                };
                // Drain all completions already ready so they share one tree write lock.
                let mut ready = vec![first_item];
                while let Some(joined) = join_set.try_join_next() {
                    match joined {
                        Ok(item) => ready.push(item),
                        Err(_) => return Err("The SFTP scan stopped unexpectedly.".to_string()),
                    }
                }

                let mut to_apply = Vec::with_capacity(ready.len());
                for item in ready {
                    active -= 1;
                    in_flight[item.slot] = in_flight[item.slot].saturating_sub(1);
                    // Dynamically back off per-channel concurrency if a restrictive SFTP server
                    // enforces a tight open-handle limit, retrying the throttled directory once.
                    if let Err(ref err) = item.result
                        && !item.job.retried
                        && cap_per_channel > 1
                        && is_handle_limit_error(err)
                    {
                        cap_per_channel = (cap_per_channel / 2).max(1);
                        pending.push(Job {
                            node: item.job.node,
                            path: item.job.path,
                            retried: true,
                        });
                        continue;
                    }
                    to_apply.push(item);
                }

                if to_apply.is_empty() {
                    continue;
                }

                let live = tree.with_live(|t| {
                    for item in to_apply {
                        progress.directories += 1;
                        let parent = item.job.node;
                        let dir_path = item.job.path;
                        progress.current_path = dir_path.clone();
                        let entries = match item.result {
                            Ok(e) => e,
                            Err(err) => {
                                result.add_error(format!("{dir_path}: {err}"));
                                t.mark_incomplete(parent);
                                Vec::new()
                            }
                        };
                        let mut dir_size_delta = 0u64;
                        let mut dir_files_delta = 0usize;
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
                                let n = t.add_child_deferred(parent, name, true, 0);
                                pending.push(Job { node: n, path: p, retried: false });
                            } else {
                                t.add_child_deferred(parent, name, false, info.size);
                                dir_size_delta = dir_size_delta.saturating_add(info.size);
                                dir_files_delta += 1;
                                progress.files += 1;
                                progress.bytes = progress.bytes.saturating_add(info.size.min(i64::MAX as u64) as i64);
                            }
                        }
                        t.propagate_delta(parent, dir_size_delta, dir_files_delta);
                    }
                });
                if live.is_none() {
                    return Err(SCAN_CANCELLED.to_string());
                }
                progress_dirty = true;
                if let Some(report) = report
                    && last_report.is_none_or(|t| t.elapsed() >= PROGRESS_INTERVAL)
                {
                    report(&progress);
                    last_report = Some(Instant::now());
                    progress_dirty = false;
                }
            }
            if progress_dirty
                && let Some(report) = report
            {
                report(&progress);
            }
            if cancel.is_cancelled() {
                return Err(SCAN_CANCELLED.to_string());
            }
            Ok(())
        })
        .await;

        join_set.abort_all();
        // The first channel belongs to the caller; close only the extra ones opened here.
        for extra in channels.iter().skip(1) {
            extra.close_async().await;
        }
        res
    });

    result.files = progress.files;
    outcome
}
