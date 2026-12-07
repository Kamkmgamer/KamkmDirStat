//! Live system activity monitor (CPU, per-core CPU, memory, swap, GPU via nvidia-smi,
//! network interfaces, and process list with End / Force End actions).

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::process::Command;
use sysinfo::{Networks, Pid, ProcessesToUpdate, Signal, System};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GpuSample {
    pub name: String,
    pub vendor: String,
    pub util_pct: f32,
    pub mem_used_mb: u64,
    pub mem_total_mb: u64,
    pub temp_c: Option<f32>,
    pub power_w: Option<f32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NetIfaceSample {
    pub name: String,
    pub rx_bps: f64,
    pub tx_bps: f64,
    pub total_rx: u64,
    pub total_tx: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProcessSample {
    pub pid: u32,
    pub name: String,
    pub user: String,
    pub cpu_pct: f32,
    pub mem_bytes: u64,
    pub start_time: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MonitorSample {
    pub timestamp_ms: i64,
    pub host_name: String,
    pub os_name: String,
    pub uptime_secs: u64,
    pub cpu_brand: String,
    pub cpu_pct: f32,
    pub cpu_user_pct: f32,
    pub cpu_kernel_pct: f32,
    pub per_core: Vec<f32>,
    pub mem_total: u64,
    pub mem_used: u64,
    pub mem_available: u64,
    pub mem_cached: u64,
    pub swap_total: u64,
    pub swap_used: u64,
    pub gpus: Vec<GpuSample>,
    pub net_rx_bps: f64,
    pub net_tx_bps: f64,
    pub interfaces: Vec<NetIfaceSample>,
    pub total_process_count: usize,
    pub processes: Vec<ProcessSample>,
}

pub const SPARK_LEN: usize = 60;

#[derive(Debug, Clone, Default)]
pub struct MonitorHistoryRing {
    pub cpu: VecDeque<f32>,
    pub mem: VecDeque<f32>,
    pub gpu: VecDeque<f32>,
    pub net_rx: VecDeque<f32>,
    pub net_tx: VecDeque<f32>,
    pub per_core: Vec<VecDeque<f32>>,
}

impl MonitorHistoryRing {
    pub fn push(&mut self, s: &MonitorSample) {
        let push_cap = |q: &mut VecDeque<f32>, v: f32| {
            if q.len() >= SPARK_LEN {
                q.pop_front();
            }
            q.push_back(v);
        };
        push_cap(&mut self.cpu, s.cpu_pct.clamp(0.0, 100.0));
        let mem_pct = if s.mem_total > 0 {
            (s.mem_used as f32 / s.mem_total as f32) * 100.0
        } else {
            0.0
        };
        push_cap(&mut self.mem, mem_pct.clamp(0.0, 100.0));
        let gpu_pct = s
            .gpus
            .iter()
            .map(|g| g.util_pct)
            .fold(0.0f32, f32::max);
        push_cap(&mut self.gpu, gpu_pct.clamp(0.0, 100.0));
        push_cap(&mut self.net_rx, s.net_rx_bps as f32);
        push_cap(&mut self.net_tx, s.net_tx_bps as f32);

        if self.per_core.len() != s.per_core.len() {
            self.per_core = vec![VecDeque::with_capacity(SPARK_LEN); s.per_core.len()];
        }
        for (ring, &val) in self.per_core.iter_mut().zip(s.per_core.iter()) {
            push_cap(ring, val.clamp(0.0, 100.0));
        }
    }
}

pub struct LocalSampler {
    sys: System,
    networks: Networks,
    host_name: String,
    os_name: String,
    cpu_brand: String,
    last_tick: std::time::Instant,
    nvidia_available: Option<bool>,
    #[cfg(windows)]
    last_sys_times: Option<(u64, u64, u64)>,
}

#[cfg(windows)]
fn read_windows_system_times() -> Option<(u64, u64, u64)> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::GetSystemTimes;
    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    unsafe {
        GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)).ok()?;
    }
    let to_u64 = |ft: FILETIME| ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);
    Some((to_u64(idle), to_u64(kernel), to_u64(user)))
}

