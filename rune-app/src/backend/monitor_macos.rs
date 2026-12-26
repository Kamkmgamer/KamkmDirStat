//! The local monitor on macOS (port of internal/monitor/local_darwin.go and gpu_ioreg.go).
//! It reads the same figures Activity Monitor shows: Mach host statistics for CPU and
//! memory, libproc for processes, the routing sysctl for network counters and the
//! IOAccelerator PerformanceStatistics (through ioreg) for GPUs. Administrators are asked
//! for their password to end other users' processes or free the cache with purge.

#![allow(dead_code)]
// libc marks its Mach bindings deprecated in favour of the mach2 crate; they still work.
#![allow(deprecated)]

use super::monitor::{
    ActionHandler, CancelToken, GpuSample, MonitorAction, MonitorHello, MonitorSample, NativeSampler, NetIfaceSample,
    ProcessSample, RunContext, RunError, go_arch, parse_ioreg_gpus, round1, round2, run_native, sum_network,
};
use super::monitor_unix::{SudoFlavor, effective_uid, privilege, run_sudo, user_name};
use std::collections::{HashMap, HashSet};
use std::ffi::{CString, c_void};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const EXITED: &str = "The process had already exited.";

unsafe extern "C" {
    static vm_kernel_page_size: libc::vm_size_t;
}

fn host() -> libc::mach_port_t {
    static HOST: OnceLock<libc::mach_port_t> = OnceLock::new();
    *HOST.get_or_init(|| unsafe { libc::mach_host_self() })
}

fn sysctl_raw(name: &str) -> Option<Vec<u8>> {
    let c = CString::new(name).ok()?;
    let mut size: libc::size_t = 0;
    if unsafe { libc::sysctlbyname(c.as_ptr(), std::ptr::null_mut(), &mut size, std::ptr::null_mut(), 0) } != 0 {
        return None;
    }
    let mut buf = vec![0u8; size];
    if unsafe { libc::sysctlbyname(c.as_ptr(), buf.as_mut_ptr() as *mut c_void, &mut size, std::ptr::null_mut(), 0) } != 0 {
        return None;
    }
    buf.truncate(size);
    Some(buf)
}

fn sysctl_string(name: &str) -> String {
    sysctl_raw(name)
        .map(|b| {
            let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
            String::from_utf8_lossy(&b[..end]).trim().to_string()
        })
        .unwrap_or_default()
}

fn sysctl_value<T: Copy>(name: &str) -> Option<T> {
    let c = CString::new(name).ok()?;
    let mut value = std::mem::MaybeUninit::<T>::zeroed();
    let mut size = std::mem::size_of::<T>();
    let r = unsafe { libc::sysctlbyname(c.as_ptr(), value.as_mut_ptr() as *mut c_void, &mut size, std::ptr::null_mut(), 0) };
    (r == 0 && size == std::mem::size_of::<T>()).then(|| unsafe { value.assume_init() })
}

fn timebase() -> f64 {
    let mut t = libc::mach_timebase_info { numer: 0, denom: 0 };
    if unsafe { libc::mach_timebase_info(&mut t) } != 0 || t.denom == 0 {
        return 1.0;
    }
    t.numer as f64 / t.denom as f64
}

/// User, system, idle and nice ticks for each processor.
fn cpu_ticks() -> Vec<[u64; 4]> {
    let mut count: libc::natural_t = 0;
    let mut info: libc::processor_info_array_t = std::ptr::null_mut();
    let mut n: libc::mach_msg_type_number_t = 0;
    let r = unsafe { libc::host_processor_info(host(), libc::PROCESSOR_CPU_LOAD_INFO, &mut count, &mut info, &mut n) };
    if r != libc::KERN_SUCCESS || info.is_null() {
        return Vec::new();
    }
    let states = libc::CPU_STATE_MAX as usize;
    let values = unsafe { std::slice::from_raw_parts(info, n as usize) };
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count as usize {
        let at = |s: libc::c_int| values.get(i * states + s as usize).map(|&v| v as u32 as u64).unwrap_or(0);
        out.push([at(libc::CPU_STATE_USER), at(libc::CPU_STATE_SYSTEM), at(libc::CPU_STATE_IDLE), at(libc::CPU_STATE_NICE)]);
    }
    unsafe {
        libc::vm_deallocate(
            libc::mach_task_self(),
            info as libc::vm_address_t,
            n as usize * std::mem::size_of::<libc::integer_t>(),
        );
    }
    out
}

