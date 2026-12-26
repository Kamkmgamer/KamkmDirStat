//! Tests of the server scans. Ports of `tree_test.go`'s find parts, `scanner_test.go`,
//! `scanner_latency_linux_test.go` and `scanner_linux_test.go` (these run on every platform
//! against an in-process SSH server), the report protocol over recorded frames, and in
//! `tests/linux.rs` the Linux-only tests that run real `find`, Python and the helper.

pub(crate) mod server;
// They need GNU find and a Linux /proc, as Go's `*_linux_test.go` files do (macOS has BSD find,
// so the scan falls back to SFTP there).
#[cfg(target_os = "linux")]
mod linux;

use super::findscan::{FindBuilder, collect_find_errors, consume_find_stream, find_error_path, join_remote, relative_to};
use super::report::{ReportTransport, run_remote_report};
use super::*;
use crate::backend::dirview::View;
use crate::backend::monitor_proto::write_frame;
use crate::backend::search::{Hit, Query, QueryResult};
use crate::backend::sshc::Connection;
use crate::backend::tree_store::scan_view;
use serde_json::json;
use server::{Exec, Fixture, Opts, Reply};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) fn temp_dir(name: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let d = std::env::temp_dir().join(format!("kds-remote-{name}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

pub(crate) fn write_file(p: &Path, size: usize) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, vec![0u8; size]).unwrap();
}

fn find_stream(records: &[&str]) -> Vec<u8> {
    let mut s = records.join("\0").into_bytes();
    s.push(0);
    s
}

/// Runs a find listing through the builder into a fresh tree.
fn build_from_records(root: &str, data: &[u8]) -> (Arc<RemoteTree>, FindBuilder, Vec<RemoteProgress>) {
    let tree = RemoteTree::new(root);
    let mut b = FindBuilder::new();
    let reports = Mutex::new(Vec::new());
    let report = |p: &RemoteProgress| reports.lock().unwrap().push(p.clone());
    consume_find_stream(data, &mut b, &tree, Some(&report), &CancelToken::new()).unwrap();
    (tree, b, reports.into_inner().unwrap())
}

#[test]
fn find_stream_builds_tree() {
    let data = find_stream(&[
        "d 8 0 data",
        "d 8 1 logs",
        "f 16 2 app.log",
        "h 2049:77 8 2 linked",
        "l 0 2 current", // symlink: skipped
        "d 8 2 archive",
        "f 40 3 old.log",
        "h 2049:77 8 1 linked-again", // same inode: counted once
        "f 4 1 name with spaces",
        "f 2 1 line\nbreak",
        "f 1 3 orphan", // deeper than any open folder
        "garbage",
    ]);
    let (tree, b, reports) = build_from_records("/data", &data);
    let last = reports.last().expect("progress reported");
    assert_eq!((last.files, last.entries), (6, 11));
    const BLOCKS: i64 = 512;
    assert_eq!(tree.totals(), ((8 + 8 + 16 + 8 + 8 + 40 + 4 + 2) * BLOCKS, 6));
    let v = tree.view(0).unwrap();
    let logs = &v.entries[0];
    assert_eq!((logs.name.as_str(), logs.size), ("logs", (8 + 16 + 8 + 8 + 40) * BLOCKS));
    let lv = tree.view(logs.id).unwrap();
    assert_eq!(lv.items, 3);
    assert_eq!(lv.entries[0].name, "archive");
    let av = tree.view(lv.entries[0].id).unwrap();
    assert_eq!(av.entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["old.log"]);
    let names: Vec<&str> = v.entries.iter().map(|e| e.name.as_str()).collect();
    for want in ["name with spaces", "line\nbreak", "linked-again"] {
        assert!(names.contains(&want), "missing {want:?} in {names:?}");
    }
    assert_eq!(b.bad, 2);
    assert_eq!(last.current_path, "/data/line\nbreak");
}

#[test]
fn find_error_path_marks_incomplete() {
    let p = find_error_path("find: '/data/private/x': Permission denied").unwrap();
    assert_eq!(p, "/data/private/x");
    assert!(find_error_path("bash: warning: something").is_none());
    let (tree, b, _) = build_from_records("/data", &find_stream(&["d 0 0 data", "d 0 1 private", "f 2 1 other"]));
    let rel = relative_to("/data", p).unwrap();
    tree.with_live(|t| t.mark_incomplete(b.nearest(rel)));
    let v = tree.view(0).unwrap();
    assert!(v.incomplete);
    assert!(v.entries[1].incomplete && !v.entries[0].incomplete, "{v:?}");
    let e = collect_find_errors("Welcome!\nfind: '/data/private/x': Permission denied\nfind: something odd\n");
    assert_eq!((e.count, e.lines.len(), e.paths), (2, 2, vec!["/data/private/x".to_string()]));
}

#[test]
fn relative_paths() {
    for (root, p, rel) in [("/", "/var/log", "var/log"), ("/srv", "/srv", ""), ("/srv", "/srv/a b", "a b")] {
        assert_eq!(relative_to(root, p), Some(rel));
        assert_eq!(join_remote(root, rel), p);
    }
    assert_eq!(relative_to("/srv", "/srv2/x"), None, "a sibling with a shared prefix");
}

#[test]
fn shell_quote_and_find_script() {
    assert_eq!(util::shell_quote("/it's here"), r"'/it'\''s here'");
    let script = find_script("/a'b", true);
    assert!(script.contains(r"p='/a'\''b'") && script.contains(" -xdev "), "{script}");
    assert!(!find_script("/", false).contains("-xdev"));
    // The script is Go's, byte for byte.
    let want = "LC_ALL=C; export LC_ALL\np='/srv'\nif [ ! -d \"$p\" ]; then echo 'SSE1 notdir'; exit 0; fi\nif ! find \"$p\" -maxdepth 0 -printf '' >/dev/null 2>&1; then echo 'SSE1 nofind'; exit 0; fi\nn=\nscan() { find -H \"$p\" \\( -type f -links +1 -printf 'h %D:%i %b %d %f\\0' \\) -o -printf '%y %b %d %f\\0'; }\nif command -v zstd >/dev/null 2>&1; then echo \"SSE1 zstd $n\"; scan | zstd -3 -q -c\nelif command -v gzip >/dev/null 2>&1; then echo \"SSE1 gzip $n\"; scan | gzip -3\nelse echo \"SSE1 plain $n\"; scan; fi\n";
    assert_eq!(find_script("/srv", false), want);
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(6));
    z.write_all(data).unwrap();
    z.finish().unwrap()
}

