//! The local monitor on Windows (port of internal/monitor/local_windows.go). It samples
//! this PC with the same system queries Task Manager uses. Running as administrator
//! stands in for root: it allows ending other users' processes and clearing the standby
//! cache.

#![allow(dead_code)]

use super::monitor::{
    ActionHandler, GpuSample, MonitorAction, MonitorHello, MonitorSample, NativeSampler, NetIfaceSample, ProcessSample,
    RunContext, RunError, go_arch, round1, round2, run_native, sum_network,
};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Wdk::System::SystemInformation::{NtQuerySystemInformation, SYSTEM_INFORMATION_CLASS};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_BUFFER_OVERFLOW, ERROR_INVALID_PARAMETER, FILETIME, HANDLE, HLOCAL, HWND,
    LPARAM, LUID, LocalFree, NTSTATUS, WPARAM,
};
use windows::core::{BOOL, PCWSTR, PWSTR, w};

const SYSTEM_PROCESS_INFORMATION: i32 = 5;
const SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION: i32 = 8;
const SYSTEM_MEMORY_LIST_INFORMATION: i32 = 80;
const MEMORY_FLUSH_MODIFIED_LIST: u32 = 3;
const MEMORY_PURGE_STANDBY_LIST: u32 = 4;
const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004u32 as i32;
const WM_CLOSE: u32 = 0x0010;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const EXITED: &str = "The process had already exited.";

const CRITICAL_PROCESS_NAMES: [&str; 11] = [
    "system",
    "registry",
    "memory compression",
    "secure system",
    "smss.exe",
    "csrss.exe",
    "wininit.exe",
    "services.exe",
    "lsass.exe",
    "winlogon.exe",
    "lsaiso.exe",
];

fn is_critical(name: &str) -> bool {
    CRITICAL_PROCESS_NAMES.contains(&name.to_lowercase().as_str())
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct ProcessorTimes {
    idle: i64,
    kernel: i64, // includes idle time
    user: i64,
    dpc: i64,
    interrupt: i64,
    count: u32,
    _pad: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct MemoryLists {
    zero: usize,
    free: usize,
    modified: usize,
    modified_no_write: usize,
    bad: usize,
    by_priority: [usize; 8],
    repurposed: [usize; 8],
    modified_page_file: usize,
}

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *const u16,
}

/// The start of SYSTEM_PROCESS_INFORMATION with the fields that are documented only as
/// reserved.
#[repr(C)]
struct SystemProcessInfo {
    next_entry_offset: u32,
    number_of_threads: u32,
    working_set_private_size: i64,
    hard_fault_count: u32,
    number_of_threads_high_watermark: u32,
    cycle_time: u64,
    create_time: i64,
    user_time: i64,
    kernel_time: i64,
    image_name: UnicodeString,
    base_priority: i32,
    unique_process_id: usize,
    inherited_from_unique_process_id: usize,
}

fn nt_query(class: i32, buf: *mut c_void, len: u32, size: &mut u32) -> i32 {
    unsafe { NtQuerySystemInformation(SYSTEM_INFORMATION_CLASS(class), buf, len, size).0 }
}

fn nt_message(status: i32) -> String {
    NTSTATUS(status).to_hresult().message()
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn filetime(ft: FILETIME) -> i64 {
    ((ft.dwHighDateTime as i64) << 32) | ft.dwLowDateTime as i64
}

/// Closes a handle when dropped.
struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn percent(part: i64, whole: i64) -> f64 {
    if whole <= 0 {
        return 0.0;
    }
    (100.0 * part as f64 / whole as f64).clamp(0.0, 100.0)
}

// ---- Registry, tokens and privileges ----

fn reg_string(subkey: &str, value: &str) -> Option<String> {
    use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    let (k, v) = (wide(subkey), wide(value));
    let mut buf = vec![0u16; 512];
    let mut size = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(k.as_ptr()),
            PCWSTR(v.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut c_void),
            Some(&mut size),
        )
    };
    if r.is_err() {
        return None;
    }
    Some(from_wide(&buf[..(size as usize / 2).min(buf.len())]))
}

fn windows_version() -> String {
    let key = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    let mut name = reg_string(key, "ProductName").unwrap_or_else(|| "Windows".into());
    if let Some(display) = reg_string(key, "DisplayVersion") {
        name = format!("{name} {display}");
    }
    let build: u32 = reg_string(key, "CurrentBuildNumber")
        .or_else(|| reg_string(key, "CurrentBuild"))
        .and_then(|b| b.trim().parse().ok())
        .unwrap_or(0);
    // Windows 11 still reports "Windows 10" as its product name.
    if build >= 22000 {
        name = name.replacen("Windows 10", "Windows 11", 1);
    }
    format!("{name} (build {build})")
}

fn cpu_model() -> String {
    reg_string(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0", "ProcessorNameString")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn open_token(process: HANDLE, access: windows::Win32::Security::TOKEN_ACCESS_MASK) -> Option<Handle> {
    use windows::Win32::System::Threading::OpenProcessToken;
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(process, access, &mut token).ok()? };
    Some(Handle(token))
}

fn current_process() -> HANDLE {
    unsafe { windows::Win32::System::Threading::GetCurrentProcess() }
}

/// Whether this app runs as administrator.
pub fn is_elevated() -> bool {
    use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
    let Some(token) = open_token(current_process(), TOKEN_QUERY) else {
        return false;
    };
    let mut elevation = TOKEN_ELEVATION::default();
    let mut size = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        )
    };
    ok.is_ok() && elevation.TokenIsElevated != 0
}

fn enable_privilege(name: &str) {
    use windows::Win32::Security::{
        AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES,
        TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    let Some(token) = open_token(current_process(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY) else {
        return;
    };
    let mut luid = LUID::default();
    let n = wide(name);
    if unsafe { LookupPrivilegeValueW(PCWSTR::null(), PCWSTR(n.as_ptr()), &mut luid) }.is_err() {
        return;
    }
    let tp = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }],
    };
    unsafe {
        let _ = AdjustTokenPrivileges(token.0, false, Some(&tp), 0, None, None);
    }
}