fn infer_gpu_vendor(name: &str) -> String {
    let low = name.to_ascii_lowercase();
    if low.contains("nvidia") || low.contains("geforce") || low.contains("quadro") || low.contains("rtx") {
        "NVIDIA".into()
    } else if low.contains("amd") || low.contains("radeon") {
        "AMD".into()
    } else if low.contains("intel") {
        "Intel".into()
    } else {
        "—".into()
    }
}

impl LocalSampler {
    pub fn new() -> Self {
        let mut sys = System::new_all();
        sys.refresh_cpu_all();
        let networks = Networks::new_with_refreshed_list();
        let host_name = System::host_name().unwrap_or_else(|| "This PC".into());
        let os_name = System::long_os_version().unwrap_or_else(|| host_name.clone());
        let cpu_brand = sys
            .cpus()
            .first()
            .map(|c| c.brand().trim().to_string())
            .unwrap_or_else(|| "CPU".into());
        Self {
            sys,
            networks,
            host_name,
            os_name,
            cpu_brand,
            last_tick: std::time::Instant::now(),
            nvidia_available: None,
            #[cfg(windows)]
            last_sys_times: read_windows_system_times(),
        }
    }

    pub fn sample(&mut self) -> MonitorSample {
        let now = std::time::Instant::now();
        let dt = now.duration_since(self.last_tick).as_secs_f64().max(0.1);
        self.last_tick = now;

        self.sys.refresh_cpu_all();
        self.sys.refresh_memory();
        self.sys.refresh_processes(ProcessesToUpdate::All, true);
        self.networks.refresh(true);

        #[allow(unused_mut)]
        let mut per_core: Vec<f32> = self.sys.cpus().iter().map(|c| c.cpu_usage()).collect();
        #[allow(unused_mut)]
        let mut cpu_pct = self.sys.global_cpu_usage();
        #[allow(unused_mut)]
        let mut cpu_user_pct = cpu_pct * 0.65;
        #[allow(unused_mut)]
        let mut cpu_kernel_pct = cpu_pct * 0.35;

        #[cfg(windows)]
        if let Some(cur) = read_windows_system_times() {
            if let Some(prev) = self.last_sys_times {
                let d_idle = cur.0.saturating_sub(prev.0) as f64;
                let d_kernel_inc_idle = cur.1.saturating_sub(prev.1) as f64;
                let d_user = cur.2.saturating_sub(prev.2) as f64;
                let total = d_kernel_inc_idle + d_user;
                if total > 0.0 {
                    let d_kernel = (d_kernel_inc_idle - d_idle).max(0.0);
                    let busy = ((total - d_idle) / total * 100.0).clamp(0.0, 100.0) as f32;
                    cpu_user_pct = (d_user / total * 100.0).clamp(0.0, 100.0) as f32;
                    cpu_kernel_pct = (d_kernel / total * 100.0).clamp(0.0, 100.0) as f32;
                    if cpu_pct < 0.05 && busy > 0.05 {
                        cpu_pct = busy;
                    }
                    if per_core.iter().all(|&c| c < 0.05) && busy > 0.05 {
                        for c in &mut per_core {
                            *c = busy;
                        }
                    }
                }
            }
            self.last_sys_times = Some(cur);
        }

        let core_count = per_core.len().max(1) as f32;

        let mem_total = self.sys.total_memory();
        let mem_used = self.sys.used_memory();
        let mem_available = self.sys.available_memory();
        let mem_cached = mem_total
            .saturating_sub(mem_used)
            .min(mem_available);
        let swap_total = self.sys.total_swap();
        let swap_used = self.sys.used_swap();

        let mut net_rx_bps = 0.0;
        let mut net_tx_bps = 0.0;
        let mut interfaces = Vec::new();
        for (name, data) in self.networks.list() {
            let rx = data.received() as f64 / dt;
            let tx = data.transmitted() as f64 / dt;
            net_rx_bps += rx;
            net_tx_bps += tx;
            interfaces.push(NetIfaceSample {
                name: name.clone(),
                rx_bps: rx,
                tx_bps: tx,
                total_rx: data.total_received(),
                total_tx: data.total_transmitted(),
            });
        }
        interfaces.sort_by(|a, b| {
            (b.rx_bps + b.tx_bps)
                .partial_cmp(&(a.rx_bps + a.tx_bps))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| (b.total_rx + b.total_tx).cmp(&(a.total_rx + a.total_tx)))
        });