#[derive(Default, Clone, Copy)]
struct MacMemory {
    total: u64,
    used: u64,
    available: u64,
    free: u64,
    cached: u64,
    wired: u64,
    compressed: u64,
    swap_total: u64,
    swap_used: u64,
}

/// Memory split as Activity Monitor does: used is app memory plus wired and compressed
/// memory; cached is file-backed and purgeable memory.
fn mac_memory(total: u64) -> MacMemory {
    let mut stats: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    let ok = unsafe {
        libc::host_statistics64(host(), libc::HOST_VM_INFO64, &mut stats as *mut _ as libc::host_info64_t, &mut count)
    } == libc::KERN_SUCCESS;
    let mut m = MacMemory { total, ..Default::default() };
    if let Some(swap) = sysctl_value::<libc::xsw_usage>("vm.swapusage") {
        m.swap_total = swap.xsu_total;
        m.swap_used = swap.xsu_used;
    }
    if !ok {
        m.available = total;
        return m;
    }
    let page = unsafe { vm_kernel_page_size } as u64;
    let (free, wired, speculative, compressor, purgeable, external, internal) = (
        stats.free_count as u64,
        stats.wire_count as u64,
        stats.speculative_count as u64,
        stats.compressor_page_count as u64,
        stats.purgeable_count as u64,
        stats.external_page_count as u64,
        stats.internal_page_count as u64,
    );
    let used = ((internal - purgeable.min(internal) + wired + compressor) * page).min(total);
    let cached = (external + purgeable) * page;
    m.used = used;
    m.available = total - used;
    m.free = ((free + speculative) * page).min(total - used);
    m.cached = cached.min(total - used);
    m.wired = wired * page;
    m.compressed = compressor * page;
    m
}

struct BsdInfo {
    ppid: u32,
    uid: u32,
    name: String,
    start_ms: u64,
}

fn c_name(chars: &[libc::c_char]) -> String {
    let bytes: Vec<u8> = chars.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn bsd_info(pid: i32) -> Option<BsdInfo> {
    let mut bi: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let n = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, &mut bi as *mut _ as *mut c_void, size) };
    if n != size {
        return None;
    }
    let name = if bi.pbi_name[0] != 0 { c_name(&bi.pbi_name) } else { c_name(&bi.pbi_comm) };
    Some(BsdInfo {
        ppid: bi.pbi_ppid,
        uid: bi.pbi_uid,
        name,
        start_ms: bi.pbi_start_tvsec * 1000 + bi.pbi_start_tvusec / 1000,
    })
}

/// CPU time in nanoseconds and the memory footprint. Other users' processes need root;
/// for them this is None.
fn rusage(pid: i32, timebase: f64) -> Option<(u64, u64)> {
    let mut ri: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, &mut ri as *mut _ as *mut libc::rusage_info_t) };
    if r != 0 {
        return None;
    }
    Some((((ri.ri_user_time + ri.ri_system_time) as f64 * timebase) as u64, ri.ri_phys_footprint))
}

fn list_pids_into(buf: &mut Vec<libc::c_int>) -> usize {
    if buf.len() < 16384 {
        buf.resize(16384, 0);
    }
    let n = unsafe {
        libc::proc_listallpids(
            buf.as_mut_ptr() as *mut c_void,
            (buf.len() * std::mem::size_of::<libc::c_int>()) as libc::c_int,
        )
    };
    n.clamp(0, buf.len() as libc::c_int) as usize
}

fn pid_path(pid: i32) -> String {
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr() as *mut c_void, buf.len() as u32) };
    if n <= 0 {
        return String::new();
    }
    String::from_utf8_lossy(&buf[..n as usize]).into_owned()
}