fn zstd(data: &[u8]) -> Vec<u8> {
    ruzstd::encoding::compress_to_vec(data, ruzstd::encoding::CompressionLevel::Fastest)
}

#[test]
fn zstd_and_gzip_streams_decode() {
    let data: Vec<u8> = (0..300_000u32).flat_map(|i| format!("f {} 1 name{i}\0", i % 9).into_bytes()).collect();
    let (a, b) = data.split_at(120_000);
    let mut two = zstd(a);
    two.extend(zstd(b));
    let mut out = Vec::new();
    findscan::ZstdStream::new(std::io::BufReader::new(&two[..])).read_to_end(&mut out).unwrap();
    assert_eq!(out, data, "two zstd frames");
    let mut gz = gzip(a);
    gz.extend(gzip(b));
    out.clear();
    flate2::bufread::MultiGzDecoder::new(&gz[..]).read_to_end(&mut out).unwrap();
    assert_eq!(out, data, "two gzip members");
    out.clear();
    assert!(findscan::ZstdStream::new(&b"not zstd at all"[..]).read_to_end(&mut out).is_err());
}

#[test]
fn remote_paths_names_and_notes() {
    assert_eq!(clean_remote_path("").unwrap(), "/");
    assert_eq!(clean_remote_path(" /srv//a/../b/ ").unwrap(), "/srv/b");
    assert_eq!(clean_remote_path("srv").unwrap_err(), "Enter an absolute remote path beginning with /.");
    assert_eq!(clean_remote_path("/a\nb").unwrap_err(), "The remote path contains unsupported characters.");
    assert_eq!(local_file_name("a<b>:c?.mp4"), "a_b__c_.mp4");
    assert_eq!(local_file_name("trailing. . "), "trailing");
    assert_eq!(local_file_name("..."), "file");
    assert_eq!(mode_note("remote"), "on disk · aggregated on the server");
    let s = ScanStatus { files: 3, size: 2048, mode: "sftp".into(), skipped: vec!["/proc".into()], errors: vec!["a".into(), "b".into(), "c".into()], ..Default::default() };
    assert_eq!(s.footer(|n| n.to_string(), |b| format!("{b} B")), "3 files · 2048 B (file sizes, listed over SFTP) · Skipped /proc · a; b");
}

#[test]
fn helper_builds_and_commands() {
    let program = b"#!/bin/sh\necho helper\n";
    let build = helper::HelperBuild::new(gzip(program)).unwrap();
    use sha2::Digest;
    let want: String = sha2::Sha256::digest(program).iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(build.sum, want);
    assert!(helper::HelperBuild::new(b"nope".to_vec()).is_err());
    let _g = HELPER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    *helper::TEST_HELPERS.lock().unwrap() = Some(Box::new(|_| None));
    assert_eq!(helper::helper_command("/x", false), "printf 'SSE2 unavailable\\n'");
    let b2 = build.clone();
    *helper::TEST_HELPERS.lock().unwrap() = Some(Box::new(move |a| (a == "amd64").then(|| b2.clone())));
    let cmd = helper::helper_command("/it's", true);
    let sum16 = &build.sum[..16];
    assert!(cmd.contains(&format!("\"Linux x86_64\") a=amd64 h=helper-amd64-{sum16} ;; \"Linux amd64\") a=amd64 h=helper-amd64-{sum16} ;; ")), "{cmd}");
    assert!(!cmd.contains("aarch64"));
    assert!(cmd.contains(r#"exec "$p" report '/it'\''s' 1; fi; printf 'SSE2 needhelper %s\n' "$a""#), "{cmd}");
    *helper::TEST_HELPERS.lock().unwrap() = None;
}

/// Serializes tests that replace the embedded helpers.
pub(super) static HELPER_LOCK: Mutex<()> = Mutex::new(());

// ---------------------------------------------------------------------------------------
// The report protocol over recorded frames

pub(crate) fn frame(v: serde_json::Value) -> Vec<u8> {
    let mut b = Vec::new();
    write_frame(&mut b, &v).unwrap();
    b
}

/// A reader fed through a channel, ending when the transport is aborted.
struct PipeReader {
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    buf: Vec<u8>,
}

impl Read for PipeReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        while self.buf.is_empty() {
            match self.rx.recv() {
                Ok(b) => self.buf = b,
                Err(_) => return Ok(0),
            }
        }
        let n = out.len().min(self.buf.len());
        out[..n].copy_from_slice(&self.buf[..n]);
        self.buf.drain(..n);
        Ok(n)
    }
}

#[derive(Clone)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A transport whose output is `chunks` (more can be sent through the returned sender),
/// whose input is captured, and which ends when aborted.
fn fixture_transport(chunks: Vec<Vec<u8>>) -> (ReportTransport, Arc<Mutex<Option<std::sync::mpsc::Sender<Vec<u8>>>>>, Captured, Arc<AtomicUsize>) {
    let (tx, rx) = std::sync::mpsc::channel();
    for c in chunks {
        tx.send(c).unwrap();
    }
    let sender = Arc::new(Mutex::new(Some(tx)));
    let aborted = Arc::new(AtomicUsize::new(0));
    let input = Captured(Arc::new(Mutex::new(Vec::new())));
    let t = ReportTransport {
        reader: Box::new(PipeReader { rx, buf: Vec::new() }),
        writer: Box::new(input.clone()),
        abort: {
            let (s, a) = (sender.clone(), aborted.clone());
            Arc::new(move || {
                a.fetch_add(1, Ordering::SeqCst);
                s.lock().unwrap().take();
            })
        },
    };
    (t, sender, input, aborted)
}