fn enable_admin_privileges() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        enable_privilege("SeDebugPrivilege");
        enable_privilege("SeProfileSingleProcessPrivilege");
    });
}

/// The SID string and account name of a token's user. Names are cached by SID.
fn token_user(token: &Handle, names: &mut HashMap<String, String>) -> Option<(String, String)> {
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{GetTokenInformation, LookupAccountSidW, SID_NAME_USE, TOKEN_USER, TokenUser};
    let mut size = 0u32;
    unsafe {
        let _ = GetTokenInformation(token.0, TokenUser, None, 0, &mut size);
    }
    if size == 0 {
        return None;
    }
    let mut buf = vec![0u64; (size as usize).div_ceil(8)];
    unsafe {
        GetTokenInformation(token.0, TokenUser, Some(buf.as_mut_ptr() as *mut c_void), size, &mut size).ok()?;
    }
    let user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
    let sid = user.User.Sid;
    let mut text = PWSTR::null();
    unsafe { ConvertSidToStringSidW(sid, &mut text).ok()? };
    let key = unsafe { text.to_string().unwrap_or_default() };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(text.0 as *mut c_void)));
    }
    if let Some(name) = names.get(&key) {
        return Some((key.clone(), name.clone()));
    }
    let mut name = vec![0u16; 256];
    let mut domain = vec![0u16; 256];
    let (mut name_len, mut domain_len) = (name.len() as u32, domain.len() as u32);
    let mut use_ = SID_NAME_USE::default();
    let found = unsafe {
        LookupAccountSidW(
            PCWSTR::null(),
            sid,
            Some(PWSTR(name.as_mut_ptr())),
            &mut name_len,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_len,
            &mut use_,
        )
    };
    let account = if found.is_ok() { from_wide(&name) } else { key.clone() };
    names.insert(key.clone(), account.clone());
    Some((key, account))
}

// ---- System queries ----

fn read_processor_times() -> Vec<ProcessorTimes> {
    let mut buf = vec![ProcessorTimes::default(); 256];
    let mut size = 0u32;
    let len = (buf.len() * std::mem::size_of::<ProcessorTimes>()) as u32;
    if nt_query(SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION, buf.as_mut_ptr() as *mut c_void, len, &mut size) < 0 {
        return Vec::new();
    }
    buf.truncate((size as usize / std::mem::size_of::<ProcessorTimes>()).min(buf.len()));
    buf
}

fn read_memory_lists() -> Option<MemoryLists> {
    let mut lists = MemoryLists::default();
    let mut size = 0u32;
    let status = nt_query(
        SYSTEM_MEMORY_LIST_INFORMATION,
        &mut lists as *mut _ as *mut c_void,
        std::mem::size_of::<MemoryLists>() as u32,
        &mut size,
    );
    (status >= 0).then_some(lists)
}

/// Memory as Task Manager reports it: cached is the standby list, free is the free and
/// zeroed lists, and dirty is the modified list waiting to be written.
fn read_memory(s: &mut MonitorSample) {
    use windows::Win32::System::ProcessStatus::{K32GetPerformanceInfo, PERFORMANCE_INFORMATION};
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    unsafe {
        let _ = GlobalMemoryStatusEx(&mut status);
    }
    let mut perf = PERFORMANCE_INFORMATION { cb: std::mem::size_of::<PERFORMANCE_INFORMATION>() as u32, ..Default::default() };
    unsafe {
        let _ = K32GetPerformanceInfo(&mut perf, perf.cb);
    }
    let page = if perf.PageSize == 0 { 4096 } else { perf.PageSize as u64 };
    let (total, available) = (status.ullTotalPhys, status.ullAvailPhys);
    s.mem_total = total;
    s.mem_available = available;
    s.mem_used = total.saturating_sub(available);
    s.mem_free = available;
    s.commit_used = Some(perf.CommitTotal as u64 * page);
    s.commit_limit = Some(perf.CommitLimit as u64 * page);
    // The page file beyond physical memory, as the earlier sysinfo sampler reported it.
    s.swap_total = status.ullTotalPageFile.saturating_sub(total);
    s.swap_used = (status.ullTotalPageFile.saturating_sub(status.ullAvailPageFile))
        .saturating_sub(s.mem_used)
        .min(s.swap_total);
    if let Some(lists) = read_memory_lists() {
        let standby: usize = lists.by_priority.iter().sum();
        s.mem_cached = standby as u64 * page;
        s.mem_free = (lists.free + lists.zero) as u64 * page;
        s.mem_dirty = lists.modified as u64 * page;
    } else {
        // The memory lists need administrator rights; the system cache is the closest figure.
        s.mem_cached = perf.SystemCache as u64 * page;
    }
}

#[derive(Clone)]
struct LocalProcess {
    pid: u32,
    created: i64,
    ppid: u32,
    name: String,
    cpu: f64,
    private: i64,
}

fn read_process_list(buf: &mut Vec<u64>) -> Vec<LocalProcess> {
    if buf.is_empty() {
        buf.resize((1 << 20) / 8, 0);
    }
    loop {
        let mut size = 0u32;
        let bytes = (buf.len() * 8) as u32;
        let status = nt_query(SYSTEM_PROCESS_INFORMATION, buf.as_mut_ptr() as *mut c_void, bytes, &mut size);
        if status == STATUS_INFO_LENGTH_MISMATCH && (bytes as usize) < (64 << 20) {
            let want = (size as usize).max(bytes as usize) * 2;
            buf.resize(want.div_ceil(8), 0);
            continue;
        }
        if status < 0 {
            return Vec::new();
        }
        break;
    }
    let total = buf.len() * 8;
    let base = buf.as_ptr() as *const u8;
    let mut list = Vec::new();
    let mut offset = 0usize;
    while offset + std::mem::size_of::<SystemProcessInfo>() <= total {
        let p = unsafe { &*(base.add(offset) as *const SystemProcessInfo) };
        let pid = p.unique_process_id as u32;
        if pid != 0 {
            // 0 is the idle process
            let mut name = String::new();
            if !p.image_name.buffer.is_null() && p.image_name.length > 0 {
                let chars = unsafe { std::slice::from_raw_parts(p.image_name.buffer, p.image_name.length as usize / 2) };
                name = String::from_utf16_lossy(chars);
            }
            if pid == 4 && name.is_empty() {
                name = "System".into();
            }
            list.push(LocalProcess {
                pid,
                created: p.create_time,
                ppid: p.inherited_from_unique_process_id as u32,
                name,
                cpu: (p.user_time + p.kernel_time) as f64,
                private: p.working_set_private_size,
            });
        }
        if p.next_entry_offset == 0 {
            break;
        }
        offset += p.next_entry_offset as usize;
    }
    list
}