/// 64-bit traffic counters of interfaces that are up.
fn interface_counters_into(buf: &mut Vec<u8>) -> Vec<(String, u64, u64)> {
    let mut mib = [libc::CTL_NET, libc::PF_ROUTE, 0, 0, libc::NET_RT_IFLIST2, 0];
    let mut len: libc::size_t = 0;
    let r = unsafe { libc::sysctl(mib.as_mut_ptr(), 6, std::ptr::null_mut(), &mut len, std::ptr::null_mut(), 0) };
    if r < 0 || len == 0 {
        return Vec::new();
    }
    if buf.len() < len {
        buf.resize(len, 0);
    }
    if unsafe { libc::sysctl(mib.as_mut_ptr(), 6, buf.as_mut_ptr() as *mut c_void, &mut len, std::ptr::null_mut(), 0) } < 0 {
        return Vec::new();
    }
    let slice = &buf[..len.min(buf.len())];
    let mut out = Vec::new();
    let mut p = 0usize;
    while p + std::mem::size_of::<libc::if_msghdr>() <= slice.len() {
        let hdr: libc::if_msghdr = unsafe { std::ptr::read_unaligned(slice.as_ptr().add(p) as *const libc::if_msghdr) };
        if hdr.ifm_msglen == 0 {
            break;
        }
        if hdr.ifm_type as libc::c_int == libc::RTM_IFINFO2 && p + std::mem::size_of::<libc::if_msghdr2>() <= slice.len() {
            let m: libc::if_msghdr2 = unsafe { std::ptr::read_unaligned(slice.as_ptr().add(p) as *const libc::if_msghdr2) };
            if m.ifm_flags & libc::IFF_UP != 0 && m.ifm_flags & libc::IFF_LOOPBACK == 0 {
                let mut name = [0 as libc::c_char; libc::IFNAMSIZ];
                if !unsafe { libc::if_indextoname(m.ifm_index as libc::c_uint, name.as_mut_ptr()) }.is_null() {
                    out.push((c_name(&name), m.ifm_data.ifi_ibytes, m.ifm_data.ifi_obytes));
                }
            }
        }
        p += hdr.ifm_msglen as usize;
    }
    out
}

fn mac_privilege() -> &'static str {
    static LEVEL: OnceLock<String> = OnceLock::new();
    LEVEL.get_or_init(|| privilege(&["admin"], false))
}

/// The start time token samples report for a process: milliseconds since 1970.
pub fn process_start(pid: u32) -> Option<u64> {
    bsd_info(pid as i32).map(|b| b.start_ms)
}

/// Reads GPU use from the IOAccelerator statistics that ioreg lists, every two seconds in
/// the background because ioreg takes a moment to run.
struct MacGpu {
    latest: Arc<Mutex<(Vec<GpuSample>, String)>>,
    stop: CancelToken,
}

impl MacGpu {
    fn new(model: String) -> Self {
        let g = MacGpu {
            latest: Arc::new(Mutex::new((Vec::new(), "Reading GPU statistics…".into()))),
            stop: CancelToken::new(),
        };
        let (latest, stop) = (g.latest.clone(), g.stop.clone());
        let _ = std::thread::Builder::new().name("ioreg".into()).spawn(move || {
            loop {
                let reading = read_ioreg(&model, &stop);
                *latest.lock().unwrap() = reading;
                if !stop.sleep(Duration::from_secs(2)) {
                    return;
                }
            }
        });
        g
    }

    fn latest(&self) -> (Vec<GpuSample>, String) {
        self.latest.lock().unwrap().clone()
    }
}

impl Drop for MacGpu {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

fn read_ioreg(model: &str, stop: &CancelToken) -> (Vec<GpuSample>, String) {
    let unavailable = || (Vec::new(), "GPU statistics are unavailable: ioreg could not be run.".to_string());
    let Ok(mut child) = std::process::Command::new("/usr/sbin/ioreg")
        .args(["-r", "-d", "1", "-w", "0", "-c", "IOAccelerator"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return unavailable();
    };
    let mut stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(s) = stdout.as_mut() {
            let _ = std::io::Read::read_to_string(s, &mut text);
        }
        text
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) if Instant::now() < deadline && stop.sleep(Duration::from_millis(20)) => {}
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return unavailable();
            }
        }
    }
    let text = reader.join().unwrap_or_default();
    parse_ioreg_gpus(&text, model)
}

/// Samples this Mac.
pub struct MacSampler {
    privilege: String,
    me: u32,
    timebase: f64,
    mem_total: u64,
    boot_secs: Option<f64>,
    host: String,
    system: String,
    cpu_model: String,
    last: Option<Instant>,
    cores: Vec<[u64; 4]>,
    cpu_times: HashMap<(i32, u64), u64>,
    users: HashMap<u32, String>,
    paths: HashMap<(i32, u64), String>,
    network: HashMap<String, (u64, u64)>,
    pid_buf: Vec<libc::c_int>,
    iface_buf: Vec<u8>,
    gpu: MacGpu,
}

