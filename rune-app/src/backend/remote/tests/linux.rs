//! Linux tests with real `find`, Python and the native helper run by `/bin/sh` behind the
//! in-process SSH server (ports of `shellscan_linux_test.go`, `remote_report_linux_test.go`,
//! `remote_helper_linux_test.go` and `remote_search_linux_test.go`), and the opt-in live
//! test against a real server (`SSE_LIVE_HOST`).

use super::super::*;
use super::server::{self, Exec, Opts};
use super::{HELPER_LOCK, temp_dir, write_file};
use crate::backend::open::OpenAction;
use crate::backend::search::Query;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn which(tool: &str) -> Option<PathBuf> {
    std::env::var("PATH").ok()?.split(':').map(|d| Path::new(d).join(tool)).find(|p| p.is_file())
}

/// A folder of symlinks to the named system tools, so a test can hide find or gzip.
/// None when one is not installed.
fn bin_dir(tools: &[&str]) -> Option<PathBuf> {
    let dir = temp_dir("bin");
    for tool in tools {
        let Some(target) = which(tool) else {
            eprintln!("{tool} not installed; skipping");
            return None;
        };
        std::os::unix::fs::symlink(target, dir.join(tool)).unwrap();
    }
    Some(dir)
}

fn exec_server(bin: &Path, env: &[(&str, &str)]) -> server::TestServer {
    server::start(Opts {
        root: Some(PathBuf::from("/")),
        exec: Exec::Shell { path: bin.to_string_lossy().into_owned(), env: env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect() },
        ..Default::default()
    })
}

fn allocated(p: &Path) -> i64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(p).unwrap().blocks() as i64 * 512
}

/// Go's shellFixture: returns the root, its du size and the file count.
fn shell_fixture() -> (String, i64, u64) {
    let root = temp_dir("shell").join("it's a \"tree\"");
    write_file(&root.join("big").join("data.bin"), 300_000);
    write_file(&root.join("big").join("large.bin"), 500_000);
    write_file(&root.join("big").join("nested").join("more.bin"), 70_000);
    write_file(&root.join("small.txt"), 10);
    write_file(&root.join("line\nbreak"), 5000);
    std::fs::hard_link(root.join("big").join("data.bin"), root.join("hardlink.bin")).unwrap();
    std::os::unix::fs::symlink(root.join("big"), root.join("link")).unwrap();
    let mut want = 0;
    for p in ["", "big", "big/data.bin", "big/large.bin", "big/nested", "big/nested/more.bin", "small.txt", "line\nbreak"] {
        want += allocated(&if p.is_empty() { root.clone() } else { root.join(p) });
    }
    (root.to_string_lossy().into_owned(), want, 6) // the second hard link is a file of size zero
}

fn scan_with(server: &server::TestServer, opts: &ScanOptions) -> (ScanResult, Result<(), String>, Arc<RemoteTree>) {
    let session = server.session();
    let tree = RemoteTree::new(&opts.path);
    let (r, e) = scan_into(&session, opts, &tree, None, &CancelToken::new());
    (r, e, tree)
}

fn opts(path: &str) -> ScanOptions {
    ScanOptions { path: path.into(), ..Default::default() }
}

#[test]
fn shell_scan() {
    for (name, tools, mode) in [
        ("zstd", vec!["sh", "find", "zstd"], "shell"),
        ("gzip", vec!["sh", "find", "gzip"], "shell"),
        ("plain", vec!["sh", "find"], "shell"),
        ("no find falls back to SFTP", vec!["sh"], "sftp"),
        ("no shell falls back to SFTP", vec![], "sftp"),
    ] {
        let Some(bin) = bin_dir(&tools) else { continue };
        let (root, want, files) = shell_fixture();
        let server = exec_server(&bin, &[]);
        let (r, e, tree) = scan_with(&server, &opts(&root));
        e.unwrap();
        assert_eq!(r.mode, mode, "{name}");
        let (size, root_files) = tree.totals();
        assert_eq!((r.files, root_files, r.error_count), (files, files, 0), "{name}: {:?}", r.errors);
        if mode == "shell" {
            assert_eq!(size, want, "{name}: du semantics");
        }
        let v = tree.view(0).unwrap();
        assert_eq!(v.entries[0].name, "big", "{name}");
        assert!(v.entries.iter().any(|e| e.name == "line\nbreak"), "{name}: a name with a newline was lost");
        assert!(!v.entries.iter().any(|e| e.name == "link"), "{name}: symlink counted");
    }
}