/// This app and the WebView2 processes that draw its window, if any.
fn app_processes(list: &[LocalProcess]) -> HashSet<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for p in list {
        if p.ppid != p.pid && p.name.eq_ignore_ascii_case("msedgewebview2.exe") {
            children.entry(p.ppid).or_default().push(p.pid);
        }
    }
    let mut mine = HashSet::new();
    let mut queue = vec![std::process::id()];
    while let Some(pid) = queue.pop() {
        if mine.len() >= 512 || !mine.insert(pid) {
            continue;
        }
        if let Some(c) = children.get(&pid) {
            queue.extend(c);
        }
    }
    mine
}

/// The start time token samples report for a process: its creation time in milliseconds.
pub fn process_start(pid: u32) -> Option<u64> {
    use windows::Win32::System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    let h = Handle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?);
    let (mut created, mut exited, mut kernel, mut user) =
        (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    unsafe { GetProcessTimes(h.0, &mut created, &mut exited, &mut kernel, &mut user).ok()? };
    Some((filetime(created) / 10000) as u64)
}

#[derive(Clone, Default)]
struct Owner {
    user: String,
    own: bool,
    path: String,
}

// ---- The sampler ----

/// Samples this PC.
pub struct WindowsSampler {
    elevated: bool,
    user_sid: String,
    user_name: String,
    host: String,
    system: String,
    cpu_model: String,
    last: Option<Instant>,
    cores: Vec<ProcessorTimes>,
    proc_times: HashMap<(u32, i64), i64>,
    owners: HashMap<(u32, i64), Owner>,
    sid_names: HashMap<String, String>,
    network: HashMap<u64, (u64, u64)>,
    proc_buf: Vec<u64>,
    gpu: GpuSampler,
}

impl Default for WindowsSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsSampler {
    pub fn new() -> Self {
        let elevated = is_elevated();
        let mut sid_names = HashMap::new();
        let (user_sid, user_name) = open_token(current_process(), windows::Win32::Security::TOKEN_QUERY)
            .and_then(|t| token_user(&t, &mut sid_names))
            .unwrap_or_default();
        if elevated {
            enable_admin_privileges();
        }
        WindowsSampler {
            elevated,
            user_sid,
            user_name,
            host: sysinfo::System::host_name().unwrap_or_default(),
            system: windows_version(),
            cpu_model: cpu_model(),
            last: None,
            cores: Vec::new(),
            proc_times: HashMap::new(),
            owners: HashMap::new(),
            sid_names,
            network: HashMap::new(),
            proc_buf: Vec::new(),
            gpu: GpuSampler::new(),
        }
    }

    pub fn hello(&self) -> MonitorHello {
        MonitorHello {
            platform: "windows".into(),
            privilege: if self.elevated { "admin" } else { "none" }.into(),
            user: self.user_name.clone(),
            host: self.host.clone(),
            system: self.system.clone(),
            machine: go_arch().into(),
            cpu_model: self.cpu_model.clone(),
        }
    }