/// A small scan tree and its views, as the server program would report them.
pub(crate) fn sample_tree() -> Arc<RemoteTree> {
    let (tree, _, _) = build_from_records(
        "/srv",
        &find_stream(&["d 0 0 srv", "d 0 1 media", "f 400 2 Holiday Clip.mp4", "f 6 2 cover.JPG", "f 10 1 notes.txt", "d 0 1 empty"]),
    );
    tree
}

fn view_json(t: &RemoteTree, id: usize) -> serde_json::Value {
    serde_json::to_value(t.view(id).unwrap()).unwrap()
}

#[test]
fn report_protocol_over_recorded_frames() {
    let local = sample_tree();
    let root = view_json(&local, 0);
    let media = view_json(&local, 1);
    let search = QueryResult {
        hits: vec![Hit { name: "Holiday Clip.mp4".into(), path: "/srv/media".into(), size: 204800, parent: 1, matched: vec![0, 1], ..Default::default() }],
        total: 1,
        total_size: 204800,
        sort: "match".into(),
        types: vec![crate::backend::search::TypeStat { ext: "mp4".into(), kind: "videos".into(), files: 1, size: 204800 }],
        ..Default::default()
    };
    let mut chunks = vec![b"Last login: today\nSSE2 gzip\n".to_vec()];
    chunks.push(frame(json!({"type": "progress", "progress": {"mode": "remote", "files": 1, "directories": 1, "entries": 3, "bytes": 512}})));
    // Go sends empty lists as null (the native helper).
    chunks.push(frame(json!({"type": "progress", "progress": {"mode": "remote"}, "errors": null})));
    chunks.push(frame(json!({"type": "done", "view": root, "progress": {"mode": "remote", "files": 3}, "errors": ["find: '/srv/x': Permission denied"], "errorCount": 1, "features": ["search"]})));
    chunks.push(frame(json!({"type": "view", "view": media})));
    chunks.push(frame(json!({"type": "error", "error": "That folder is not in the scan results."})));
    chunks.push(frame(json!({"type": "search", "search": search})));
    chunks.push(frame(json!({"type": "search", "search": search})));
    let (t, _sender, input, aborted) = fixture_transport(chunks);
    let tree = RemoteTree::new("/srv");
    let mut result = ScanResult::default();
    let progress = Mutex::new(Vec::new());
    let report = |p: &RemoteProgress| progress.lock().unwrap().push(p.clone());
    let (header, handled, r) = run_remote_report(t, None, &tree, &mut result, Some(&report), &CancelToken::new());
    r.unwrap();
    assert_eq!((header.as_str(), handled), ("gzip", true));
    assert_eq!((result.mode.as_str(), result.files, result.error_count), ("remote", 3, 1));
    let progress = progress.into_inner().unwrap();
    assert_eq!(progress.len(), 3);
    assert_eq!((progress[0].mode.as_str(), progress[0].entries, progress[2].files), ("remote", 3, 3));
    assert_eq!(tree.kind(), ResultsKind::Report);
    assert_eq!(tree.totals(), local.totals());
    assert_eq!(tree.view(0).unwrap(), local.view(0).unwrap());
    assert!(input.0.lock().unwrap().is_empty(), "the overview needs no request");

    assert_eq!(tree.view(1).unwrap(), local.view(1).unwrap());
    assert_eq!(tree.view(1).unwrap(), local.view(1).unwrap(), "cached");
    assert_eq!(tree.view(7).unwrap_err(), "That folder is not in the scan results.");
    assert_eq!(tree.path(1).unwrap(), "/srv/media");
    let it = tree.item(1, "Holiday Clip.mp4").unwrap();
    assert_eq!((it.path.as_str(), it.dir, it.size), ("/srv/media/Holiday Clip.mp4", false, 204800));
    let missing = tree.item(1, "not listed").unwrap();
    assert_eq!((missing.dir, missing.size), (false, 0), "a name past the listed entries is taken to be a file");
    let q = Query { text: "hol clip".into(), kind: "videos".into(), ..Default::default() };
    assert_eq!(tree.search(&q, None).unwrap(), search);
    assert_eq!(tree.types(0).unwrap(), search.types);
    let sent = String::from_utf8(input.0.lock().unwrap().clone()).unwrap();
    assert_eq!(
        sent,
        "{\"type\":\"view\",\"id\":1}\n{\"type\":\"view\",\"id\":7}\n{\"type\":\"search\",\"query\":{\"text\":\"hol clip\",\"kind\":\"videos\"}}\n{\"type\":\"search\",\"query\":{\"text\":\"\",\"limit\":1,\"types\":true}}\n"
    );
    assert_eq!(tree.remove(0, "notes.txt").unwrap_err(), DELETE_NOT_ALLOWED);
    let long = Query { text: "x".repeat(4000), ..Default::default() };
    assert_eq!(tree.search(&long, None).unwrap_err(), "The search is too long.");

    // Opening: only media, only after asking, never revealed.
    use crate::backend::open::{ConfirmKind, OpenAction};
    let s = tree.open(1, "Holiday Clip.mp4", OpenAction::Open, false).unwrap();
    assert_eq!((s.confirm, s.needs_download, s.path.as_str()), (Some(ConfirmKind::Download), false, "/srv/media/Holiday Clip.mp4"));
    assert!(tree.open(1, "Holiday Clip.mp4", OpenAction::Open, true).unwrap().needs_download);
    assert!(tree.open(0, "notes.txt", OpenAction::Open, true).unwrap_err().starts_with("Only pictures, videos and music"));
    assert!(tree.open(1, "cover.JPG", OpenAction::Reveal, false).unwrap_err().starts_with("Only files on this computer"));
    assert!(tree.open(0, "media", OpenAction::Open, true).unwrap_err().starts_with("Folders on a server"));
    assert_eq!(tree.open(0, "notes.txt", OpenAction::Path, false).unwrap().path, "/srv/notes.txt");

    // The connection drops; what was seen stays available.
    tree.report().unwrap().close();
    assert_eq!(aborted.load(Ordering::SeqCst), 1);
    assert!(tree.view(0).is_ok() && tree.view(1).is_ok());
    assert_eq!(tree.view(2).unwrap_err(), "The remote report connection closed. Run a new scan to open more folders.");
    assert_eq!(tree.search(&q, None).unwrap_err(), "The remote report connection closed. Run a new scan to search it.");
    tree.close();
    assert_eq!(tree.kind(), ResultsKind::Closed);
}

