//! The SSH connection form's settings and the calls the current UI makes. The real work is
//! in [`crate::backend::remote`] (scanning, server reports, downloads, the monitor, the
//! per-server connection manager [`crate::backend::remote::RemoteMachine`]) and
//! [`crate::backend::sshc`] (the SSH client). The functions here are thin wrappers kept
//! until the UI moves to `RemoteMachine`.

use crate::backend::monitor::{MonitorSample, NetIfaceSample, ProcessSample};
use crate::backend::remote::{self, CancelToken, RemoteProgress, RemoteTree, ScanOptions};
use crate::backend::scanner::ScanProgress;
use crate::backend::sshc::{self, Connection, Session, Trust};
use crate::backend::tree::ScanTree;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::Ordering;

#[derive(Debug, Clone, Default)]
pub struct SshConfig {
    pub host: String,
    pub port: String,
    pub user: String,
    pub key_file: String,
    pub remote_path: String,
    pub stay_on_fs: bool,
    pub fast_helper: bool,
}

impl SshConfig {
    pub fn target_spec(&self) -> String {
        let host = self.host.trim();
        let user = self.user.trim();
        if user.is_empty() {
            host.to_string()
        } else {
            format!("{user}@{host}")
        }
    }

    pub fn machine_key(&self) -> String {
        let port = self.port.trim();
        let base = self.target_spec();
        if port.is_empty() {
            base
        } else {
            format!("{base}:{port}")
        }
    }

    /// The connection for [`sshc`] and [`remote::RemoteMachine`]: the agent and the SSH
    /// config's keys, or the key file when one is given.
    pub fn connection(&self) -> Connection {
        let key_file = self.key_file.trim().to_string();
        Connection {
            host: self.host.trim().to_string(),
            port: self.port.trim().to_string(),
            user: self.user.trim().to_string(),
            method: if key_file.is_empty() { String::new() } else { "key".into() },
            key_file,
            ..Default::default()
        }
    }

    /// The scan settings of the form. `server_report` follows "Fast server scan" here,
    /// since the current UI shows the results as an in-memory tree.
    pub fn scan_options(&self) -> ScanOptions {
        ScanOptions {
            path: self.remote_path.trim().to_string(),
            skip_virtual: self.stay_on_fs,
            server_report: self.fast_helper,
            server_helper: self.fast_helper,
        }
    }

    fn base_command(&self) -> Command {
        let mut cmd = Command::new("ssh");
        cmd.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=15", "-o", "StrictHostKeyChecking=accept-new"]);
        if !self.port.trim().is_empty() {
            cmd.args(["-p", self.port.trim()]);
        }
        if !self.key_file.trim().is_empty() {
            cmd.args(["-i", self.key_file.trim()]);
        }
        cmd.arg(self.target_spec());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd
    }
}

/// Connects for the current UI, which has no host key dialog yet: a new key is trusted for
/// this run only (like `StrictHostKeyChecking=accept-new`, without saving it), a changed
/// key is refused.
fn connect_accepting_new(cfg: &SshConfig) -> Result<Session, String> {
    let mut c = sshc::resolve(&cfg.connection())?;
    let check = sshc::host_key_status(&c)?;
    match check.trust {
        Trust::Known => {}
        Trust::New => sshc::trust_host_key(&check, false)?,
        Trust::Changed => return Err(sshc::HOST_KEY_CHANGED.into()),
    }
    c.fingerprint = check.fingerprint;
    Session::connect(&c)
}