    fn owner(&mut self, pid: u32, created: i64) -> Owner {
        use windows::Win32::System::Threading::{
            OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
        };
        if let Some(o) = self.owners.get(&(pid, created)) {
            return o.clone();
        }
        let mut o = Owner::default();
        if let Ok(h) = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
            let h = Handle(h);
            if let Some(token) = open_token(h.0, windows::Win32::Security::TOKEN_QUERY) {
                if let Some((sid, name)) = token_user(&token, &mut self.sid_names) {
                    o.own = sid == self.user_sid;
                    o.user = name;
                }
            }
            let mut buf = vec![0u16; 32768];
            let mut n = buf.len() as u32;
            if unsafe { QueryFullProcessImageNameW(h.0, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut n) }.is_ok() {
                o.path = String::from_utf16_lossy(&buf[..n as usize]);
            }
        }
        self.owners.insert((pid, created), o.clone());
        o
    }

    fn processes(&mut self, elapsed: f64, cores: usize, total_memory: u64) -> Vec<ProcessSample> {
        let mut buf = std::mem::take(&mut self.proc_buf);
        let mut list = read_process_list(&mut buf);
        self.proc_buf = buf;
        let mine = app_processes(&list);
        let mut seen = HashSet::with_capacity(list.len());
        for p in &mut list {
            let key = (p.pid, p.created);
            seen.insert(key);
            let now = p.cpu as i64;
            let previous = self.proc_times.insert(key, now);
            p.cpu = match previous {
                Some(prev) if elapsed > 0.0 => (100.0 * (now - prev) as f64 / (elapsed * 1e7 * cores as f64)).max(0.0),
                _ => 0.0,
            };
        }
        self.proc_times.retain(|k, _| seen.contains(k));
        self.owners.retain(|k, _| seen.contains(k));
        let total = total_memory as i64;
        let mut rows: Vec<ProcessSample> = Vec::with_capacity(list.len());
        for p in &list {
            let o = self.owner(p.pid, p.created);
            let lower = p.name.to_lowercase();
            let kernel = p.pid == 4 || (p.ppid == 4 && !lower.ends_with(".exe"));
            let user = if o.user.is_empty() && kernel { "SYSTEM".to_string() } else { o.user };
            rows.push(ProcessSample {
                pid: p.pid,
                name: p.name.clone(),
                user,
                cpu_pct: round2(p.cpu) as f32,
                mem_bytes: p.private.max(0) as u64,
                start_time: (p.created / 10000).max(0) as u64,
                ppid: p.ppid,
                own: o.own,
                mem_pct: round2(percent(p.private, total)) as f32,
                kernel,
                protected: mine.contains(&p.pid) || is_critical(&p.name),
                cmd: o.path,
            });
        }
        rows.sort_by(|a, b| b.cpu_pct.total_cmp(&a.cpu_pct).then_with(|| b.mem_bytes.cmp(&a.mem_bytes)));
        rows
    }

    fn read_network(&mut self, elapsed: f64) -> Vec<NetIfaceSample> {
        use windows::Win32::NetworkManagement::IpHelper::{
            GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, GetIfEntry2Ex,
            IP_ADAPTER_ADDRESSES_LH, MIB_IF_ROW2, MibIfEntryNormal,
        };
        use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
        let mut size = 32u32 << 10;
        let mut buf: Vec<u64> = Vec::new();
        let mut ok = false;
        for _ in 0..4 {
            buf = vec![0u64; (size as usize).div_ceil(8)];
            let r = unsafe {
                GetAdaptersAddresses(
                    0, // AF_UNSPEC
                    GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER,
                    None,
                    Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                    &mut size,
                )
            };
            if r == ERROR_BUFFER_OVERFLOW.0 {
                continue;
            }
            ok = r == 0;
            break;
        }
        if !ok {
            return Vec::new();
        }
        let mut current = HashMap::new();
        let mut interfaces = Vec::new();
        let mut a = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !a.is_null() {
            let adapter = unsafe { &*a };
            a = adapter.Next;
            if adapter.OperStatus != IfOperStatusUp || adapter.IfType == 24 {
                continue; // down, or the software loopback
            }
            let mut row = MIB_IF_ROW2 { InterfaceLuid: adapter.Luid, ..Default::default() };
            if unsafe { GetIfEntry2Ex(MibIfEntryNormal, &mut row) }.is_err() {
                continue;
            }
            let luid = unsafe { adapter.Luid.Value };
            current.insert(luid, (row.InOctets, row.OutOctets));
            let (mut rx, mut tx) = (0.0, 0.0);
            if let Some(&(old_rx, old_tx)) = self.network.get(&luid) {
                if elapsed > 0.0 {
                    if row.InOctets >= old_rx {
                        rx = (row.InOctets - old_rx) as f64 / elapsed;
                    }
                    if row.OutOctets >= old_tx {
                        tx = (row.OutOctets - old_tx) as f64 / elapsed;
                    }
                }
            }
            let name = unsafe { adapter.FriendlyName.to_string().unwrap_or_default() };
            interfaces.push(NetIfaceSample { name, rx_bps: rx, tx_bps: tx, total_rx: row.InOctets, total_tx: row.OutOctets });
        }
        self.network = current;
        interfaces
    }

    pub fn sample(&mut self) -> MonitorSample {
        let now = Instant::now();
        let first = self.last.is_none();
        let elapsed = self.last.map(|l| now.duration_since(l).as_secs_f64()).unwrap_or(0.0);
        self.last = Some(now);

        // CPU. Kernel time includes idle time.
        let cores = read_processor_times();
        let mut core_use = Vec::with_capacity(cores.len());
        let (mut d_idle, mut d_kernel, mut d_user) = (0i64, 0i64, 0i64);
        for (i, c) in cores.iter().enumerate() {
            let Some(p) = self.cores.get(i).filter(|_| !first) else {
                core_use.push(0.0);
                continue;
            };
            let (idle, kernel, user) = (c.idle - p.idle, c.kernel - p.kernel, c.user - p.user);
            d_idle += idle;
            d_kernel += kernel;
            d_user += user;
            core_use.push(round1(100.0 - percent(idle, kernel + user)) as f32);
        }
        self.cores = cores;
        let total = d_kernel + d_user;

        let mut s = MonitorSample {
            timestamp_ms: chrono::Utc::now().timestamp_millis(),
            host_name: self.host.clone(),
            os_name: self.system.clone(),
            cpu_brand: self.cpu_model.clone(),
            cpu_pct: if total == 0 { 0.0 } else { round1(100.0 - percent(d_idle, total)) as f32 },
            cpu_user_pct: round1(percent(d_user, total)) as f32,
            cpu_kernel_pct: round1(percent(d_kernel - d_idle, total)) as f32,
            processes_complete: true,
            ..Default::default()
        };
        let core_count = core_use.len().max(1);
        s.per_core = core_use;
        read_memory(&mut s);
        s.processes = self.processes(elapsed, core_count, s.mem_total);
        s.total_process_count = s.processes.len();
        s.uptime_secs = unsafe { windows::Win32::System::SystemInformation::GetTickCount64() } / 1000;
        let (gpus, note) = self.gpu.sample();
        self.gpu.open_counters_later();
        s.gpus = gpus;
        s.gpu_note = note;
        s.interfaces = self.read_network(elapsed);
        sum_network(&mut s);
        s
    }
}

impl NativeSampler for WindowsSampler {
    fn hello(&self) -> MonitorHello {
        WindowsSampler::hello(self)
    }
    fn sample(&mut self) -> MonitorSample {
        WindowsSampler::sample(self)
    }
    fn handler(&self) -> ActionHandler {
        let elevated = self.elevated;
        Box::new(move |a: &MonitorAction| handle(a, elevated))
    }
}

/// Runs the local monitor of this PC.
pub fn run_local(ctx: &RunContext) -> Result<(), RunError> {
    run_native(ctx, WindowsSampler::new())
}

// ---- Actions ----

