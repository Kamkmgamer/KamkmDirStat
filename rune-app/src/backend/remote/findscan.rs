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
use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::Arc;
use std::time::Duration;

pub(crate) const SCAN_HEADER_PREFIX: &str = "SSE1 ";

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
         if command -v zstd >/dev/null 2>&1; then echo \"{h}zstd $n\"; scan | zstd -9 -q -c\n\
         elif command -v gzip >/dev/null 2>&1; then echo \"{h}gzip $n\"; scan | gzip -6\n\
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
    pub inode: Vec<u8>,
    pub name: String,
}

fn cut_field(b: &[u8]) -> Option<(&[u8], &[u8])> {
    let i = b.iter().position(|&c| c == b' ')?;
    if i == 0 {
        return None;
    }
    Some((&b[..i], &b[i + 1..]))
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
    let mut inode = Vec::new();
    if kind == b'h' {
        let (field, r) = cut_field(rest)?;
        inode = field.to_vec();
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
    rels: Vec<String>,
    dirs: HashMap<String, usize>,
    seen: HashSet<Vec<u8>>,
    pub progress: RemoteProgress,
    last_dir: String,
    last_name: String,
    pub bad: usize,
}

impl FindBuilder {
    pub(crate) fn new() -> FindBuilder {
        let mut dirs = HashMap::new();
        dirs.insert(String::new(), 0);
        FindBuilder {
            stack: vec![0],
            rels: vec![String::new()],
            dirs,
            seen: HashSet::new(),
            progress: RemoteProgress { mode: "shell".into(), ..Default::default() },
            last_dir: String::new(),
            last_name: String::new(),
            bad: 0,
        }
    }

    pub(crate) fn apply(&mut self, t: &mut Live, r: FindRecord) {
        self.progress.entries += 1;
        let bytes = r.blocks.saturating_mul(512);
        if r.depth == 0 {
            if r.kind == b'd' {
                t.add_own_size(0, bytes as u64);
                self.progress.bytes += bytes;
            }
            return;
        }
        if r.depth > self.stack.len() || r.name.contains('/') {
            self.bad += 1;
            return;
        }
        let parent = self.stack[r.depth - 1];
        let parent_rel = self.rels[r.depth - 1].clone();
        self.stack.truncate(r.depth);
        self.rels.truncate(r.depth);
        match r.kind {
            b'd' => {
                let rel = join_rel(&parent_rel, &r.name);
                let n = t.add_child(parent, r.name.clone(), true, 0);
                t.add_own_size(n, bytes as u64);
                self.stack.push(n);
                self.rels.push(rel.clone());
                self.dirs.insert(rel, n);
                self.progress.directories += 1;
                self.progress.bytes += bytes;
            }
            b'l' => return, // symlinks are not followed or counted
            _ => {
                let mut size = bytes;
                if r.kind == b'h' && !self.seen.insert(r.inode.clone()) {
                    size = 0;
                }
                t.add_child(parent, r.name.clone(), false, size as u64);
                self.progress.files += 1;
                self.progress.bytes += size;
            }
        }
        self.last_dir = parent_rel;
        self.last_name = r.name;
    }

    /// The deepest scanned folder at or above `rel`.
    pub(crate) fn nearest(&self, rel: &str) -> usize {
        let mut rel = rel;
        loop {
            if let Some(&n) = self.dirs.get(rel) {
                return n;
            }
            if rel.is_empty() {
                return 0;
            }
            rel = split_rel(rel).0;
        }
    }

    fn current_path(&self, root: &str) -> String {
        join_remote(root, &join_rel(&self.last_dir, &self.last_name))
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
    let root = tree.root_path().to_string();
    let flush = |batch: &mut Vec<FindRecord>, b: &mut FindBuilder| -> bool {
        if batch.is_empty() {
            return true;
        }
        let live = tree.with_live(|t| {
            for rec in batch.drain(..) {
                b.apply(t, rec);
            }
        });
        batch.clear();
        if live.is_none() {
            return false; // the results were closed
        }
        if let Some(report) = report {
            let mut p = b.progress.clone();
            p.current_path = b.current_path(&root);
            report(&p);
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
            if !flush(&mut batch, b) || cancel.is_cancelled() {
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

/// Decodes a stream of zstd frames (pure Rust).
pub(crate) struct ZstdStream<R: BufRead> {
    src: R,
    dec: Option<ruzstd::decoding::FrameDecoder>,
}

impl<R: BufRead> ZstdStream<R> {
    pub(crate) fn new(src: R) -> Self {
        ZstdStream { src, dec: None }
    }
}

impl<R: BufRead> Read for ZstdStream<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let ZstdStream { src, dec } = self;
            if dec.is_none() {
                if src.fill_buf()?.is_empty() {
                    return Ok(0);
                }
                let mut d = FrameDecoder::new();
                d.init(&mut *src).map_err(io::Error::other)?;
                *dec = Some(d);
            }
            let d = dec.as_mut().expect("decoder");
            while d.can_collect() < buf.len() && !d.is_finished() {
                let want = buf.len() - d.can_collect();
                d.decode_blocks(&mut *src, BlockDecodingStrategy::UptoBytes(want)).map_err(io::Error::other)?;
            }
            let n = d.read(buf)?;
            if n == 0 && d.is_finished() {
                *dec = None;
                continue;
            }
            return Ok(n);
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
    let root = tree.root_path().to_string();
    tree.with_live(|t| {
        for p in &problems.paths {
            if let Some(rel) = relative_to(&root, p) {
                t.mark_incomplete(b.nearest(rel));
            }
        }
    });
    (true, Ok(()))
}