impl Default for MacSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl MacSampler {
    pub fn new() -> Self {
        let cpu_model = sysctl_string("machdep.cpu.brand_string");
        let mem_total: u64 = sysctl_value("hw.memsize").unwrap_or(0);
        let boot_secs = sysctl_value::<libc::timeval>("kern.boottime")
            .map(|boot| boot.tv_sec as f64 + boot.tv_usec as f64 / 1e6);
        MacSampler {
            privilege: mac_privilege().to_string(),
            me: effective_uid(),
            timebase: timebase(),
            mem_total,
            boot_secs,
            host: sysinfo::System::host_name().unwrap_or_default(),
            system: format!("macOS {}", sysctl_string("kern.osproductversion")).trim().to_string(),
            cpu_model: cpu_model.clone(),
            last: None,
            cores: Vec::new(),
            cpu_times: HashMap::new(),
            users: HashMap::new(),
            paths: HashMap::new(),
            network: HashMap::new(),
            pid_buf: Vec::new(),
            iface_buf: Vec::new(),
            gpu: MacGpu::new(cpu_model),
        }
    }

    fn user(&mut self, uid: u32) -> String {
        self.users.entry(uid).or_insert_with(|| user_name(uid)).clone()
    }

    pub fn hello(&self) -> MonitorHello {
        MonitorHello {
            platform: "darwin".into(),
            privilege: self.privilege.clone(),
            user: user_name(self.me),
            host: self.host.clone(),
            system: self.system.clone(),
            machine: go_arch().into(),
            cpu_model: self.cpu_model.clone(),
        }
    }

    fn processes(&mut self, elapsed: f64, cores: usize, total_memory: u64) -> Vec<ProcessSample> {
        let me = std::process::id() as i32;
        let mut pid_buf = std::mem::take(&mut self.pid_buf);
        let pid_count = list_pids_into(&mut pid_buf);
        let mut seen = HashSet::with_capacity(pid_count);
        let mut rows = Vec::with_capacity(pid_count);
        for &pid in &pid_buf[..pid_count] {
            let Some(b) = bsd_info(pid) else { continue };
            let key = (pid, b.start_ms);
            seen.insert(key);
            let (mut cpu, mut mem) = (0.0, 0u64);
            if let Some((cpu_now, footprint)) = rusage(pid, self.timebase) {
                mem = footprint;
                if let Some(&previous) = self.cpu_times.get(&key) {
                    if elapsed > 0.0 && cpu_now >= previous {
                        cpu = 100.0 * (cpu_now - previous) as f64 / (elapsed * 1e9 * cores as f64);
                    }
                }
                self.cpu_times.insert(key, cpu_now);
            }
            let name = if pid == 0 { "kernel_task".to_string() } else { b.name };
            let user = self.user(b.uid);
            rows.push(ProcessSample {
                io_bps: None,
                pid: pid as u32,
                name,
                user,
                cpu_pct: round2(cpu) as f32,
                mem_bytes: mem,
                start_time: b.start_ms,
                ppid: b.ppid,
                own: b.uid == self.me,
                mem_pct: round2(100.0 * mem as f64 / total_memory.max(1) as f64) as f32,
                kernel: pid == 0,
                protected: pid <= 1 || pid == me,
                cmd: self.paths.entry(key).or_insert_with(|| pid_path(pid)).clone(),
            });
        }
        self.pid_buf = pid_buf;
        self.cpu_times.retain(|k, _| seen.contains(k));
        self.paths.retain(|k, _| seen.contains(k));
        rows.sort_by(|a, b| b.cpu_pct.total_cmp(&a.cpu_pct).then_with(|| b.mem_bytes.cmp(&a.mem_bytes)));
        rows
    }