fn handle(a: &MonitorAction, elevated: bool) -> Result<String, String> {
    match a.kind.as_str() {
        "kill" => end_process_as(a, elevated),
        "dropcaches" => purge_standby_as(elevated),
        _ => Err("Unknown request.".into()),
    }
}

/// Ends a process as the monitor's End and Force end do.
pub fn end_process(a: &MonitorAction) -> Result<String, String> {
    let elevated = is_elevated();
    if elevated {
        enable_admin_privileges();
    }
    end_process_as(a, elevated)
}

/// Clears the standby list (needs administrator).
pub fn purge_standby(_a: &MonitorAction) -> Result<String, String> {
    let elevated = is_elevated();
    if elevated {
        enable_admin_privileges();
    }
    purge_standby_as(elevated)
}

fn end_process_as(a: &MonitorAction, elevated: bool) -> Result<String, String> {
    use windows::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, TerminateProcess,
    };
    if a.signal != "TERM" && a.signal != "KILL" {
        return Err("Invalid request to end a process.".into());
    }
    let pid = a.pid as u32;
    let list = read_process_list(&mut Vec::new());
    let target = list.iter().rev().find(|p| p.pid == pid);
    if pid <= 4 || app_processes(&list).contains(&pid) || target.is_some_and(|t| is_critical(&t.name)) {
        return Err("This process is part of Windows or of this app and cannot be ended here.".into());
    }
    let Some(target) = target.filter(|t| t.created / 10000 == a.start) else {
        return Ok(EXITED.into());
    };
    let label = format!("{} (PID {pid})", target.name);
    if a.signal == "TERM" {
        return match close_process_windows(pid) {
            Err(_) if !elevated => Err(format!(
                "{label} did not accept the request to close. Restart KamkmDirStat as administrator to close programs running as administrator."
            )),
            Err(e) => Err(format!("{label} did not accept the request to close: {e}")),
            Ok(0) => Err(format!("{label} has no open window to close. Use Force end to stop it.")),
            Ok(_) => Ok(format!("Asked {label} to close. It may ask to save work first.")),
        };
    }
    let h = match unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(h) => Handle(h),
        Err(e) => {
            if e.code() == ERROR_INVALID_PARAMETER.to_hresult() {
                return Ok(EXITED.into());
            }
            if e.code() == ERROR_ACCESS_DENIED.to_hresult() && !elevated {
                return Err(format!(
                    "You can only end your own processes. Restart KamkmDirStat as administrator to end {label}."
                ));
            }
            return Err(format!("Windows does not allow ending {label}: {}", e.message()));
        }
    };
    let (mut created, mut exited, mut kernel, mut user) =
        (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    let times = unsafe { GetProcessTimes(h.0, &mut created, &mut exited, &mut kernel, &mut user) };
    if times.is_err() || filetime(created) / 10000 != a.start {
        return Ok(EXITED.into());
    }
    if let Err(e) = unsafe { TerminateProcess(h.0, 1) } {
        return Err(format!("Windows does not allow ending {label}: {}", e.message()));
    }
    Ok(format!("Force-ended {label}."))
}

struct EnumState {
    pid: u32,
    windows: Vec<HWND>,
}

unsafe extern "system" fn enum_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsWindowVisible};
    let state = unsafe { &mut *(lparam.0 as *mut EnumState) };
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == state.pid && unsafe { IsWindowVisible(hwnd) }.as_bool() {
        state.windows.push(hwnd);
    }
    BOOL(1)
}

/// Asks a program to exit by closing its windows, as Task Manager's End task does for
/// applications. Returns how many windows were asked to close.
fn close_process_windows(pid: u32) -> Result<usize, String> {
    use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, PostMessageW};
    let mut state = EnumState { pid, windows: Vec::new() };
    unsafe {
        let _ = EnumWindows(Some(enum_window), LPARAM(&mut state as *mut EnumState as isize));
    }
    let mut closed = 0;
    let mut last_err = None;
    for hwnd in state.windows {
        match unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) } {
            Ok(()) => closed += 1,
            Err(e) => last_err = Some(e.message()),
        }
    }
    match last_err {
        Some(e) if closed == 0 => Err(e),
        _ => Ok(closed),
    }
}

type NtSetSystemInformationFn = unsafe extern "system" fn(i32, *mut c_void, u32) -> i32;

fn nt_set_system_information() -> Option<NtSetSystemInformationFn> {
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    unsafe {
        let module = GetModuleHandleW(w!("ntdll.dll")).ok()?;
        let f = GetProcAddress(module, windows::core::s!("NtSetSystemInformation"))?;
        Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, NtSetSystemInformationFn>(f))
    }
}

fn purge_standby_as(elevated: bool) -> Result<String, String> {
    if !elevated {
        return Err("Freeing the cache needs administrator rights. Restart KamkmDirStat as administrator.".into());
    }
    let Some(set) = nt_set_system_information() else {
        return Err("Windows did not clear the cache: NtSetSystemInformation is unavailable".into());
    };
    let before = read_memory_lists().unwrap_or_default();
    for command in [MEMORY_FLUSH_MODIFIED_LIST, MEMORY_PURGE_STANDBY_LIST] {
        let mut c = command;
        let status = unsafe { set(SYSTEM_MEMORY_LIST_INFORMATION, &mut c as *mut u32 as *mut c_void, 4) };
        if status < 0 {
            return Err(format!("Windows did not clear the cache: {}", nt_message(status)));
        }
    }
    let after = read_memory_lists().unwrap_or_default();
    let freed: i64 = (0..8).map(|i| before.by_priority[i] as i64 - after.by_priority[i] as i64).sum();
    let page = 4096i64;
    Ok(format!(
        "Standby cache cleared. About {} MiB of cached memory was released.",
        (freed * page).max(0) >> 20
    ))
}

// ---- GPUs ----

#[derive(Clone, Copy, Default)]
struct GpuCounters {
    query: isize,
    engine: isize,
    memory: isize,
    shared: isize,
}

