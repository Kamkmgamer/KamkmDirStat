//! The streamed `find` scan (port of `shellscan.go`).
//!
//! Listing directories over SFTP costs several network round trips per folder, which takes
//! hours for a whole disk on a distant server. Running find on the server lists everything
//! in one pass and streams the result back compressed. Each record carries the entry's depth
//! and name rather than its full path: find lists a folder before its contents, so the path
//! can be rebuilt here, and the listing is far smaller to download.

use super::tree::{Live, RemoteTree};
use super::util::{Header, Hook, read_header_default, shell_quote};
use super::{CancelToken, MAX_REPORTED_ERRORS, ProgressFn, RemoteProgress, SCAN_CANCELLED, ScanOptions, ScanResult};
use crate::backend::sshc::Session;
#[cfg(test)]
use std::collections::HashMap;
use std::collections::HashSet;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) const SCAN_HEADER_PREFIX: &str = "SSE1 ";
const PROGRESS_INTERVAL: Duration = Duration::from_millis(150);

/// The script sent on stdin to `sh -s`, so the user's login shell only has to parse
/// "sh -s". The first output line is `SSE1 <format> [entries]`, where entries is the file
/// system's used inode count when the scan covers a whole file system, for a progress
/// estimate. Records follow, NUL separated: `<type> <512-byte blocks> <depth> <name>`, or
/// `h <dev:inode> <blocks> <depth> <name>` for files with several hard links so they can
/// be counted once.
pub fn find_script(root: &str, one_file_system: bool) -> String {
    let (xdev, estimate) = if one_file_system {
        (
            " -xdev",
            "if [ \"$(stat -c %m -- \"$p\" 2>/dev/null)\" = \"$p\" ]; then n=$(df -Pi -- \"$p\" 2>/dev/null | awk 'NR==2{print $3}'); fi\n",
        )
    } else {
        ("", "")
    };
    let h = SCAN_HEADER_PREFIX;
    format!(
        "LC_ALL=C; export LC_ALL\n\
         p={root}\n\
         if [ ! -d \"$p\" ]; then echo '{h}notdir'; exit 0; fi\n\
         if ! find \"$p\" -maxdepth 0 -printf '' >/dev/null 2>&1; then echo '{h}nofind'; exit 0; fi\n\
         n=\n{estimate}\
         scan() {{ find -H \"$p\"{xdev} \\( -type f -links +1 -printf 'h %D:%i %b %d %f\\0' \\) -o -printf '%y %b %d %f\\0'; }}\n\
         if command -v zstd >/dev/null 2>&1; then echo \"{h}zstd $n\"; scan | zstd -3 -q -c\n\
         elif command -v gzip >/dev/null 2>&1; then echo \"{h}gzip $n\"; scan | gzip -3\n\
         else echo \"{h}plain $n\"; scan; fi\n",
        root = shell_quote(root),
    )
}

/// One record of the listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FindRecord {
    pub kind: u8,
    pub blocks: i64,
    pub depth: usize,
    pub inode: (u64, u64),
    pub name: String,
}

fn cut_field(b: &[u8]) -> Option<(&[u8], &[u8])> {
    let i = b.iter().position(|&c| c == b' ')?;
    if i == 0 {
        return None;
    }
    Some((&b[..i], &b[i + 1..]))
}

fn parse_u64(b: &[u8]) -> Option<u64> {
    if b.is_empty() {
        return None;
    }
    let mut v = 0u64;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((c - b'0') as u64)?;
    }
    Some(v)
}

fn parse_dev_ino(b: &[u8]) -> Option<(u64, u64)> {
    let i = b.iter().position(|&c| c == b':')?;
    Some((parse_u64(&b[..i])?, parse_u64(&b[i + 1..])?))
}

fn parse_int(b: &[u8]) -> Option<i64> {
    std::str::from_utf8(b).ok()?.parse::<i64>().ok()
}

/// Parses one record without its NUL. Names that are not UTF-8 are kept lossily.
pub(crate) fn parse_find_record(b: &[u8]) -> Option<FindRecord> {
    if b.len() < 3 || b[1] != b' ' {
        return None;
    }
    let kind = b[0];
    let mut rest = &b[2..];
    let mut inode = (0u64, 0u64);
    if kind == b'h' {
        let (field, r) = cut_field(rest)?;
        inode = parse_dev_ino(field)?;
        rest = r;
    }
    let (field, r) = cut_field(rest)?;
    let blocks = parse_int(field).filter(|&v| v >= 0)?;
    let (field, r) = cut_field(r)?;
    let depth = parse_int(field).filter(|&v| v >= 0)?;
    if r.is_empty() || depth > i32::MAX as i64 {
        return None;
    }
    Some(FindRecord { kind, blocks, depth: depth as usize, inode, name: String::from_utf8_lossy(r).into_owned() })
}