#[test]
fn report_headers_and_failures() {
    let tree = RemoteTree::new("/srv");
    let mut result = ScanResult::default();
    let cancel = CancelToken::new();
    for (out, header) in [("SSE2 unavailable\n", "unavailable"), ("motd\nSSE2 needhelper amd64\n", "needhelper amd64"), ("no header at all\n", "")] {
        let (t, _s, _i, aborted) = fixture_transport(vec![out.as_bytes().to_vec()]);
        _s.lock().unwrap().take(); // the output ends after these bytes
        let (h, handled, r) = run_remote_report(t, None, &tree, &mut result, None, &cancel);
        assert_eq!((h.as_str(), handled, r), (header, false, Ok(())));
        assert_eq!(aborted.load(Ordering::SeqCst), 1, "the channel is closed ({header})");
    }
    assert_eq!(tree.kind(), ResultsKind::Live, "nothing published");

    let cases: [(serde_json::Value, &str); 3] = [
        (json!({"type": "error", "error": "The remote path must be a directory."}), "The remote path must be a directory."),
        (json!({"type": "done", "view": {"id": 3, "trail": [{"id": 0, "name": "/"}], "size": 0, "files": 0, "items": 0, "entries": [], "map": null}}), "The remote machine returned an invalid overview."),
        (json!({"type": "what"}), "The remote machine returned an invalid report message."),
    ];
    for (msg, want) in cases {
        let (t, s, _i, _a) = fixture_transport(vec![b"SSE2 gzip\n".to_vec(), frame(msg)]);
        s.lock().unwrap().take();
        let (_, handled, r) = run_remote_report(t, None, &tree, &mut result, None, &cancel);
        assert_eq!((handled, r.unwrap_err().as_str()), (true, want));
    }
    let (t, s, _i, _a) = fixture_transport(vec![b"SSE2 gzip\n".to_vec(), vec![0, 0, 0, 9, 1, 2]]);
    s.lock().unwrap().take();
    let (_, _, r) = run_remote_report(t, None, &tree, &mut result, None, &cancel);
    assert_eq!(r.unwrap_err(), "reading completed remote report: unexpected EOF");
    assert_eq!(tree.kind(), ResultsKind::Live);
}

#[test]
fn report_header_timeout_and_cancellation() {
    let tree = RemoteTree::new("/srv");
    let mut result = ScanResult::default();
    util::TEST_HEADER_TIMEOUT.with(|t| t.set(Some(Duration::from_millis(200))));
    let (t, _keep_open, _i, aborted) = fixture_transport(vec![b"banner\n".to_vec()]);
    let started = Instant::now();
    let (_, handled, r) = run_remote_report(t, None, &tree, &mut result, None, &CancelToken::new());
    util::TEST_HEADER_TIMEOUT.with(|t| t.set(None));
    assert_eq!((handled, r), (false, Ok(())), "a silent program is not a report");
    assert!(aborted.load(Ordering::SeqCst) >= 1 && started.elapsed() < Duration::from_secs(5));

    // Cancelled while the scan runs on the server: nothing is published.
    let (t, _keep_open, _i, aborted) = fixture_transport(vec![b"SSE2 gzip\n".to_vec(), frame(json!({"type": "progress", "progress": {"mode": "remote"}}))]);
    let cancel = CancelToken::new();
    let c2 = cancel.clone();
    let report = move |p: &RemoteProgress| {
        if p.mode == "remote" {
            c2.cancel();
        }
    };
    let started = Instant::now();
    let (_, handled, r) = run_remote_report(t, None, &tree, &mut result, Some(&report), &cancel);
    assert_eq!((handled, r.unwrap_err().as_str()), (true, SCAN_CANCELLED));
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(aborted.load(Ordering::SeqCst) >= 1);
    assert_eq!(tree.kind(), ResultsKind::Live);
    assert!(tree.report().is_none());
}

#[test]
fn live_tree_moves_to_a_cache_file() {
    let tree = sample_tree();
    let before = tree.view(1).unwrap();
    assert_eq!(tree.search(&Query::default(), None).unwrap_err(), "Search is available when the scan finishes.");
    // Once the scan has ended, searching moves the tree to its cache file first.
    tree.set_finished();
    assert!(tree.search(&Query::default(), None).is_ok());
    assert_eq!(tree.kind(), ResultsKind::Store);
    assert!(tree.release_memory().unwrap());
    assert_eq!(tree.view(1).unwrap(), before, "folder ids and views survive the move");
    let r = tree.search(&Query { text: "clip".into(), ..Default::default() }, None).unwrap();
    assert_eq!(r.hits.len(), 1);
    assert_eq!(r.hits[0].path, "/srv/media");
    assert_eq!(tree.item(1, "cover.JPG").unwrap().path, "/srv/media/cover.JPG");
    assert!(tree.types(0).unwrap().iter().any(|t| t.ext == "mp4"));
    assert!(tree.open(1, "cover.JPG", crate::backend::open::OpenAction::Open, true).unwrap_err().starts_with("This scan did not keep its connection"));
    tree.close();
}

// ---------------------------------------------------------------------------------------
// Scans over SSH (every platform)