struct GpuAdapter {
    name: String,
    vendor: String,
    luid: String,
    dedicated: u64,
    shared: u64,
}

#[derive(Default)]
struct GpuState {
    counters: Option<GpuCounters>,
    pending: bool, // the counters are still being set up
    closed: bool,
    nvidia: HashMap<String, (Option<f64>, Option<f64>)>,
}

/// Lists adapters with DXGI and reads their use from the GPU performance counters, which
/// cover every vendor. nvidia-smi adds temperature and power when present.
struct GpuSampler {
    adapters: Vec<GpuAdapter>,
    state: Arc<Mutex<GpuState>>,
    stop: super::monitor::CancelToken,
    /// Samples taken; the counters are opened after the first published one.
    samples: u32,
}

impl GpuSampler {
    fn new() -> Self {
        let g = GpuSampler {
            adapters: list_gpu_adapters(),
            state: Arc::new(Mutex::new(GpuState::default())),
            stop: super::monitor::CancelToken::new(),
            samples: 0,
        };
        g.state.lock().unwrap().pending = !g.adapters.is_empty();
        if g.adapters.iter().any(|a| a.vendor == "NVIDIA") {
            let (state, stop) = (g.state.clone(), g.stop.clone());
            let _ = std::thread::Builder::new().name("nvidia-smi".into()).spawn(move || watch_nvidia(state, stop));
        }
        g
    }

    /// The first time the app does this, Windows takes about a second to load the GPU
    /// counters, and loading them slows down the rest of a sample, so they are opened on
    /// their own thread once the first sample is out; GPU use appears when they are ready.
    fn open_counters_later(&mut self) {
        self.samples += 1;
        if self.samples != 2 || self.adapters.is_empty() {
            return;
        }
        let state = self.state.clone();
        if std::thread::Builder::new().name("gpu-counters".into()).spawn(move || open_counters(state)).is_err() {
            self.state.lock().unwrap().pending = false;
        }
    }

    fn sample(&mut self) -> (Vec<GpuSample>, String) {
        if self.adapters.is_empty() {
            return (Vec::new(), "No GPU found.".into());
        }
        // Samples and close run on the same thread, so the counters stay open while in use.
        let (counters, pending, readings) = {
            let st = self.state.lock().unwrap();
            (st.counters, st.pending, st.nvidia.clone())
        };
        let mut use_: HashMap<String, f64> = HashMap::new();
        let mut dedicated: HashMap<String, f64> = HashMap::new();
        let mut shared: HashMap<String, f64> = HashMap::new();
        if let Some(c) = counters {
            use windows::Win32::System::Performance::{PDH_HQUERY, PdhCollectQueryData};
            unsafe { PdhCollectQueryData(PDH_HQUERY(c.query as *mut c_void)) };
            // Each engine's use is the sum over processes; an adapter shows its busiest engine.
            let mut engines: HashMap<(String, String), f64> = HashMap::new();
            for (instance, v) in counter_values(c.engine) {
                let luid = instance_field(&instance, "luid_", "_phys").to_string();
                let engine = instance_field(&instance, "_eng_", "_").to_string();
                *engines.entry((luid, engine)).or_default() += v;
            }
            for ((luid, _), v) in engines {
                let e = use_.entry(luid).or_default();
                *e = e.max(v.min(100.0));
            }
            for (instance, v) in counter_values(c.memory) {
                *dedicated.entry(instance_field(&instance, "luid_", "_phys").to_string()).or_default() += v;
            }
            for (instance, v) in counter_values(c.shared) {
                *shared.entry(instance_field(&instance, "luid_", "_phys").to_string()).or_default() += v;
            }
        }
        let mut gpus = Vec::new();
        for a in &self.adapters {
            let (mut util, mut used, mut total) = (None, None, None);
            if counters.is_some() {
                util = Some(round1(use_.get(&a.luid).copied().unwrap_or(0.0)));
                if a.dedicated >= 256 << 20 {
                    used = Some(dedicated.get(&a.luid).copied().unwrap_or(0.0));
                    total = Some(a.dedicated as f64);
                } else if a.shared > 0 {
                    used = Some(shared.get(&a.luid).copied().unwrap_or(0.0));
                    total = Some(a.shared as f64);
                }
            }
            let (temp, power) = readings.get(&a.name).copied().unwrap_or((None, None));
            gpus.push(GpuSample::new(&a.vendor, &a.name, util, used, total, temp, power));
        }
        if counters.is_none() && !pending {
            return (gpus, "GPU use is unavailable because the Windows GPU performance counters could not be read.".into());
        }
        (gpus, String::new())
    }
}

impl Drop for GpuSampler {
    fn drop(&mut self) {
        self.stop.cancel();
        let mut st = self.state.lock().unwrap();
        st.closed = true;
        if let Some(c) = st.counters.take() {
            use windows::Win32::System::Performance::{PDH_HQUERY, PdhCloseQuery};
            unsafe { PdhCloseQuery(PDH_HQUERY(c.query as *mut c_void)) };
        }
    }
}

fn open_counters(state: Arc<Mutex<GpuState>>) {
    use windows::Win32::System::Performance::{PDH_HCOUNTER, PDH_HQUERY, PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhOpenQueryW};
    let mut c = GpuCounters::default();
    let mut query = PDH_HQUERY::default();
    let opened = unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut query) } == 0;
    if opened {
        let add = |path: &str| -> isize {
            let p = wide(path);
            let mut counter = PDH_HCOUNTER::default();
            if unsafe { PdhAddEnglishCounterW(query, PCWSTR(p.as_ptr()), 0, &mut counter) } != 0 {
                return 0;
            }
            counter.0 as isize
        };
        c.query = query.0 as isize;
        c.engine = add(r"\GPU Engine(*)\Utilization Percentage");
        c.memory = add(r"\GPU Adapter Memory(*)\Dedicated Usage");
        c.shared = add(r"\GPU Adapter Memory(*)\Shared Usage");
        unsafe { PdhCollectQueryData(query) };
    }
    let mut st = state.lock().unwrap();
    st.pending = false;
    if st.closed {
        if opened {
            unsafe { PdhCloseQuery(query) };
        }
        return;
    }
    if opened {
        st.counters = Some(c);
    }
}