#[test]
fn shell_scan_estimates_whole_file_system() {
    let Some(bin) = bin_dir(&["sh", "find", "gzip", "awk"]) else { return };
    // Pretend the scanned folder is a mount point with 42 inodes in use.
    for (name, script) in [
        ("stat", "#!/bin/sh\nfor a; do last=$a; done\necho \"$last\"\n"),
        ("df", "#!/bin/sh\nprintf 'Filesystem Inodes IUsed IFree IUse%% Mounted\\n/dev/x 100 42 58 42%% /\\n'\n"),
    ] {
        std::fs::write(bin.join(name), script).unwrap();
        std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let (root, _, _) = shell_fixture();
    let server = exec_server(&bin, &[]);
    for (skip, expected) in [(true, 42), (false, 0)] {
        let session = server.session();
        let tree = RemoteTree::new(&root);
        let last = Mutex::new(RemoteProgress::default());
        let report = |p: &RemoteProgress| *last.lock().unwrap() = p.clone();
        let (_, e) = scan_into(&session, &ScanOptions { skip_virtual: skip, ..opts(&root) }, &tree, Some(&report), &CancelToken::new());
        e.unwrap();
        let last = last.into_inner().unwrap();
        assert_eq!(last.expected, expected, "{last:?}");
        assert_eq!(last.entries, 10);
    }
}

fn is_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

#[test]
fn shell_scan_permission_errors_mark_incomplete() {
    if is_root() {
        return; // root can read every directory
    }
    let Some(bin) = bin_dir(&["sh", "find", "gzip"]) else { return };
    let root = temp_dir("perm");
    write_file(&root.join("locked").join("secret"), 10);
    write_file(&root.join("open"), 10);
    std::fs::set_permissions(root.join("locked"), std::fs::Permissions::from_mode(0)).unwrap();
    let server = exec_server(&bin, &[]);
    let (r, e, tree) = scan_with(&server, &opts(&root.to_string_lossy()));
    std::fs::set_permissions(root.join("locked"), std::fs::Permissions::from_mode(0o700)).unwrap();
    e.unwrap();
    assert_eq!(r.error_count, 1, "{:?}", r.errors);
    let v = tree.view(0).unwrap();
    assert!(v.incomplete);
    for e in &v.entries {
        assert_eq!(e.incomplete, e.name == "locked", "{e:?}");
    }
}

#[test]
fn shell_scan_real_find_progress_and_cancel() {
    let Some(bin) = bin_dir(&["sh", "sleep"]) else { return };
    let fake = "#!/bin/sh\ncase \"$*\" in *-maxdepth*) exit 0;; esac\nprintf 'd 0 0 x\\000f 8 1 first\\000'\nexec sleep 30\n";
    std::fs::write(bin.join("find"), fake).unwrap();
    std::fs::set_permissions(bin.join("find"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let dir = temp_dir("stall");
    let server = exec_server(&bin, &[]);
    let session = server.session();
    let tree = RemoteTree::new(&dir.to_string_lossy());
    let cancel = CancelToken::new();
    let (tx, rx) = std::sync::mpsc::sync_channel(10);
    let (c2, t2, path) = (cancel.clone(), tree.clone(), dir.to_string_lossy().into_owned());
    let worker = std::thread::spawn(move || {
        let report = move |p: &RemoteProgress| {
            let _ = tx.try_send(p.clone());
        };
        scan_into(&session, &opts(&path), &t2, Some(&report), &c2).1
    });
    let p = rx.recv_timeout(Duration::from_secs(5)).expect("no progress while listing");
    assert_eq!((p.files, p.mode.as_str()), (1, "shell"));
    let v = tree.view(0).unwrap();
    assert_eq!((v.entries.len(), v.entries[0].size), (1, 4096));
    let t = Instant::now();
    cancel.cancel();
    assert_eq!(worker.join().unwrap().unwrap_err(), SCAN_CANCELLED);
    assert!(t.elapsed() < Duration::from_secs(2));
}

#[test]
fn remote_report_matches_local_aggregation() {
    let Some(bin) = bin_dir(&["sh", "find", "python3"]) else { return };
    let (root, want, files) = shell_fixture();
    let server = exec_server(&bin, &[]);
    let (_, e, local) = scan_with(&server, &opts(&root));
    e.unwrap();
    let session = server.session();
    let remote = RemoteTree::new(&root);
    let last = Mutex::new(RemoteProgress::default());
    let report = |p: &RemoteProgress| *last.lock().unwrap() = p.clone();
    let (r, e) = scan_into(&session, &ScanOptions { server_report: true, ..opts(&root) }, &remote, Some(&report), &CancelToken::new());
    e.unwrap();
    assert_eq!((r.mode.as_str(), remote.totals(), r.error_count), ("remote", (want, files), 0), "{:?}", r.errors);
    let last = last.into_inner().unwrap();
    assert_eq!((last.mode.as_str(), last.files), ("remote", files));
    assert_eq!(remote.kind(), ResultsKind::Report);
    let folders = local.read_live(|l| l.folders.len()).unwrap();
    for id in 0..folders {
        assert_eq!(remote.view(id).unwrap(), local.view(id).unwrap(), "view {id}");
    }
    remote.report().unwrap().close(); // the connection drops; the results are kept
    assert!(remote.view(0).is_ok(), "cached overview after the connection closed");
    assert!(remote.view(9999).is_err());
}

#[test]
fn remote_report_fallback_without_python() {
    let Some(bin) = bin_dir(&["sh", "find", "gzip"]) else { return };
    let (root, want, _) = shell_fixture();
    let server = exec_server(&bin, &[]);
    let (r, e, tree) = scan_with(&server, &ScanOptions { server_report: true, ..opts(&root) });
    e.unwrap();
    assert_eq!((r.mode.as_str(), tree.totals().0), ("shell", want));
}

#[test]
fn remote_report_cancellation_before_completion() {
    let Some(bin) = bin_dir(&["sh", "python3", "sleep"]) else { return };
    let fake = "#!/bin/sh\ncase \"$*\" in *-maxdepth*) exit 0;; esac\nprintf 'd 0 0 x\\000f 8 1 first\\000'\nexec sleep 2\n";
    std::fs::write(bin.join("find"), fake).unwrap();
    std::fs::set_permissions(bin.join("find"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let dir = temp_dir("rcancel").to_string_lossy().into_owned();
    let server = exec_server(&bin, &[]);
    let session = server.session();
    let tree = RemoteTree::new(&dir);
    let cancel = CancelToken::new();
    let c2 = cancel.clone();
    let report = move |p: &RemoteProgress| {
        if p.mode == "remote" {
            c2.cancel();
        }
    };
    let t = Instant::now();
    let (_, e) = scan_into(&session, &ScanOptions { server_report: true, ..opts(&dir) }, &tree, Some(&report), &cancel);
    assert_eq!(e.unwrap_err(), SCAN_CANCELLED);
    assert!(t.elapsed() < Duration::from_secs(5));
    assert!(tree.report().is_none(), "unfinished remote report was published");
    assert_eq!(tree.totals().1, 0);
}

#[test]
fn remote_report_permission_errors() {
    if is_root() {
        return;
    }
    let Some(bin) = bin_dir(&["sh", "find", "python3"]) else { return };
    let root = temp_dir("rperm");
    write_file(&root.join("locked").join("file"), 5000);
    write_file(&root.join("open"), 5000);
    std::fs::set_permissions(root.join("locked"), std::fs::Permissions::from_mode(0)).unwrap();
    let server = exec_server(&bin, &[]);
    let (r, e, tree) = scan_with(&server, &ScanOptions { server_report: true, ..opts(&root.to_string_lossy()) });
    std::fs::set_permissions(root.join("locked"), std::fs::Permissions::from_mode(0o700)).unwrap();
    e.unwrap();
    let v = tree.view(0).unwrap();
    assert_eq!((r.mode.as_str(), r.error_count, v.incomplete), ("remote", 1, true));
    for e in &v.entries {
        assert_eq!(e.incomplete, e.name == "locked", "{e:?}");
    }
}

// ---------------------------------------------------------------------------------------
// The native helper

/// Builds cmd/kamkm-helper with Go and makes the scans use it for this machine. None when
/// Go is not installed.
fn use_test_helper() -> Option<std::sync::MutexGuard<'static, ()>> {
    let guard = HELPER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let go = which("go").or_else(|| Some(PathBuf::from("/usr/local/go/bin/go")).filter(|p| p.is_file()))?;
    let out = temp_dir("helper").join("kamkm-helper");
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let status = std::process::Command::new(go)
        .args(["build", "-o"])
        .arg(&out)
        .arg("./cmd/kamkm-helper")
        .current_dir(&repo)
        .env("CGO_ENABLED", "0")
        .status()
        .ok()?;
    if !status.success() {
        eprintln!("go build of the helper failed; skipping");
        return None;
    }
    let program = std::fs::read(&out).unwrap();
    let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    std::io::Write::write_all(&mut z, &program).unwrap();
    let build = helper::HelperBuild::new(z.finish().unwrap()).unwrap();
    let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "amd64" };
    *helper::TEST_HELPERS.lock().unwrap() = Some(Box::new(move |a| (a == arch).then(|| build.clone())));
    Some(guard)
}

struct ResetHelpers;
impl Drop for ResetHelpers {
    fn drop(&mut self) {
        *helper::TEST_HELPERS.lock().unwrap() = None;
    }
}

const HELPER_TOOLS: &[&str] = &["sh", "find", "python3", "uname", "mkdir", "chmod", "mv", "rm", "gzip", "sha256sum", "cut"];

#[test]
fn helper_report_matches_local_aggregation() {
    let Some(_g) = use_test_helper() else { return };
    let _reset = ResetHelpers;
    let Some(bin) = bin_dir(HELPER_TOOLS) else { return };
    let (root, want, files) = shell_fixture();
    // Which name of a hard-linked file is counted differs between find and the helper.
    std::fs::remove_file(Path::new(&root).join("hardlink.bin")).unwrap();
    let files = files - 1;
    let home = temp_dir("home");
    let server = exec_server(&bin, &[("HOME", &home.to_string_lossy())]);
    let (_, e, local) = scan_with(&server, &opts(&root));
    e.unwrap();
    for scan in 1..=2 {
        let uploads = helper_uploads();
        let (r, e, remote) = scan_with(&server, &ScanOptions { server_report: true, server_helper: true, ..opts(&root) });
        e.unwrap();
        assert_eq!((r.mode.as_str(), remote.totals(), r.error_count), ("remote-native", (want, files), 0), "scan {scan}: {r:?}");
        assert_eq!(helper_uploads() - uploads, if scan == 1 { 1 } else { 0 }, "stored once, reused afterwards");
        let folders = local.read_live(|l| l.folders.len()).unwrap();
        for id in 0..folders {
            assert_eq!(remote.view(id).unwrap(), local.view(id).unwrap(), "view {id}");
        }
        remote.close();
    }
    let stored: Vec<_> = std::fs::read_dir(home.join(".cache").join("kamkmdirstat")).unwrap().flatten().collect();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].metadata().unwrap().permissions().mode() & 0o777, 0o700);
}

#[test]
fn helper_counts_hard_links_once() {
    let Some(_g) = use_test_helper() else { return };
    let _reset = ResetHelpers;
    let Some(bin) = bin_dir(HELPER_TOOLS) else { return };
    let (root, want, files) = shell_fixture();
    let home = temp_dir("home");
    let server = exec_server(&bin, &[("HOME", &home.to_string_lossy())]);
    let (r, e, tree) = scan_with(&server, &ScanOptions { server_report: true, server_helper: true, ..opts(&root) });
    e.unwrap();
    assert_eq!((r.mode.as_str(), tree.totals()), ("remote-native", (want, files)));
}

#[test]
fn helper_falls_back() {
    let Some(_g) = use_test_helper() else { return };
    let _reset = ResetHelpers;
    let (root, want, _) = shell_fixture();
    let helper_opts = ScanOptions { server_report: true, server_helper: true, ..opts(&root) };
    // A server the helper was not built for uses the Python report.
    let Some(bin) = bin_dir(HELPER_TOOLS) else { return };
    std::fs::remove_file(bin.join("uname")).unwrap();
    std::fs::write(bin.join("uname"), "#!/bin/sh\ncase \"$1\" in -s) echo Linux ;; *) echo riscv64 ;; esac\n").unwrap();
    std::fs::set_permissions(bin.join("uname"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let home = temp_dir("home");
    let server = exec_server(&bin, &[("HOME", &home.to_string_lossy())]);
    let (r, e, tree) = scan_with(&server, &helper_opts);
    e.unwrap();
    assert_eq!((r.mode.as_str(), tree.totals().0), ("remote", want));
    assert!(!home.join(".cache").join("kamkmdirstat").exists() || std::fs::read_dir(home.join(".cache").join("kamkmdirstat")).unwrap().next().is_none());

    // A home where programs may not run (a noexec mount) makes the stored helper look
    // missing: it is stored once, found unusable and removed, and later scans go straight
    // to the Python report.
    let bin = bin_dir(HELPER_TOOLS).unwrap();
    std::fs::remove_file(bin.join("chmod")).unwrap();
    std::fs::write(bin.join("chmod"), "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(bin.join("chmod"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let home = temp_dir("noexec");
    let cache = home.join("cache");
    let server = exec_server(&bin, &[("HOME", &home.to_string_lossy()), ("XDG_CACHE_HOME", &cache.to_string_lossy())]);
    for scan in 1..=2 {
        let uploads = helper_uploads();
        let (r, e, tree) = scan_with(&server, &helper_opts);
        e.unwrap();
        assert_eq!((r.mode.as_str(), tree.totals().0), ("remote", want), "noexec scan {scan}: {r:?}");
        if scan == 2 {
            assert_eq!((helper_uploads(), r.notes.len()), (uploads, 0), "stored again on a noexec server");
        }
    }
    let left: Vec<_> = std::fs::read_dir(cache.join("kamkmdirstat")).map(|d| d.flatten().filter(|e| e.file_name().to_string_lossy().starts_with("helper-")).collect()).unwrap_or_default();
    assert!(left.is_empty(), "unusable helper left behind");
    // Turned off, the helper is not used.
    let (r, e, _) = scan_with(&server, &ScanOptions { server_helper: false, ..helper_opts.clone() });
    e.unwrap();
    assert_eq!(r.mode, "remote");
}

#[test]
fn remote_search_and_open() {
    let Some(_g) = use_test_helper() else { return };
    let _reset = ResetHelpers;
    let Some(bin) = bin_dir(HELPER_TOOLS) else { return };
    let (root, _, _) = shell_fixture();
    let rootp = Path::new(&root);
    std::fs::remove_file(rootp.join("hardlink.bin")).unwrap();
    write_file(&rootp.join("media").join("Holiday Clip.mp4"), 200_000);
    write_file(&rootp.join("media").join("cover.JPG"), 3000);
    write_file(&rootp.join("notes").join("holiday plan.txt"), 100);
    write_file(&rootp.join("setup.sh"), 50);
    let home = temp_dir("home");
    let server = exec_server(&bin, &[("HOME", &home.to_string_lossy())]);
    let (_, e, local) = scan_with(&server, &opts(&root));
    e.unwrap();
    assert!(local.release_memory().unwrap());
    let queries = [
        Query { text: "holiday".into(), ..Default::default() },
        Query { text: "hol clip".into(), ..Default::default() },
        Query { text: "data".into(), sort: "size".into(), ..Default::default() },
        Query { kind: "videos".into(), ..Default::default() },
        Query { kind: "images".into(), ..Default::default() },
        Query { kind: "folders".into(), ..Default::default() },
        Query { exts: vec!["bin".into()], ..Default::default() },
        Query::default(),
    ];
    for helper in [false, true] {
        let (r, e, remote) = scan_with(&server, &ScanOptions { server_report: true, server_helper: helper, ..opts(&root) });
        e.unwrap();
        assert_eq!(r.mode, if helper { "remote-native" } else { "remote" });
        for q in &queries {
            let want = local.search(q, None).unwrap();
            let got = remote.search(q, None).unwrap_or_else(|e| panic!("{q:?}: {e}"));
            let key = |r: &crate::backend::search::QueryResult| {
                let mut v: Vec<String> = r.hits.iter().map(|h| format!("{} | {}", h.path, h.name)).collect();
                v.sort();
                v
            };
            assert_eq!((key(&got), got.total, got.total_size), (key(&want), want.total, want.total_size), "{q:?} helper={helper}");
        }
        let r = remote.search(&Query { text: "clip".into(), types: true, ..Default::default() }, None).unwrap();
        assert!(r.hits.len() == 1 && !r.types.is_empty(), "{r:?}");
        let h = &r.hits[0];
        let s = remote.open(h.parent, &h.name, OpenAction::Open, false).unwrap();
        assert_eq!((s.confirm.is_some(), s.path.clone()), (true, format!("{root}/media/Holiday Clip.mp4")));
        let s = remote.open(h.parent, &h.name, OpenAction::Open, true).unwrap();
        assert!(s.needs_download);
        let local_copy = remote.download(&s.path, &AtomicBool::new(false), &AtomicU64::new(0), &AtomicU64::new(0)).unwrap();
        assert_eq!(std::fs::read(&local_copy).unwrap(), std::fs::read(rootp.join("media").join("Holiday Clip.mp4")).unwrap());
        assert_eq!(local_copy.file_name().unwrap(), "Holiday Clip.mp4");
        let _ = std::fs::remove_dir_all(local_copy.parent().unwrap());
        for name in ["setup.sh", "small.txt"] {
            assert!(remote.open(0, name, OpenAction::Open, true).is_err(), "{name}: only media files are copied");
        }
        assert!(remote.open(0, "small.txt", OpenAction::Reveal, false).is_err());
        remote.close();
    }
}