    fn interfaces(&mut self, elapsed: f64) -> Vec<NetIfaceSample> {
        let mut current = HashMap::new();
        let mut out = Vec::new();
        let counters = interface_counters_into(&mut self.iface_buf);
        for (name, rx, tx) in counters {
            if rx + tx == 0 {
                continue; // virtual interfaces that have never carried traffic
            }
            let (mut rx_rate, mut tx_rate) = (0.0, 0.0);
            if let Some(&(old_rx, old_tx)) = self.network.get(&name) {
                if elapsed > 0.0 {
                    if rx >= old_rx {
                        rx_rate = (rx - old_rx) as f64 / elapsed;
                    }
                    if tx >= old_tx {
                        tx_rate = (tx - old_tx) as f64 / elapsed;
                    }
                }
            }
            current.insert(name.clone(), (rx, tx));
            out.push(NetIfaceSample { name, rx_bps: rx_rate, tx_bps: tx_rate, total_rx: rx, total_tx: tx });
        }
        self.network = current;
        out
    }

    pub fn sample(&mut self) -> MonitorSample {
        let now = Instant::now();
        let first = self.last.is_none();
        let elapsed = self.last.map(|l| now.duration_since(l).as_secs_f64()).unwrap_or(0.0);
        self.last = Some(now);

        let cores = cpu_ticks();
        let mut core_use = vec![0.0f32; cores.len()];
        let (mut d_user, mut d_system, mut d_idle, mut d_total) = (0u64, 0u64, 0u64, 0u64);
        let pct = |part: u64, whole: u64| if whole == 0 { 0.0 } else { (100.0 * part as f64 / whole as f64).min(100.0) };
        for (i, c) in cores.iter().enumerate() {
            let Some(p) = self.cores.get(i).filter(|_| !first) else { continue };
            let d = [0, 1, 2, 3].map(|j| c[j].wrapping_sub(p[j]) & 0xffff_ffff);
            let total = d[0] + d[1] + d[2] + d[3];
            d_user += d[0] + d[3];
            d_system += d[1];
            d_idle += d[2];
            d_total += total;
            core_use[i] = round1(100.0 - pct(d[2], total)) as f32;
        }
        self.cores = cores;

        let m = mac_memory(self.mem_total);
        let core_count = core_use.len().max(1);
        let mut s = MonitorSample {
            timestamp_ms: chrono::Utc::now().timestamp_millis(),
            host_name: self.host.clone(),
            os_name: self.system.clone(),
            cpu_brand: self.cpu_model.clone(),
            cpu_pct: if d_total == 0 { 0.0 } else { round1(100.0 - pct(d_idle, d_total)) as f32 },
            cpu_user_pct: round1(pct(d_user, d_total)) as f32,
            cpu_kernel_pct: round1(pct(d_system, d_total)) as f32,
            per_core: core_use,
            mem_total: m.total,
            mem_used: m.used,
            mem_available: m.available,
            mem_free: m.free,
            mem_cached: m.cached,
            mem_wired: Some(m.wired),
            mem_compressed: Some(m.compressed),
            swap_total: m.swap_total,
            swap_used: m.swap_used,
            processes_complete: true,
            ..Default::default()
        };
        s.processes = self.processes(elapsed, core_count, m.total);
        s.total_process_count = s.processes.len();
        let mut load = [0f64; 3];
        if unsafe { libc::getloadavg(load.as_mut_ptr(), 3) } == 3 {
            s.load_avg = load.to_vec();
        }
        if let Some(boot_secs) = self.boot_secs {
            let now_secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            s.uptime_secs = (now_secs - boot_secs).max(0.0) as u64;
        }
        let (gpus, note) = self.gpu.latest();
        s.gpus = gpus;
        s.gpu_note = note;
        s.interfaces = self.interfaces(elapsed);
        sum_network(&mut s);
        s
    }
}

impl NativeSampler for MacSampler {
    fn hello(&self) -> MonitorHello {
        MacSampler::hello(self)
    }
    fn sample(&mut self) -> MonitorSample {
        MacSampler::sample(self)
    }
    fn handler(&self) -> ActionHandler {
        let level = self.privilege.clone();
        Box::new(move |a: &MonitorAction| match a.kind.as_str() {
            "kill" => end_process_as(a, &level),
            "dropcaches" => purge_as(a, &level),
            _ => Err("Unknown request.".into()),
        })
    }
}

/// Runs the local monitor of this Mac.
pub fn run_local(ctx: &RunContext) -> Result<(), RunError> {
    run_native(ctx, MacSampler::new())
}