/// Each instance's current value, summed by lowercase instance name.
fn counter_values(counter: isize) -> HashMap<String, f64> {
    use windows::Win32::System::Performance::{
        PDH_FMT, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_MORE_DATA, PdhGetFormattedCounterArrayW,
    };
    const FMT_NOCAP100: u32 = 0x8000;
    let mut out = HashMap::new();
    if counter == 0 {
        return out;
    }
    let handle = PDH_HCOUNTER(counter as *mut c_void);
    let format = PDH_FMT(PDH_FMT_DOUBLE.0 | FMT_NOCAP100);
    for _ in 0..3 {
        let (mut size, mut count) = (0u32, 0u32);
        let r = unsafe { PdhGetFormattedCounterArrayW(handle, format, &mut size, &mut count, None) };
        if r != PDH_MORE_DATA || size == 0 {
            return out;
        }
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        let r = unsafe {
            PdhGetFormattedCounterArrayW(
                handle,
                format,
                &mut size,
                &mut count,
                Some(buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W),
            )
        };
        if r == PDH_MORE_DATA {
            continue;
        }
        if r != 0 || count == 0 {
            return out;
        }
        let items = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const PDH_FMT_COUNTERVALUE_ITEM_W, count as usize) };
        for it in items {
            if it.FmtValue.CStatus <= 1 {
                // valid or new data
                let name = unsafe { it.szName.to_string().unwrap_or_default() }.to_lowercase();
                *out.entry(name).or_insert(0.0) += unsafe { it.FmtValue.Anonymous.doubleValue };
            }
        }
        return out;
    }
    out
}

/// The text after `key` in a counter instance name, up to `end`.
fn instance_field<'a>(instance: &'a str, key: &str, end: &str) -> &'a str {
    let Some(i) = instance.find(key) else { return "" };
    let rest = &instance[i + key.len()..];
    match rest.find(end) {
        Some(j) => &rest[..j],
        None => rest,
    }
}

fn parse_nvidia_readings(text: &str) -> HashMap<String, (Option<f64>, Option<f64>)> {
    let number = |s: &str| s.trim().parse::<f64>().ok().filter(|v| *v > 0.0);
    let mut readings = HashMap::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split(',').collect();
        if parts.len() < 3 {
            continue;
        }
        readings.insert(parts[0].trim().to_string(), (number(parts[1]), number(parts[2])));
    }
    readings
}