        let total_process_count = self.sys.processes().len();
        let mut processes: Vec<ProcessSample> = self
            .sys
            .processes()
            .iter()
            .map(|(pid, p)| ProcessSample {
                pid: pid.as_u32(),
                name: p.name().to_string_lossy().to_string(),
                user: p
                    .user_id()
                    .map(|u| u.to_string())
                    .unwrap_or_default(),
                cpu_pct: (p.cpu_usage() / core_count).clamp(0.0, 100.0),
                mem_bytes: p.memory(),
                start_time: p.start_time(),
            })
            .collect();
        processes.sort_by(|a, b| {
            b.mem_bytes
                .cmp(&a.mem_bytes)
                .then_with(|| {
                    b.cpu_pct
                        .partial_cmp(&a.cpu_pct)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        });
        processes.truncate(105);

        let gpus = self.sample_gpus();

        MonitorSample {
            timestamp_ms: chrono::Utc::now().timestamp_millis(),
            host_name: self.host_name.clone(),
            os_name: self.os_name.clone(),
            uptime_secs: System::uptime(),
            cpu_brand: self.cpu_brand.clone(),
            cpu_pct,
            cpu_user_pct,
            cpu_kernel_pct,
            per_core,
            mem_total,
            mem_used,
            mem_available,
            mem_cached,
            swap_total,
            swap_used,
            gpus,
            net_rx_bps,
            net_tx_bps,
            interfaces,
            total_process_count,
            processes,
        }
    }

    fn sample_gpus(&mut self) -> Vec<GpuSample> {
        if self.nvidia_available == Some(false) {
            return Vec::new();
        }
        let mut cmd = Command::new("nvidia-smi");
        cmd.args([
            "--query-gpu=name,utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw",
            "--format=csv,noheader,nounits",
        ]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let Ok(out) = cmd.output() else {
            self.nvidia_available = Some(false);
            return Vec::new();
        };
        if !out.status.success() {
            self.nvidia_available = Some(false);
            return Vec::new();
        }
        self.nvidia_available = Some(true);
        let text = String::from_utf8_lossy(&out.stdout);
        let mut gpus = Vec::new();
        for line in text.lines() {
            let parts: Vec<&str> = line.split(',').map(|s| s.trim()).collect();
            if parts.len() < 4 {
                continue;
            }
            let name = parts[0].to_string();
            let vendor = infer_gpu_vendor(&name);
            gpus.push(GpuSample {
                name,
                vendor,
                util_pct: parts[1].parse::<f32>().unwrap_or(0.0),
                mem_used_mb: parts[2].parse::<u64>().unwrap_or(0),
                mem_total_mb: parts[3].parse::<u64>().unwrap_or(0),
                temp_c: parts.get(4).and_then(|s| s.parse::<f32>().ok()),
                power_w: parts.get(5).and_then(|s| s.parse::<f32>().ok()),
            });
        }
        gpus
    }
}

pub fn end_local_process(pid: u32, force: bool) -> Result<(), String> {
    let my_pid = std::process::id();
    if pid == my_pid || pid <= 4 {
        return Err("Refusing to end a critical system process or KamkmDirStat itself.".into());
    }
    let mut sys = System::new();
    sys.refresh_processes(ProcessesToUpdate::Some(&[Pid::from_u32(pid)]), true);
    let Some(proc) = sys.process(Pid::from_u32(pid)) else {
        return Err(format!("Process {pid} is no longer running."));
    };
    let sig = if force { Signal::Kill } else { Signal::Term };
    if proc.kill_with(sig).unwrap_or(false) {
        Ok(())
    } else if force && proc.kill() {
        Ok(())
    } else {
        Err(format!("Could not stop process {pid}. Try running as administrator."))
    }
}