fn scan(server: &server::TestServer, opts: &ScanOptions) -> (ScanResult, Result<(), String>, Arc<RemoteTree>) {
    let session = server.session();
    let root = clean_remote_path(&opts.path).unwrap();
    let tree = RemoteTree::new(&root);
    let (r, e) = scan_into(&session, opts, &tree, None, &CancelToken::new());
    (r, e, tree)
}

fn opts(path: &str) -> ScanOptions {
    ScanOptions { path: path.into(), ..Default::default() }
}

#[test]
fn sftp_scan() {
    let root = temp_dir("sftp");
    std::fs::create_dir(root.join("folder")).unwrap();
    std::fs::write(root.join("folder").join("data"), b"1234567").unwrap();
    std::fs::write(root.join("other"), b"123").unwrap();
    let server = server::start(Opts { root: Some(root.clone()), ..Default::default() });
    let (r, e, tree) = scan(&server, &opts("/"));
    e.unwrap();
    assert_eq!((r.mode.as_str(), r.files, r.errors.len()), ("sftp", 2, 0));
    assert_eq!(tree.totals(), (10, 2));
    let v = tree.view(0).unwrap();
    assert_eq!(v.entries.len(), 2);
    assert_eq!((v.entries[0].name.as_str(), v.entries[0].size), ("folder", 7));
    let (_, e, _) = scan(&server, &opts("/other"));
    assert_eq!(e.unwrap_err(), "The remote path must be a directory.");
    let (_, e, _) = scan(&server, &opts("/missing"));
    assert!(e.unwrap_err().starts_with("open remote path: "));
    let _ = std::fs::remove_dir_all(root);
}

fn latency_fixture(count: usize, delay: Duration, max_channels: usize) -> (server::TestServer, PathBuf) {
    let root = temp_dir("latency");
    for i in 0..count {
        let p = root.join(format!("d{i:02}"));
        std::fs::create_dir(&p).unwrap();
        std::fs::write(p.join("file"), b"x").unwrap();
    }
    (server::start(Opts { root: Some(root.clone()), list_delay: delay, max_channels, ..Default::default() }), root)
}