pub(crate) fn split_rel(rel: &str) -> (&str, &str) {
    match rel.rfind('/') {
        Some(i) => (&rel[..i], &rel[i + 1..]),
        None => ("", rel),
    }
}

pub(crate) fn join_rel(dir: &str, name: &str) -> String {
    if dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") }
}

pub(crate) fn join_remote(root: &str, rel: &str) -> String {
    if rel.is_empty() {
        root.to_string()
    } else if root == "/" {
        format!("/{rel}")
    } else {
        format!("{root}/{rel}")
    }
}

pub(crate) fn relative_to<'a>(root: &str, p: &'a str) -> Option<&'a str> {
    if p == root {
        return Some("");
    }
    let prefix = if root == "/" { "/".to_string() } else { format!("{root}/") };
    p.strip_prefix(prefix.as_str())
}

/// Rebuilds the tree from records: find lists a folder before its contents, so an entry at
/// depth d belongs to the most recent folder at depth d-1.
pub(crate) struct FindBuilder {
    stack: Vec<usize>,
    seen: HashSet<(u64, u64)>,
    pub progress: RemoteProgress,
    last_node: usize,
    pub bad: usize,
    #[cfg(test)]
    test_rels: Vec<String>,
    #[cfg(test)]
    test_dirs: HashMap<String, usize>,
}

impl FindBuilder {
    pub(crate) fn new() -> FindBuilder {
        #[cfg(test)]
        let mut test_dirs = HashMap::new();
        #[cfg(test)]
        test_dirs.insert(String::new(), 0);
        FindBuilder {
            stack: vec![0],
            seen: HashSet::new(),
            progress: RemoteProgress { mode: "shell".into(), ..Default::default() },
            last_node: 0,
            bad: 0,
            #[cfg(test)]
            test_rels: vec![String::new()],
            #[cfg(test)]
            test_dirs,
        }
    }

    /// Applies one batch of records, deferring and coalescing ancestor size/file propagation
    /// across consecutive entries that share the same parent.
    pub(crate) fn apply_batch(&mut self, t: &mut Live, batch: &mut Vec<FindRecord>) {
        let mut pending_parent: Option<usize> = None;
        let mut pending_size: u64 = 0;
        let mut pending_files: usize = 0;
        for r in batch.drain(..) {
            self.progress.entries += 1;
            let bytes = r.blocks.saturating_mul(512);
            if r.depth == 0 {
                if r.kind == b'd' {
                    t.add_own_size(0, bytes as u64);
                    self.progress.bytes += bytes;
                }
                continue;
            }
            if r.depth > self.stack.len() || r.name.contains('/') {
                self.bad += 1;
                continue;
            }
            let parent = self.stack[r.depth - 1];
            self.stack.truncate(r.depth);
            #[cfg(test)]
            let parent_rel = {
                let pr = self.test_rels[r.depth - 1].clone();
                self.test_rels.truncate(r.depth);
                pr
            };
            match r.kind {
                b'd' => {
                    #[cfg(test)]
                    let rel = join_rel(&parent_rel, &r.name);
                    let n = t.add_child_deferred(parent, r.name, true, 0);
                    t.add_own_size_deferred(n, bytes as u64);
                    if pending_parent == Some(parent) {
                        pending_size = pending_size.saturating_add(bytes as u64);
                    } else {
                        if let Some(p) = pending_parent {
                            t.propagate_delta(p, pending_size, pending_files);
                        }
                        pending_parent = Some(parent);
                        pending_size = bytes as u64;
                        pending_files = 0;
                    }
                    self.stack.push(n);
                    #[cfg(test)]
                    {
                        self.test_rels.push(rel.clone());
                        self.test_dirs.insert(rel, n);
                    }
                    self.progress.directories += 1;
                    self.progress.bytes += bytes;
                    self.last_node = n;
                }
                b'l' => continue, // symlinks are not followed or counted
                _ => {
                    let mut size = bytes;
                    if r.kind == b'h' && !self.seen.insert(r.inode) {
                        size = 0;
                    }
                    let n = t.add_child_deferred(parent, r.name, false, size as u64);
                    if pending_parent == Some(parent) {
                        pending_size = pending_size.saturating_add(size as u64);
                        pending_files += 1;
                    } else {
                        if let Some(p) = pending_parent {
                            t.propagate_delta(p, pending_size, pending_files);
                        }
                        pending_parent = Some(parent);
                        pending_size = size as u64;
                        pending_files = 1;
                    }
                    self.progress.files += 1;
                    self.progress.bytes += size;
                    self.last_node = n;
                }
            }
        }
        if let Some(p) = pending_parent {
            t.propagate_delta(p, pending_size, pending_files);
        }
    }

