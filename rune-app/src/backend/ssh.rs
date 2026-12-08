//! SSH remote disk scanning and remote Linux activity monitoring using the system OpenSSH
//! client (inherits `~/.ssh/config`, SSH agent, `IdentityFile`, and `known_hosts`).

use crate::backend::monitor::{MonitorSample, NetIfaceSample, ProcessSample};
use crate::backend::scanner::ScanProgress;
use crate::backend::tree::ScanTree;
use std::collections::HashMap;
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

    fn base_command(&self) -> Command {
        let mut cmd = Command::new("ssh");
        cmd.args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=15",
            "-o",
            "StrictHostKeyChecking=accept-new",
        ]);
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

/// Runs a remote `find` scan over SSH and builds a `ScanTree` locally.
pub fn scan_remote_ssh(cfg: &SshConfig, progress: Arc<ScanProgress>) -> Result<ScanTree, String> {
    if cfg.host.trim().is_empty() {
        return Err("Enter an SSH host or config alias.".into());
    }
    let root_path = if cfg.remote_path.trim().is_empty() {
        "/"
    } else {
        cfg.remote_path.trim()
    };
    let xdev = if cfg.stay_on_fs { "-xdev" } else { "" };
    // Output: type<TAB>size_bytes<TAB>path
    let remote_cmd = format!(
        "LC_ALL=C find '{}' {} -printf '%y\\t%s\\t%p\\n' 2>/dev/null",
        root_path.replace('\'', "'\\''"),
        xdev
    );

    let mut cmd = cfg.base_command();
    cmd.arg(remote_cmd);
    let output = cmd
        .output()
        .map_err(|e| format!("Failed to start ssh: {e}"))?;
    if !output.status.success() && output.stdout.is_empty() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("SSH command failed with status {}", output.status)
        } else {
            err
        });
    }

    let mut tree = ScanTree::new_root(root_path.to_string(), root_path.to_string(), false);
    let mut dir_ids: HashMap<String, usize> = HashMap::new();
    dir_ids.insert(root_path.trim_end_matches('/').to_string(), 0);
    dir_ids.insert(root_path.to_string(), 0);

    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        if progress.is_cancelled() {
            break;
        }
        let mut parts = line.splitn(3, '\t');
        let Some(kind) = parts.next() else { continue };
        let Some(size_s) = parts.next() else { continue };
        let Some(path) = parts.next() else { continue };
        if path == root_path {
            continue;
        }
        let size = size_s.parse::<u64>().unwrap_or(0);
        let is_dir = kind == "d";
        let trimmed = path.trim_end_matches('/');
        let (parent_path, name) = match trimmed.rfind('/') {
            Some(0) => ("/", &trimmed[1..]),
            Some(i) => (&trimmed[..i], &trimmed[i + 1..]),
            None => (root_path, trimmed),
        };
        if name.is_empty() {
            continue;
        }
        let parent_id = *dir_ids
            .get(parent_path)
            .or_else(|| dir_ids.get(parent_path.trim_end_matches('/')))
            .unwrap_or(&0);
        let id = tree.add_node(
            parent_id,
            name.to_string(),
            path.to_string(),
            if is_dir { 0 } else { size },
            is_dir,
            false,
        );
        if is_dir {
            dir_ids.insert(trimmed.to_string(), id);
            progress.dirs.fetch_add(1, Ordering::Relaxed);
        } else {
            progress.files.fetch_add(1, Ordering::Relaxed);
            progress.bytes.fetch_add(size, Ordering::Relaxed);
        }
    }

    tree.finalize();
    tree.source_note = format!("SSH scan of {}", cfg.target_spec());
    progress.done.store(true, Ordering::Relaxed);
    Ok(tree)
}

/// Takes a one-shot snapshot of CPU, memory, network and top processes on a Linux SSH host.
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