/// Scans a server for the current UI and returns the tree in memory: the streamed find
/// scan, or the SFTP walk where find cannot run (no server report, since its results stay
/// on the server). Sizes are space on disk as `du` counts it.
pub fn scan_remote_ssh(cfg: &SshConfig, progress: Arc<ScanProgress>) -> Result<ScanTree, String> {
    if cfg.host.trim().is_empty() {
        return Err("Enter an SSH host or config alias.".into());
    }
    let root = remote::clean_remote_path(&cfg.remote_path)?;
    let session = connect_accepting_new(cfg)?;
    let cancel = CancelToken::new();
    let watcher = {
        let (cancel, progress) = (cancel.clone(), progress.clone());
        std::thread::spawn(move || {
            while !progress.done.load(Ordering::Relaxed) {
                if progress.is_cancelled() {
                    cancel.cancel();
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        })
    };
    let tree = RemoteTree::new(&root);
    let opts = ScanOptions { server_report: false, server_helper: false, ..cfg.scan_options() };
    let report = {
        let progress = progress.clone();
        move |p: &RemoteProgress| {
            progress.files.store(p.files as usize, Ordering::Relaxed);
            progress.dirs.store(p.directories as usize, Ordering::Relaxed);
            progress.bytes.store(p.bytes.max(0) as u64, Ordering::Relaxed);
            progress.set_current_path(&p.current_path);
        }
    };
    let (result, err) = remote::scan_into(&session, &opts, &tree, Some(&report), &cancel);
    progress.done.store(true, Ordering::Relaxed);
    let _ = watcher.join();
    session.close();
    for e in &result.errors {
        progress.add_error(e.clone());
    }
    if let Err(e) = err {
        if e != remote::SCAN_CANCELLED {
            return Err(e);
        }
        tree.mark_root_incomplete();
    }
    let mut out = tree.take_live().ok_or("The scan results are no longer available.")?.into_sorted_tree();
    out.source_note = format!("SSH scan of {} ({})", cfg.target_spec(), remote::mode_note(&result.mode));
    Ok(out)
}

/// Takes a one-shot snapshot of CPU and memory on a Linux SSH host through the system ssh.
/// Superseded by [`remote::RemoteMachine::start_monitor`] (the full monitor on a channel of
/// the scan's session); kept until the UI moves to it.
pub fn sample_remote_linux(cfg: &SshConfig) -> Result<MonitorSample, String> {
    let py = r#"python3 -c '
import json, os, time
def read_cpu():
    with open("/proc/stat") as f:
        lines = [l.split() for l in f if l.startswith("cpu")]
    out = []
    for p in lines:
        vals = [int(x) for x in p[1:9]]
        idle = vals[3] + vals[4]
        tot = sum(vals)
        out.append((tot, idle))
    return out
c1 = read_cpu()
time.sleep(0.25)
c2 = read_cpu()
pcts = []
for (t1, i1), (t2, i2) in zip(c1, c2):
    dt = max(1, t2 - t1)
    di = max(0, i2 - i1)
    pcts.append(round((1.0 - di / dt) * 100.0, 1))
mem = {}
with open("/proc/meminfo") as f:
    for l in f:
        k, v = l.split(":", 1)
        mem[k] = int(v.strip().split()[0]) * 1024
print(json.dumps({
    "host": os.uname().nodename,
    "cpu": pcts[0] if pcts else 0.0,
    "cores": pcts[1:],
    "mem_total": mem.get("MemTotal", 0),
    "mem_avail": mem.get("MemAvailable", 0),
    "mem_cached": mem.get("Cached", 0),
    "swap_total": mem.get("SwapTotal", 0),
    "swap_free": mem.get("SwapFree", 0),
}))
'"#;

    let mut cmd = cfg.base_command();
    cmd.arg(py);
    let output = cmd.output().map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    let v: serde_json::Value =
        serde_json::from_slice(&output.stdout).map_err(|e| e.to_string())?;
    let mem_total = v["mem_total"].as_u64().unwrap_or(0);
    let mem_avail = v["mem_avail"].as_u64().unwrap_or(0);
    let swap_total = v["swap_total"].as_u64().unwrap_or(0);
    let swap_free = v["swap_free"].as_u64().unwrap_or(0);
    let cores: Vec<f32> = v["cores"]
        .as_array()
        .map(|a| a.iter().filter_map(|x| x.as_f64().map(|f| f as f32)).collect())
        .unwrap_or_default();

    let host = v["host"].as_str().unwrap_or(&cfg.host).to_string();
    let cpu = v["cpu"].as_f64().unwrap_or(0.0) as f32;
    Ok(MonitorSample {
        timestamp_ms: chrono::Utc::now().timestamp_millis(),
        host_name: host.clone(),
        os_name: host,
        uptime_secs: 0,
        cpu_brand: "Linux SSH host".into(),
        cpu_pct: cpu,
        cpu_user_pct: cpu * 0.7,
        cpu_kernel_pct: cpu * 0.3,
        per_core: cores,
        mem_total,
        mem_used: mem_total.saturating_sub(mem_avail),
        mem_available: mem_avail,
        mem_cached: v["mem_cached"].as_u64().unwrap_or(0),
        swap_total,
        swap_used: swap_total.saturating_sub(swap_free),
        gpus: Vec::new(),
        net_rx_bps: 0.0,
        net_tx_bps: 0.0,
        interfaces: Vec::<NetIfaceSample>::new(),
        total_process_count: 0,
        processes: Vec::<ProcessSample>::new(),
        ..Default::default()
    })
}