    pub(crate) fn apply(&mut self, t: &mut Live, r: FindRecord) {
        let mut one = vec![r];
        self.apply_batch(t, &mut one);
    }

    /// The deepest scanned folder at or above `rel` (test helper).
    #[cfg(test)]
    pub(crate) fn nearest(&self, rel: &str) -> usize {
        let mut rel = rel;
        loop {
            if let Some(&n) = self.test_dirs.get(rel) {
                return n;
            }
            if rel.is_empty() {
                return 0;
            }
            rel = split_rel(rel).0;
        }
    }
}

/// Adds records to the tree in batches. It never holds the tree lock while waiting for the
/// network, so the window can show partial results during the scan.
pub(crate) fn consume_find_stream<R: Read>(
    src: R,
    b: &mut FindBuilder,
    tree: &RemoteTree,
    report: Option<ProgressFn>,
    cancel: &CancelToken,
) -> Result<(), String> {
    let mut r = BufReader::with_capacity(256 << 10, src);
    let mut batch: Vec<FindRecord> = Vec::with_capacity(4096);
    let mut line = Vec::with_capacity(256);
    let mut last_report: Option<Instant> = None;
    let mut reported_entries: u64 = 0;
    let mut flush = |batch: &mut Vec<FindRecord>, b: &mut FindBuilder, force_report: bool| -> bool {
        let has_records = !batch.is_empty();
        let should_report = report.is_some()
            && ((force_report && (has_records || b.progress.entries != reported_entries || last_report.is_none()))
                || (has_records && last_report.is_none_or(|t| t.elapsed() >= PROGRESS_INTERVAL)));
        if !has_records && !should_report {
            return true;
        }
        let current_path = tree.with_live(|t| {
            if has_records {
                b.apply_batch(t, batch);
            }
            if should_report {
                Some(t.node_path(b.last_node))
            } else {
                None
            }
        });
        batch.clear();
        let Some(current_path) = current_path else {
            return false; // the results were closed
        };
        if let (Some(report), Some(cur)) = (report, current_path) {
            let mut p = b.progress.clone();
            p.current_path = cur;
            report(&p);
            last_report = Some(Instant::now());
            reported_entries = b.progress.entries;
        }
        true
    };
    loop {
        line.clear();
        let read = r.read_until(0, &mut line);
        let (eof, err) = match read {
            Ok(0) => (true, None),
            Ok(_) if line.last() == Some(&0) => (false, None),
            Ok(_) => (true, None), // a last record without its NUL is incomplete
            Err(e) => (true, Some(e)),
        };
        if !eof {
            line.pop();
            match parse_find_record(&line) {
                Some(rec) => batch.push(rec),
                None => b.bad += 1,
            }
        }
        if batch.len() >= 4096 || r.buffer().is_empty() || eof {
            if !flush(&mut batch, b, eof) || cancel.is_cancelled() {
                return Err(SCAN_CANCELLED.into());
            }
        }
        if let Some(e) = err {
            return Err(e.to_string());
        }
        if eof {
            return Ok(());
        }
    }
}

/// Extracts the path from "find: '/some/path': Permission denied".
pub(crate) fn find_error_path(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("find: '")?;
    let i = rest.rfind("': ")?;
    Some(&rest[..i])
}

#[derive(Debug, Default)]
pub(crate) struct FindErrors {
    pub lines: Vec<String>,
    pub paths: Vec<String>,
    pub count: usize,
}

/// Picks find's complaints out of its stderr. Login scripts sometimes print to stderr; that
/// is not a scan problem.
pub(crate) fn collect_find_errors(stderr: &str) -> FindErrors {
    let mut e = FindErrors::default();
    for line in stderr.lines() {
        let line = line.trim();
        if !line.starts_with("find:") {
            continue;
        }
        e.count += 1;
        if e.lines.len() < MAX_REPORTED_ERRORS {
            e.lines.push(line.to_string());
        }
        if let Some(p) = find_error_path(line) {
            if e.paths.len() < 100_000 {
                e.paths.push(p.to_string());
            }
        }
    }
    e
}