fn watch_nvidia(state: Arc<Mutex<GpuState>>, stop: super::monitor::CancelToken) {
    use std::os::windows::process::CommandExt;
    loop {
        let child = std::process::Command::new("nvidia-smi")
            .args(["--query-gpu=name,temperature.gpu,power.draw", "--format=csv,noheader,nounits"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
        let Ok(mut child) = child else {
            return; // not installed
        };
        // Give up on a hung nvidia-smi after five seconds.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut finished = false;
        while Instant::now() < deadline {
            if let Ok(Some(_)) = child.try_wait() {
                finished = true;
                break;
            }
            if !stop.sleep(Duration::from_millis(50)) {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        }
        if !finished {
            let _ = child.kill();
        }
        if let Ok(out) = child.wait_with_output() {
            if finished && out.status.success() {
                state.lock().unwrap().nvidia = parse_nvidia_readings(&String::from_utf8_lossy(&out.stdout));
            }
        }
        if !stop.sleep(Duration::from_secs(3)) {
            return;
        }
    }
}

/// Hardware graphics adapters, from DXGI.
fn list_gpu_adapters() -> Vec<GpuAdapter> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return Vec::new();
    };
    let mut adapters = Vec::new();
    for i in 0..16 {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(i) }) else {
            break; // DXGI_ERROR_NOT_FOUND after the last adapter
        };
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else { continue };
        if desc.Flags & 2 != 0 {
            continue; // software adapters such as the Basic Render Driver
        }
        let vendor = match desc.VendorId {
            0x10de => "NVIDIA",
            0x1002 | 0x1022 => "AMD",
            0x8086 => "Intel",
            0x5143 => "Qualcomm",
            _ => "",
        };
        adapters.push(GpuAdapter {
            name: from_wide(&desc.Description).trim().to_string(),
            vendor: vendor.into(),
            luid: format!("0x{:08x}_0x{:08x}", desc.AdapterLuid.HighPart as u32, desc.AdapterLuid.LowPart),
            dedicated: desc.DedicatedVideoMemory as u64,
            shared: desc.SharedSystemMemory as u64,
        });
    }
    adapters
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::monitor::{MonitorSession, MonitorStatus, MonitorTarget};
    use std::os::windows::process::CommandExt;

    fn wait_status(session: &MonitorSession, what: &str, done: impl Fn(&MonitorStatus) -> bool) -> MonitorStatus {
        let deadline = Instant::now() + Duration::from_secs(20);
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
        assert_eq!(hello.platform, "windows");
        assert!(!hello.user.is_empty() && !hello.user.starts_with("S-1-"), "user {:?}", hello.user);
        assert!(hello.system.contains("Windows"), "system {:?}", hello.system);
        assert_eq!(hello.privilege, if is_elevated() { "admin" } else { "none" });

        let sample = s.sample.clone().unwrap();
        assert!(!sample.per_core.is_empty() && (0.0..=100.0).contains(&sample.cpu_pct), "cpu {:?}", sample.per_core);
        assert!(sample.mem_total > 0 && sample.mem_used > 0 && sample.mem_used <= sample.mem_total);
        assert!(sample.commit_limit.unwrap_or(0) > 0);
        assert!(sample.total_process_count >= 10 && sample.processes.len() == sample.total_process_count);
        let me = sample.processes.iter().find(|p| p.pid == std::process::id()).expect("this process is listed");
        assert!(me.own && me.protected && !me.user.is_empty() && !me.user.starts_with("S-1-"), "{me:?}");
        assert!(sample.processes.iter().any(|p| p.pid == 4 && p.kernel && p.protected));
        for g in &sample.gpus {
            eprintln!("GPU {:?} use {:?}", g.name, g.util);
        }
        eprintln!(
            "{} cores, {} interfaces, {} processes, cached {} MiB",
            sample.per_core.len(),
            sample.interfaces.len(),
            sample.total_process_count,
            sample.mem_cached >> 20
        );

        // The system process is refused, and so is a PID whose start time no longer matches.
        session.action(MonitorAction::end_process(1, 4, 0, true, None)).unwrap();
        wait_status(&session, "the System result", |s| s.result(1).is_some());
        let mut victim = std::process::Command::new("ping")
            .args(["-n", "60", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .unwrap();
        let pid = victim.id();
        let start = process_start(pid).unwrap();
        let actions = [
            MonitorAction::end_process(2, pid, start + 1, true, None),
            MonitorAction::end_process(3, pid, start, false, None),
            MonitorAction::end_process(4, pid, start, true, None),
        ];
        for a in actions {
            let id = a.id;
            session.action(a).unwrap();
            wait_status(&session, "an action result", |s| s.result(id).is_some());
        }
        let s = session.status();
        let expect = [(1, false, "part of Windows"), (2, true, "already exited"), (3, false, "no open window"), (4, true, "Force-ended")];
        for (id, ok, text) in expect {
            let r = s.result(id).unwrap();
            assert!(r.ok == ok && r.message.contains(text), "action {id}: {r:?}, want ok={ok} containing {text:?}");
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while victim.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "process still running after Force end");
            std::thread::sleep(Duration::from_millis(50));
        }
        session.stop();
    }

    #[test]
    fn protected_and_reused_pids_are_refused() {
        let system = MonitorAction::end_process(1, 4, 0, true, None);
        let r = end_process(&system).unwrap_err();
        assert!(r.contains("part of Windows"), "{r}");
        let me = std::process::id();
        let mine = MonitorAction::end_process(1, me, process_start(me).unwrap(), true, None);
        assert!(end_process(&mine).unwrap_err().contains("part of Windows"));
        // A critical process by name, if one is visible.
        let list = read_process_list(&mut Vec::new());
        if let Some(csrss) = list.iter().find(|p| p.name.eq_ignore_ascii_case("csrss.exe")) {
            let a = MonitorAction::end_process(1, csrss.pid, (csrss.created / 10000) as u64, true, None);
            assert!(end_process(&a).unwrap_err().contains("part of Windows"));
        }
        // A reused PID: our own child with a start time that does not match.
        let mut child = std::process::Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .unwrap();
        let start = process_start(child.id()).unwrap();
        let stale = MonitorAction::end_process(1, child.id(), start.saturating_sub(5000), true, None);
        assert_eq!(end_process(&stale).unwrap(), EXITED);
        assert!(child.try_wait().unwrap().is_none(), "a stale request ended the process");
        let r = super::super::monitor::end_local_process_checked(child.id(), start, true, None).unwrap();
        assert!(r.starts_with("Force-ended PING.EXE") || r.starts_with("Force-ended"), "{r}");
        let _ = child.wait();
    }

    /// The first sample must not wait a whole interval or for the GPU counters, which take
    /// about a second to load the first time.
    #[test]
    fn first_sample_is_quick_and_gpu_use_appears() {
        let began = Instant::now();
        let session = MonitorSession::new();
        session.start(MonitorTarget::local());
        wait_status(&session, "the hello", |s| s.hello.is_some());
        let hello = began.elapsed();
        wait_status(&session, "the first sample", |s| s.seq >= 1);
        let took = began.elapsed();
        eprintln!("hello after {hello:?}, first sample after {took:?}");
        // Opening the sampler (DXGI, the first account lookups) varies with load; the
        // first sample itself must follow the hello quickly, as in Go's 900 ms limit.
        assert!(took - hello < Duration::from_millis(900), "first sample took {:?} after the hello", took - hello);
        session.stop();

        let mut g = GpuSampler::new();
        g.open_counters_later();
        g.open_counters_later();
        if g.adapters.is_empty() {
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let (gpus, note) = g.sample();
            if gpus[0].util.is_some() {
                return;
            }
            if !note.is_empty() {
                eprintln!("GPU counters unavailable: {note}");
                return;
            }
            assert!(Instant::now() < deadline, "GPU use never appeared");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn standby_purge_needs_admin() {
        if is_elevated() {
            return; // never clear the cache from a test
        }
        assert_eq!(
            purge_standby_as(false).unwrap_err(),
            "Freeing the cache needs administrator rights. Restart KamkmDirStat as administrator."
        );
    }

    #[test]
    fn instance_fields_and_nvidia_readings() {
        let instance = "pid_1234_luid_0x00000000_0x0000d1a2_phys_0_eng_3_engtype_3d";
        assert_eq!(instance_field(instance, "luid_", "_phys"), "0x00000000_0x0000d1a2");
        assert_eq!(instance_field(instance, "_eng_", "_"), "3");
        assert_eq!(instance_field(instance, "nope", "_"), "");
        let r = parse_nvidia_readings("NVIDIA GeForce RTX 4090, 45, 31.20\nQuadro K2200, [N/A], 0\nbad\n");
        assert_eq!(r["NVIDIA GeForce RTX 4090"], (Some(45.0), Some(31.2)));
        assert_eq!(r["Quadro K2200"], (None, None));
    }

    #[test]
    fn local_sampler_reports_owner_names() {
        let mut s = crate::backend::monitor::LocalSampler::new();
        std::thread::sleep(Duration::from_millis(300));
        let sample = s.sample();
        assert!(sample.processes.iter().any(|p| p.own));
        assert!(sample.processes.iter().filter(|p| !p.user.is_empty()).all(|p| !p.user.starts_with("S-1-5-21")));
    }
}