#[test]
fn scan_handles_latency_across_directories() {
    let (server, root) = latency_fixture(24, Duration::from_millis(50), 0);
    // Timed from an open session: the key exchange of a debug build is slow under load.
    let session = server.session();
    // A scan takes about 450ms alone; key exchanges of tests running in parallel can
    // take the CPU it needs, so the Go limit only has to be met by one of three tries.
    let mut times = Vec::new();
    for _ in 0..3 {
        let tree = RemoteTree::new("/");
        let started = Instant::now();
        let (r, e) = scan_into(&session, &opts("/"), &tree, None, &CancelToken::new());
        let elapsed = started.elapsed();
        e.unwrap();
        assert_eq!((r.files, tree.totals().0), (24, 24));
        times.push(elapsed);
        if elapsed < Duration::from_millis(900) {
            break;
        }
    }
    let best = *times.iter().min().unwrap();
    assert!(best < Duration::from_millis(900), "scan took {times:?} for 24 small directories with 50ms latency");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn cancel_slow_scan() {
    let (server, root) = latency_fixture(24, Duration::from_millis(250), 0);
    let session = server.session();
    let tree = RemoteTree::new("/");
    let cancel = CancelToken::new();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let (c2, t2) = (cancel.clone(), tree.clone());
    let worker = std::thread::spawn(move || {
        let report = move |p: &RemoteProgress| {
            let _ = tx.try_send(p.clone());
        };
        scan_into(&session, &opts("/"), &t2, Some(&report), &c2).1
    });
    let p = rx.recv_timeout(Duration::from_secs(3)).expect("scan did not report progress");
    assert!(p.directories >= 1);
    let stopped = Instant::now();
    cancel.cancel();
    assert_eq!(worker.join().unwrap().unwrap_err(), SCAN_CANCELLED);
    assert!(stopped.elapsed() < Duration::from_secs(1), "scan did not stop after cancellation");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn skip_virtual_directories_at_root() {
    let (server, root) = latency_fixture(1, Duration::ZERO, 0);
    for name in ["proc", "sys", "dev"] {
        write_file(&root.join(name).join("file"), 1);
    }
    let (r, e, _) = scan(&server, &ScanOptions { skip_virtual: true, ..opts("/") });
    e.unwrap();
    assert_eq!((r.files, r.skipped.len()), (1, 3), "{r:?}");
    let (r, e, _) = scan(&server, &opts("/"));
    e.unwrap();
    assert_eq!((r.files, r.skipped.len()), (4, 0));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn scan_works_with_one_sftp_channel() {
    let (server, root) = latency_fixture(5, Duration::ZERO, 1);
    let (r, e, tree) = scan(&server, &opts("/"));
    e.unwrap();
    assert_eq!((r.mode.as_str(), r.files, tree.totals().0), ("sftp", 5, 5));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn cancellation_on_last_directory() {
    let (server, root) = latency_fixture(1, Duration::ZERO, 0);
    let session = server.session();
    let tree = RemoteTree::new("/");
    let cancel = CancelToken::new();
    let c2 = cancel.clone();
    let report = move |p: &RemoteProgress| {
        if p.files == 1 {
            c2.cancel();
        }
    };
    let (_, e) = scan_into(&session, &opts("/"), &tree, Some(&report), &cancel);
    assert_eq!(e.unwrap_err(), SCAN_CANCELLED, "cancellation even when the last directory finishes");
    let _ = std::fs::remove_dir_all(root);
}

/// A server whose find script and report programs answer with canned output.
pub(crate) fn fixture_server(root: Option<PathBuf>, f: impl Fn(&str) -> Option<Reply> + Send + Sync + 'static) -> server::TestServer {
    let f: Fixture = Arc::new(f);
    server::start(Opts { root, exec: Exec::Fixture(f), ..Default::default() })
}

const LISTING: &[&str] = &["d 8 0 srv", "d 8 1 big", "f 600 2 data.bin", "h 7:9 100 2 linked", "h 7:9 100 1 linked2", "d 8 1 locked", "f 2 1 small.txt", "l 0 1 link"];

#[test]
fn shell_scan_over_ssh_with_each_compression() {
    let listing = find_stream(LISTING);
    for (mode, body) in [("zstd", zstd(&listing)), ("gzip", gzip(&listing)), ("plain", listing.clone())] {
        let body = body.clone();
        let server = fixture_server(None, move |cmd| {
            if cmd != "sh -s" {
                return None;
            }
            let mut out = format!("Welcome to the server\nSSE1 {mode} 42\n").into_bytes();
            out.extend_from_slice(&body);
            Some(Reply { stdout: out, stderr: b"motd on stderr\nfind: '/srv/locked': Permission denied\n".to_vec(), code: 1, ..Default::default() })
        });
        let session = server.session();
        let tree = RemoteTree::new("/srv");
        let last = Mutex::new(RemoteProgress::default());
        let report = |p: &RemoteProgress| *last.lock().unwrap() = p.clone();
        let (r, e) = scan_into(&session, &ScanOptions { server_report: true, ..opts("/srv") }, &tree, Some(&report), &CancelToken::new());
        e.unwrap();
        assert_eq!((r.mode.as_str(), r.files, r.error_count), ("shell", 4, 1), "{mode}: {r:?}");
        assert_eq!(r.errors, ["find: '/srv/locked': Permission denied"]);
        let last = last.into_inner().unwrap();
        assert_eq!((last.expected, last.entries, last.mode.as_str()), (42, 8, "shell"));
        assert_eq!(tree.totals(), ((8 + 8 + 600 + 100 + 8 + 2) * 512, 4), "{mode}: du semantics, hard link once");
        let v = tree.view(0).unwrap();
        assert!(v.incomplete);
        assert_eq!(v.entries[0].name, "big");
        for e in &v.entries {
            assert_eq!(e.incomplete, e.name == "locked", "{e:?}");
            assert_ne!(e.name, "link", "symlinks are not counted");
        }
        assert!(tree.release_memory().unwrap());
        assert_eq!(tree.view(0).unwrap(), v);
    }
}

#[test]
fn shell_scan_falls_back_and_reports_notdir() {
    let root = temp_dir("fallback");
    write_file(&root.join("a").join("f"), 5);
    // A restricted shell: no find (nofind header), so the SFTP walk runs.
    let server = fixture_server(Some(root.clone()), |cmd| (cmd == "sh -s").then(|| Reply { stdout: b"SSE1 nofind\n".to_vec(), ..Default::default() }));
    let (r, e, tree) = scan(&server, &opts("/"));
    e.unwrap();
    assert_eq!((r.mode.as_str(), tree.totals()), ("sftp", (5, 1)));
    // No shell at all.
    let server = fixture_server(Some(root.clone()), |_| None);
    let (r, e, _) = scan(&server, &ScanOptions { server_report: true, server_helper: true, ..opts("/") });
    e.unwrap();
    assert_eq!(r.mode, "sftp");
    // No SFTP and no find.
    let server = fixture_server(None, |_| None);
    let (_, e, _) = scan(&server, &opts("/srv"));
    assert!(e.unwrap_err().starts_with("The server allows neither the find command nor SFTP: "));
    let server = fixture_server(None, |cmd| (cmd == "sh -s").then(|| Reply { stdout: b"SSE1 notdir\n".to_vec(), ..Default::default() }));
    let (_, e, _) = scan(&server, &opts("/srv"));
    assert_eq!(e.unwrap_err(), "The remote path must be a directory.");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn shell_scan_shows_progress_and_cancels() {
    // A find that prints two entries and then stalls, like a slow disk.
    let server = fixture_server(None, |cmd| {
        (cmd == "sh -s").then(|| Reply { stdout: b"SSE1 plain \nd 0 0 x\0f 8 1 first\0".to_vec(), hang: true, ..Default::default() })
    });
    let session = server.session();
    let tree = RemoteTree::new("/srv");
    let cancel = CancelToken::new();
    let (tx, rx) = std::sync::mpsc::sync_channel(10);
    let (c2, t2) = (cancel.clone(), tree.clone());
    let worker = std::thread::spawn(move || {
        let report = move |p: &RemoteProgress| {
            let _ = tx.try_send(p.clone());
        };
        scan_into(&session, &opts("/srv"), &t2, Some(&report), &c2).1
    });
    let p = rx.recv_timeout(Duration::from_secs(5)).expect("no progress while the server was still listing");
    assert_eq!((p.files, p.mode.as_str()), (1, "shell"));
    let v = tree.view(0).unwrap();
    assert_eq!((v.entries.len(), v.entries[0].size), (1, 4096), "partial view");
    let stopped = Instant::now();
    cancel.cancel();
    assert_eq!(worker.join().unwrap().unwrap_err(), SCAN_CANCELLED);
    assert!(stopped.elapsed() < Duration::from_secs(2));
}

/// The views and search of `local` served by an interactive fixture report program.
pub(crate) fn report_responder(local: Arc<RemoteTree>, search: QueryResult) -> Arc<dyn Fn(&str) -> Vec<u8> + Send + Sync> {
    Arc::new(move |line: &str| {
        let req: serde_json::Value = serde_json::from_str(line).unwrap();
        match req["type"].as_str() {
            Some("view") => match local.view(req["id"].as_u64().unwrap() as usize) {
                Ok(v) => frame(json!({"type": "view", "view": v})),
                Err(e) => frame(json!({"type": "error", "error": e})),
            },
            Some("search") => frame(json!({"type": "search", "search": search})),
            _ => frame(json!({"type": "error", "error": "?"})),
        }
    })
}

#[test]
fn machine_scans_with_server_report_and_downloads() {
    let root = temp_dir("machine");
    write_file(&root.join("srv").join("media").join("Holiday Clip.mp4"), 204_800);
    std::fs::write(root.join("srv").join("media").join("Holiday Clip.mp4"), (0..204_800u32).map(|i| (i % 251) as u8).collect::<Vec<u8>>()).unwrap();
    let local = sample_tree();
    let root_view: View = local.view(0).unwrap();
    let search = QueryResult { hits: vec![Hit { name: "Holiday Clip.mp4".into(), path: "/srv/media".into(), size: 204_800, parent: 1, ..Default::default() }], total: 1, total_size: 204_800, sort: "match".into(), ..Default::default() };
    let responder = report_responder(local.clone(), search.clone());
    let server = fixture_server(Some(root.clone()), move |cmd| {
        if cmd.starts_with("if command -v python3") {
            assert!(cmd.contains("'/srv' 1; else"), "path and one-file-system flag: {}", &cmd[cmd.len() - 80..]);
            let mut out = b"SSE2 gzip\n".to_vec();
            out.extend(frame(json!({"type": "progress", "progress": {"mode": "remote", "files": 2}})));
            out.extend(frame(json!({"type": "done", "view": root_view, "progress": {"mode": "remote", "files": 3}, "errors": [], "errorCount": 0, "features": ["search"]})));
            return Some(Reply { stdout: out, respond: Some(responder.clone()), ..Default::default() });
        }
        None // the helper is not embedded in tests: "SSE2 unavailable" comes from printf
    });
    let m = RemoteMachine::new(server.conn());
    m.start_scan(ScanOptions { path: "/srv".into(), skip_virtual: true, server_report: true, server_helper: false }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let s = m.status();
        if let ConnectPhase::HostKey(check) = &s.connection {
            assert_eq!(check.fingerprint, server.fingerprint);
            assert_eq!(s.scan.phase, ScanPhase::WaitingForHostKey);
            m.trust_host_key(false).unwrap();
        }
        if !s.scan.running {
            break;
        }
        assert!(Instant::now() < deadline, "scan did not finish: {s:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
    let s = m.status();
    assert_eq!(s.connection, ConnectPhase::Connected);
    assert_eq!((s.scan.phase, s.scan.mode.as_str(), s.scan.error.as_str()), (ScanPhase::Done, "remote", ""), "{s:?}");
    assert_eq!((s.scan.size, s.scan.files), local.totals());
    assert_eq!(s.scan.progress.files, 3);
    let tree = m.tree().unwrap();
    assert_eq!(tree.kind(), ResultsKind::Report);
    assert_eq!(tree.view(1).unwrap(), local.view(1).unwrap());
    let seq = m.start_search(Query { text: "clip".into(), ..Default::default() }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while m.search_status().seq != seq {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(m.search_status().result.unwrap(), search);

    // Copy the video to this computer.
    let status = tree.open(1, "Holiday Clip.mp4", crate::backend::open::OpenAction::Open, true).unwrap();
    assert!(status.needs_download);
    m.start_download(&status.path).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while m.download_status().running {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let d = m.download_status();
    assert_eq!((d.error.as_str(), d.done, d.total), ("", 204_800, 204_800), "{d:?}");
    let copy = d.local.unwrap();
    assert_eq!(copy.file_name().unwrap(), "Holiday Clip.mp4");
    assert_eq!(std::fs::read(&copy).unwrap(), std::fs::read(root.join("srv").join("media").join("Holiday Clip.mp4")).unwrap());
    let _ = std::fs::remove_dir_all(copy.parent().unwrap());
    // A cancelled copy leaves nothing behind.
    let cancel = AtomicBool::new(true);
    assert_eq!(tree.download(&status.path, &cancel, &AtomicU64::new(0), &AtomicU64::new(0)).unwrap_err(), crate::backend::sshc::CANCELLED);

    m.clear_results().unwrap();
    assert!(m.tree().is_none() && m.status().scan.cleared);
    assert_eq!(tree.kind(), ResultsKind::Closed);
    m.close();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn machine_cancels_and_rejects() {
    let server = fixture_server(None, |cmd| (cmd == "sh -s").then(|| Reply { stdout: b"SSE1 plain\nd 0 0 x\0".to_vec(), hang: true, ..Default::default() }));
    // Rejecting the key connects nothing.
    let m = RemoteMachine::new(Connection { host: "127.0.0.1".into(), port: server.port.to_string(), user: "fresh".into(), method: "password".into(), password: "test".into(), ..Default::default() });
    let check = sshc::host_key_status(&m.entered_for_tests()).unwrap();
    if check.trust == sshc::Trust::New {
        m.start_scan(opts("/srv")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !matches!(m.status().connection, ConnectPhase::HostKey(_)) {
            assert!(Instant::now() < deadline, "{:?}", m.status());
            std::thread::sleep(Duration::from_millis(10));
        }
        m.reject_host_key();
        let s = m.status();
        assert_eq!((s.connection, s.scan.phase, s.scan.error.as_str()), (ConnectPhase::Idle, ScanPhase::Failed, sshc::HOST_KEY_NOT_TRUSTED));
    }
    // A running scan stops on cancel and keeps what it found.
    sshc::trust_host_key(&check, false).unwrap();
    m.start_scan(opts("/srv")).unwrap();
    assert_eq!(m.start_scan(opts("/srv")).unwrap_err(), "A scan is already running.");
    let deadline = Instant::now() + Duration::from_secs(10);
    while m.status().scan.phase != ScanPhase::Scanning || m.status().scan.progress.entries == 0 {
        assert!(Instant::now() < deadline, "{:?}", m.status());
        std::thread::sleep(Duration::from_millis(10));
    }
    m.cancel_scan();
    let deadline = Instant::now() + Duration::from_secs(5);
    while m.status().scan.running {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let s = m.status().scan;
    assert_eq!((s.phase, s.cancelled, s.error.as_str()), (ScanPhase::Cancelled, true, SCAN_CANCELLED));
    assert!(m.tree().unwrap().incomplete());
    assert_eq!(m.start_search(Query { text: "x".repeat(1001), ..Default::default() }).unwrap_err(), "The search is too long.");
    m.close();
}

// ---------------------------------------------------------------------------------------
// Live server (opt in)

/// Scans a small folder on a real server with every method, browses and searches it, and
/// takes monitor samples. Opt in with
/// `SSE_LIVE_HOST=alias [SSE_LIVE_PATH=/home/user/kds-test] cargo test live_server -- --ignored`.
/// Only `~/.cache/kamkmdirstat` is written on the server (the helper, if this build embeds
/// one).
#[test]
#[ignore]
fn live_server() {
    live::run();
}

pub(crate) mod live {
    use super::super::*;
    use crate::backend::search::Query;
    use crate::backend::sshc::{self, Connection};
    use std::time::{Duration, Instant};

    pub fn run() {
        let Ok(host) = std::env::var("SSE_LIVE_HOST") else { return };
        let c = sshc::resolve(&Connection { host: host.clone(), ..Default::default() }).unwrap();
        let path = std::env::var("SSE_LIVE_PATH").unwrap_or_else(|_| format!("/home/{}/kds-test", c.user));
        let m = RemoteMachine::new(Connection { host: host.clone(), ..Default::default() });
        let mut modes = vec![("find", false, false), ("python", true, false)];
        if helper_available() {
            modes.push(("helper", true, true));
        }
        for (name, report, helper) in modes {
            let started = Instant::now();
            m.start_scan(ScanOptions { path: path.clone(), skip_virtual: true, server_report: report, server_helper: helper }).unwrap();
            loop {
                let s = m.status();
                if let ConnectPhase::HostKey(check) = &s.connection {
                    panic!("the live host's key is not trusted ({:?} {}); trust it in the app first", check.trust, check.fingerprint);
                }
                if !s.scan.running {
                    break;
                }
                assert!(started.elapsed() < Duration::from_secs(120), "{s:?}");
                std::thread::sleep(Duration::from_millis(50));
            }
            let s = m.status().scan;
            assert_eq!(s.error, "", "{name}: {s:?}");
            let tree = m.tree().unwrap();
            let v = tree.view(0).unwrap();
            println!(
                "live {name}: mode={} files={} size={} entries={} folders-in-root={} errors={} notes={:?} {:.2}s",
                s.mode,
                s.files,
                s.size,
                v.items,
                v.entries.iter().filter(|e| e.directory).count(),
                s.error_count,
                s.notes,
                s.seconds
            );
            if let Some(sub) = v.entries.iter().find(|e| e.directory) {
                let sv = tree.view(sub.id).unwrap();
                println!("live {name}: {} -> {} entries", tree.path(sub.id).unwrap(), sv.items);
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while m.status().scan.running && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            let r = tree.search(&Query { types: true, ..Default::default() }, None).unwrap();
            println!("live {name}: search total={} size={} types={}", r.total, r.total_size, r.types.len());
        }
        m.start_monitor();
        let started = Instant::now();
        loop {
            let s = m.monitor_status();
            if s.seq >= 2 {
                let sample = s.sample.unwrap();
                println!("live monitor: host={} cpu={:.1}% mem {}/{} processes={}", sample.host_name, sample.cpu_pct, sample.mem_used, sample.mem_total, sample.processes.len());
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(60), "no monitor samples: {s:?}");
            std::thread::sleep(Duration::from_millis(100));
        }
        m.close();
    }
}

#[test]
fn sftp_folder_download_resumes_and_refuses_conflicts() {
    let remote = tempfile::tempdir().unwrap();
    let local = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(remote.path().join("data/nested")).unwrap();
    std::fs::write(remote.path().join("data/nested/sample"), b"abc").unwrap();
    let server = server::start(Opts { root: Some(remote.path().to_path_buf()), ..Default::default() });
    let session = server.session();
    let channel = session.sftp().unwrap();
    let copy = |stop| channel.transfer_folder(local.path(), "/data", false, &mut |_, _| {}, &AtomicBool::new(stop));
    assert_eq!(copy(false).unwrap(), 3);
    let dropped = tempfile::tempdir().unwrap();
    let download = |name| channel.download_into(name, dropped.path(), &mut |_, _| {}, &AtomicBool::new(false));
    assert_eq!(download("/data").unwrap(), 3);
    assert_eq!(download("/data").unwrap(), 0);
    assert_eq!(download("/data/nested/sample").unwrap(), 3);
    assert!(download("/data/nested/sample").is_err());
    assert!(download("/data/..").is_err());
    assert_eq!(std::fs::read(dropped.path().join("sample")).unwrap(), b"abc");
    let location = local.path().join("nested/sample");
    assert_eq!(std::fs::read(&location).unwrap(), b"abc");
    assert_eq!(copy(false).unwrap(), 0);
    std::fs::write(&location, b"xyz").unwrap();
    assert!(copy(false).is_err());
    assert!(copy(true).is_err());
    assert_eq!(std::fs::read(location).unwrap(), b"xyz");
    channel.close();
}

#[test]
fn sftp_folder_upload_resumes_and_refuses_conflicts() {
    let remote = tempfile::tempdir().unwrap();
    let local = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(local.path().join("nested/empty")).unwrap();
    let file = local.path().join("nested/sample");
    std::fs::write(&file, b"abc").unwrap();
    let server = server::start(Opts { root: Some(remote.path().to_path_buf()), writable: true, ..Default::default() });
    let session = server.session();
    let channel = session.sftp().unwrap();
    let copy = || channel.transfer_folder(local.path(), "/data", true, &mut |_, _| {}, &AtomicBool::new(false));
    assert_eq!(copy().unwrap(), 3);
    assert!(remote.path().join("data/nested/empty").is_dir());
    assert_eq!(copy().unwrap(), 0);
    std::fs::write(file, b"xyz").unwrap();
    assert!(copy().is_err());
    assert_eq!(std::fs::read(remote.path().join("data/nested/sample")).unwrap(), b"abc");
    channel.close();
}
