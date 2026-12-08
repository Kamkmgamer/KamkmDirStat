//! The native server scanner (port of `remote_helper.go`).
//!
//! The helper (`cmd/kamkm-helper`) scans Linux servers several times faster than find and
//! Python. `go run ./tools/buildhelper` puts compressed builds in `helperbin/`; `build.rs`
//! embeds those present, and a build without them uses the Python report. The helper is kept
//! in `~/.cache/kamkmdirstat` on the server, named by its checksum, so it is uploaded once
//! per version. It speaks the same protocol as `remote_report.py`.

use super::report::{ReportTransport, run_remote_report};
use super::tree::RemoteTree;
use super::util::shell_quote;
use super::{CancelToken, ProgressFn, SCAN_CANCELLED, ScanOptions, ScanResult};
use crate::backend::sshc::Session;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// The server architectures with a helper build, by `uname -m`.
pub(crate) const HELPER_ARCHITECTURES: [(&str, &[&str]); 2] = [("amd64", &["x86_64", "amd64"]), ("arm64", &["aarch64", "arm64"])];

const HELPER_DIR: &str = "\"${XDG_CACHE_HOME:-$HOME/.cache}/kamkmdirstat\"";

/// Helpers stored on servers by this run (for tests).
static HELPER_UPLOADS: AtomicU64 = AtomicU64::new(0);

/// Servers, by host-key fingerprint, where programs in the cache folder may not run (a
/// noexec mount). They use the Python report for the rest of the session.
static NO_EXEC_SERVERS: Mutex<Option<HashSet<String>>> = Mutex::new(None);

const NO_EXEC: &str = "this server does not allow running programs from ~/.cache";

/// A compressed helper build and the SHA-256 of the uncompressed program.
#[derive(Clone)]
pub(crate) struct HelperBuild {
    pub compressed: Arc<Vec<u8>>,
    pub sum: String,
}