/// Decodes a stream of zstd frames using native libzstd.
pub(crate) struct ZstdStream<R: BufRead> {
    dec: io::Result<zstd::stream::read::Decoder<'static, R>>,
}

impl<R: BufRead> ZstdStream<R> {
    pub(crate) fn new(src: R) -> Self {
        ZstdStream { dec: zstd::stream::read::Decoder::with_buffer(src) }
    }
}

impl<R: BufRead> Read for ZstdStream<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &mut self.dec {
            Ok(d) => d.read(buf),
            Err(e) => Err(io::Error::new(e.kind(), e.to_string())),
        }
    }
}

/// Runs the find script. Returns handled=false, with nothing added to the tree, when the
/// server cannot run it (SFTP-only accounts, restricted shells, find without -printf); the
/// caller then falls back to SFTP.
pub(crate) fn shell_scan(
    session: &Session,
    opts: &ScanOptions,
    tree: &RemoteTree,
    result: &mut ScanResult,
    report: Option<ProgressFn>,
    cancel: &CancelToken,
) -> (bool, Result<(), String>) {
    let Ok(mut ch) = session.exec("sh -s") else {
        return (false, Ok(()));
    };
    let script = find_script(tree.root_path(), opts.skip_virtual);
    if let Some(mut stdin) = ch.take_stdin() {
        // The script is small; write it on a thread so a server that never reads cannot
        // stall the scan before the header timeout applies.
        std::thread::spawn(move || {
            let _ = stdin.write_all(script.as_bytes());
            stdin.close();
        });
    }
    let Some(stdout) = ch.take_stdout() else {
        return (false, Ok(()));
    };
    let canceller = ch.canceller();
    let abort: Arc<dyn Fn() + Send + Sync> = {
        let c = canceller.clone();
        Arc::new(move || c.cancel())
    };
    let mut out = BufReader::with_capacity(256 << 10, stdout);
    let line = match read_header_default(&mut out, SCAN_HEADER_PREFIX, abort.clone(), cancel) {
        Header::Cancelled => return (true, Err(SCAN_CANCELLED.into())),
        Header::Timeout => return (false, Ok(())),
        Header::Line(l) => l,
    };
    let (mode, estimate) = line.split_once(' ').unwrap_or((line.as_str(), ""));
    let body: Box<dyn Read> = match mode {
        "zstd" => Box::new(ZstdStream::new(out)),
        "gzip" => Box::new(flate2::bufread::MultiGzDecoder::new(out)),
        "plain" => Box::new(out),
        "notdir" => return (true, Err("The remote path must be a directory.".into())),
        _ => return (false, Ok(())),
    };
    result.mode = "shell".into();
    let mut b = FindBuilder::new();
    if let Ok(n) = estimate.trim().parse::<u64>() {
        b.progress.expected = n;
    }
    let hook = Hook::new(cancel, move || abort());
    let err = consume_find_stream(body, &mut b, tree, report, cancel);
    drop(hook);
    result.files = b.progress.files;
    if let Err(e) = err {
        if cancel.is_cancelled() || e == SCAN_CANCELLED {
            canceller.cancel();
            return (true, Err(SCAN_CANCELLED.into()));
        }
        canceller.cancel();
        return (true, Err(format!("reading scan results: {e}")));
    }
    // A partial listing still exits non-zero; its problems are reported on stderr instead.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        ch.wait();
        let _ = tx.send(ch.stderr());
    });
    let stderr = match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(s) => s,
        Err(_) => {
            canceller.cancel();
            rx.recv_timeout(Duration::from_secs(5)).unwrap_or_default()
        }
    };
    let problems = collect_find_errors(&stderr);
    result.errors = problems.lines;
    result.error_count = problems.count;
    if b.bad > 0 {
        result.error_count += 1;
        result.errors.push(format!("{} unreadable entries in the server's listing", b.bad));
    }
    if !problems.paths.is_empty() {
        let root = tree.root_path().to_string();
        tree.with_live(|t| {
            for p in &problems.paths {
                if let Some(rel) = relative_to(&root, p) {
                    let node = t.nearest(rel);
                    t.mark_incomplete(node);
                }
            }
        });
    }
    (true, Ok(()))
}