/// Ends a process as the monitor's End and Force end do.
pub fn end_process(a: &MonitorAction) -> Result<String, String> {
    end_process_as(a, mac_privilege())
}

/// Frees the cache with purge (needs an administrator account).
pub fn purge(a: &MonitorAction) -> Result<String, String> {
    purge_as(a, mac_privilege())
}

fn end_process_as(a: &MonitorAction, level: &str) -> Result<String, String> {
    let sig = match a.signal.as_str() {
        "TERM" => libc::SIGTERM,
        "KILL" => libc::SIGKILL,
        _ => return Err("Invalid request to end a process.".into()),
    };
    if a.pid <= 1 || a.pid == std::process::id() as i64 || a.pid > i32::MAX as i64 {
        return Err("This process is part of macOS or of this app and cannot be ended here.".into());
    }
    let pid = a.pid as i32;
    let Some(b) = bsd_info(pid).filter(|b| b.start_ms as i64 == a.start) else {
        return Ok(EXITED.into());
    };
    let label = format!("{} (PID {pid})", b.name);
    let verb = if sig == libc::SIGTERM { format!("Asked {label} to end.") } else { format!("Force-ended {label}.") };
    if unsafe { libc::kill(pid, sig) } == 0 {
        return Ok(verb);
    }
    let errno = std::io::Error::last_os_error().raw_os_error();
    if errno == Some(libc::ESRCH) {
        return Ok(EXITED.into());
    }
    if errno != Some(libc::EPERM) || level == "none" {
        return Err(format!("You can only end your own processes. Use an administrator account to end {label}."));
    }
    run_sudo(level, &["/bin/kill", "-s", &a.signal, &pid.to_string()], &a.password, SudoFlavor::Mac)?;
    Ok(verb)
}

fn purge_as(a: &MonitorAction, level: &str) -> Result<String, String> {
    if level == "none" {
        return Err("Freeing the cache needs an administrator account.".into());
    }
    let total: u64 = sysctl_value("hw.memsize").unwrap_or(0);
    let before = mac_memory(total).cached;
    run_sudo(level, &["/usr/sbin/purge"], &a.password, SudoFlavor::Mac)?;
    let freed = before.saturating_sub(mac_memory(total).cached);
    Ok(format!("Cache freed. About {} MiB of cached memory was released.", freed >> 20))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::monitor::{MonitorSession, MonitorStatus, MonitorTarget};

    fn wait_status(session: &MonitorSession, what: &str, done: impl Fn(&MonitorStatus) -> bool) -> MonitorStatus {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let s = session.status();
            if done(&s) {
                return s;
            }
            assert!(s.running, "monitor stopped: {:?}", s.error);
            assert!(Instant::now() < deadline, "timed out waiting for {what}: {s:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn local_monitor_samples_and_ends_process() {
        let session = MonitorSession::new();
        session.start(MonitorTarget::local());
        let s = wait_status(&session, "two samples", |s| s.seq >= 2);
        let hello = s.hello.clone().unwrap();
        assert!(hello.platform == "darwin" && !hello.user.is_empty() && !hello.privilege.is_empty(), "{hello:?}");
        let sample = s.sample.clone().unwrap();
        assert!(!sample.per_core.is_empty() && (0.0..=100.0).contains(&sample.cpu_pct));
        assert!(sample.mem_total > 0 && sample.mem_used > 0 && sample.mem_used <= sample.mem_total);
        assert!(sample.total_process_count >= 3 && !sample.processes.is_empty());

        let mut victim = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        let start = process_start(victim.id()).unwrap();
        session.action(MonitorAction::end_process(1, victim.id(), start + 1, false, None)).unwrap();
        session.action(MonitorAction::end_process(2, victim.id(), start, false, None)).unwrap();
        let s = wait_status(&session, "both results", |s| s.result(1).is_some() && s.result(2).is_some());
        assert!(s.result(1).unwrap().message.contains("already exited"));
        assert!(s.result(2).unwrap().ok, "{:?}", s.result(2));
        let deadline = Instant::now() + Duration::from_secs(10);
        while victim.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "process still running after End");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn protected_processes_are_refused() {
        let a = MonitorAction::end_process(1, 1, 0, true, None);
        assert!(end_process(&a).unwrap_err().contains("part of macOS"));
    }
}