impl HelperBuild {
    pub(crate) fn new(compressed: Vec<u8>) -> Result<HelperBuild, String> {
        let mut z = flate2::read::GzDecoder::new(&compressed[..]);
        let mut h = Sha256::new();
        let mut buf = vec![0u8; 64 << 10];
        loop {
            let n = z.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        let sum: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        Ok(HelperBuild { compressed: Arc::new(compressed), sum })
    }
}

fn embedded_bytes(arch: &str) -> Option<&'static [u8]> {
    match arch {
        #[cfg(kds_helper_amd64)]
        "amd64" => Some(include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../helperbin/kamkm-helper-linux-amd64.gz"))),
        #[cfg(kds_helper_arm64)]
        "arm64" => Some(include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../helperbin/kamkm-helper-linux-arm64.gz"))),
        _ => None,
    }
}

fn embedded(arch: &str) -> Option<HelperBuild> {
    static BUILDS: OnceLock<Vec<(String, HelperBuild)>> = OnceLock::new();
    BUILDS
        .get_or_init(|| {
            HELPER_ARCHITECTURES
                .iter()
                .filter_map(|(a, _)| Some((a.to_string(), HelperBuild::new(embedded_bytes(a)?.to_vec()).ok()?)))
                .collect()
        })
        .iter()
        .find(|(a, _)| a == arch)
        .map(|(_, b)| b.clone())
}

/// Replaces the embedded helpers (tests): `Some(f)` answers for each architecture.
#[cfg(test)]
pub(crate) static TEST_HELPERS: Mutex<Option<Box<dyn Fn(&str) -> Option<HelperBuild> + Send>>> = Mutex::new(None);

pub(crate) fn load_helper(arch: &str) -> Option<HelperBuild> {
    #[cfg(test)]
    {
        if let Some(f) = TEST_HELPERS.lock().unwrap().as_ref() {
            return f(arch);
        }
    }
    embedded(arch)
}

/// Whether this build carries a native helper for any server architecture.
pub fn helper_available() -> bool {
    HELPER_ARCHITECTURES.iter().any(|(a, _)| load_helper(a).is_some())
}

/// How many helpers this run has stored on servers.
pub fn helper_uploads() -> u64 {
    HELPER_UPLOADS.load(Ordering::SeqCst)
}

fn no_exec(fingerprint: &str) -> bool {
    NO_EXEC_SERVERS.lock().unwrap().as_ref().is_some_and(|s| s.contains(fingerprint))
}

fn mark_no_exec(fingerprint: &str) {
    NO_EXEC_SERVERS.lock().unwrap().get_or_insert_with(HashSet::new).insert(fingerprint.to_string());
}

/// Runs the cached helper for the server's architecture, or reports `SSE2 needhelper ARCH`
/// when it is missing and `SSE2 unavailable` when there is none.
pub(crate) fn helper_command(root: &str, one_fs: bool) -> String {
    let one = if one_fs { "1" } else { "0" };
    let mut cases = String::new();
    for (arch, names) in HELPER_ARCHITECTURES {
        let Some(build) = load_helper(arch) else { continue };
        for name in names {
            cases.push_str(&format!("\"Linux {name}\") a={arch} h=helper-{arch}-{} ;; ", &build.sum[..16]));
        }
    }
    if cases.is_empty() {
        return "printf 'SSE2 unavailable\\n'".into();
    }
    format!(
        "[ -n \"$HOME\" ] || {{ printf 'SSE2 unavailable\\n'; exit 0; }}; \
         case \"$(uname -s) $(uname -m)\" in {cases}*) printf 'SSE2 unavailable\\n'; exit 0 ;; esac; \
         p={HELPER_DIR}/$h; if [ -x \"$p\" ]; then exec \"$p\" report {} {one}; fi; \
         printf 'SSE2 needhelper %s\\n' \"$a\"",
        shell_quote(root)
    )
}

/// The command that stores the helper read on stdin, checks it, and removes older versions.
fn upload_command(name: &str, sum: &str) -> String {
    format!(
        "set -e; umask 077; d={HELPER_DIR}; mkdir -p \"$d\"; t=\"$d/.upload-$$\"; trap 'rm -f \"$t\"' EXIT; \
         gzip -dc > \"$t\"; \
         if command -v sha256sum >/dev/null 2>&1; then [ \"$(sha256sum < \"$t\" | cut -c1-64)\" = {sum} ]; fi; \
         chmod 700 \"$t\"; mv -f \"$t\" \"$d/{name}\"; \
         for f in \"$d\"/helper-*; do [ \"$f\" = \"$d/{name}\" ] || rm -f \"$f\"; done; \
         if ! [ -x \"$d/{name}\" ]; then rm -f \"$d/{name}\"; exit 3; fi"
    )
}

/// Stores the helper on the server, checks it, and removes older versions. Fails with
/// [`NO_EXEC`] on a noexec mount (exit 3).
pub(crate) fn upload_helper(session: &Session, arch: &str, cancel: &CancelToken) -> Result<(), String> {
    let build = load_helper(arch).ok_or_else(|| format!("no helper for {arch}"))?;
    let name = format!("helper-{arch}-{}", &build.sum[..16]);
    let mut ch = session.exec(&upload_command(&name, &build.sum))?;
    let canceller = ch.canceller();
    let mut stdin = ch.take_stdin();
    let data = build.compressed.clone();
    let feeder = std::thread::spawn(move || {
        if let Some(w) = stdin.as_mut() {
            let _ = w.write_all(&data);
            w.close();
        }
    });
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let status = ch.wait();
        let _ = tx.send((status, ch.stderr()));
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    let (status, stderr) = loop {
        if cancel.is_cancelled() {
            canceller.cancel();
            return Err(SCAN_CANCELLED.into());
        }
        if std::time::Instant::now() >= deadline {
            canceller.cancel();
            return Err("storing the scan helper took too long".into());
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(r) => break r,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(_) => return Err("store the scan helper: the connection closed".into()),
        }
    };
    let _ = feeder.join();
    if status.code == Some(3) {
        return Err(NO_EXEC.into());
    }
    if !status.success() {
        let why = match (&status.code, &status.signal) {
            (Some(c), _) => format!("Process exited with status {c}"),
            (None, Some(s)) => format!("Process exited on signal {s}"),
            (None, None) => "the command ended without an exit status".into(),
        };
        return Err(format!("store the scan helper: {why} {}", stderr.trim()).trim_end().to_string());
    }
    HELPER_UPLOADS.fetch_add(1, Ordering::SeqCst);
    Ok(())
}

/// Scans with the native helper, storing it on the server first if needed. Reports
/// handled=false when the helper cannot be used, so the Python report runs.
pub(crate) fn helper_report_scan(
    session: &Session,
    opts: &ScanOptions,
    tree: &RemoteTree,
    result: &mut ScanResult,
    report: Option<ProgressFn>,
    cancel: &CancelToken,
) -> (bool, Result<(), String>) {
    let fingerprint = session.host_key().fingerprint.clone();
    if no_exec(&fingerprint) {
        return (false, Ok(()));
    }
    let command = helper_command(tree.root_path(), opts.skip_virtual);
    for attempt in 0..2 {
        let Some(t) = ReportTransport::exec(session, &command) else {
            return (false, Ok(()));
        };
        let (header, handled, err) = run_remote_report(t, Some(session.clone()), tree, result, report, cancel);
        if handled || cancel.is_cancelled() {
            if handled && err.is_ok() {
                result.mode = "remote-native".into();
            }
            return (handled, if cancel.is_cancelled() && err.is_err() { Err(SCAN_CANCELLED.into()) } else { err });
        }
        let Some(arch) = header.strip_prefix("needhelper ") else {
            return (false, Ok(())); // not a supported server, or the helper failed to start
        };
        if attempt > 0 {
            mark_no_exec(&fingerprint); // stored, yet still reported missing
            return (false, Ok(()));
        }
        if let Err(e) = upload_helper(session, arch, cancel) {
            if cancel.is_cancelled() {
                return (true, Err(SCAN_CANCELLED.into()));
            }
            if e == NO_EXEC {
                mark_no_exec(&fingerprint);
            }
            result.notes.push(format!("The fast server scanner could not be used, so the standard scan ran: {e}."));
            return (false, Ok(()));
        }
    }
    (false, Ok(()))
}
