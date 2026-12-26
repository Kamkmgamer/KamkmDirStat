//! Live local TCP/UDP connections and listening ports with owning process PID and name.
//!
//! - Windows: Queries `GetExtendedTcpTable` and `GetExtendedUdpTable` (IPv4 & IPv6) via `iphlpapi.dll`.
//! - Linux: Parses `/proc/net/{tcp,tcp6,udp,udp6}` and correlates socket inodes via `/proc/<pid>/fd`.
//! - macOS: Queries `lsof -nP -iTCP -iUDP -F pcnPT`.

/// One open TCP or UDP socket/endpoint on this computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortEntry {
    pub proto: &'static str,
    pub local_addr: String,
    pub local_port: u16,
    pub remote_addr: String,
    pub remote_port: u16,
    pub state: &'static str,
    pub pid: u32,
    pub process: String,
}

impl PortEntry {
    pub fn local_endpoint(&self) -> String {
        format_endpoint(&self.local_addr, self.local_port)
    }

    pub fn remote_endpoint(&self) -> String {
        if self.remote_port == 0 && (self.remote_addr.is_empty() || self.remote_addr == "0.0.0.0" || self.remote_addr == "::" || self.remote_addr == "*") {
            "—".into()
        } else {
            format_endpoint(&self.remote_addr, self.remote_port)
        }
    }

    pub fn is_listening(&self) -> bool {
        self.state == "LISTEN"
    }
}

fn format_endpoint(addr: &str, port: u16) -> String {
    if addr.contains(':') && !addr.starts_with('[') {
        format!("[{addr}]:{port}")
    } else if addr.is_empty() {
        format!("*:{port}")
    } else {
        format!("{addr}:{port}")
    }
}

/// Lists active and listening TCP/UDP connections on the local machine.
pub fn list_connections() -> Result<Vec<PortEntry>, String> {
    let mut entries = platform::list_connections()?;
    entries.sort_by(|a, b| {
        b.is_listening()
            .cmp(&a.is_listening())
            .then_with(|| a.local_port.cmp(&b.local_port))
            .then_with(|| a.proto.cmp(b.proto))
            .then_with(|| a.pid.cmp(&b.pid))
    });
    Ok(entries)
}

#[cfg(windows)]
mod platform {
    use super::PortEntry;
    use std::collections::HashMap;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS};
    use windows::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, GetExtendedUdpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCP6TABLE_OWNER_PID,
        MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID, MIB_UDP6ROW_OWNER_PID,
        MIB_UDP6TABLE_OWNER_PID, MIB_UDPROW_OWNER_PID, MIB_UDPTABLE_OWNER_PID,
        TCP_TABLE_OWNER_PID_ALL, UDP_TABLE_OWNER_PID,
    };
    use windows::Win32::Networking::WinSock::{AF_INET, AF_INET6};

    fn tcp_state_name(state: u32) -> &'static str {
        match state {
            1 => "CLOSED",
            2 => "LISTEN",
            3 => "SYN_SENT",
            4 => "SYN_RCVD",
            5 => "ESTABLISHED",
            6 => "FIN_WAIT_1",
            7 => "FIN_WAIT_2",
            8 => "CLOSE_WAIT",
            9 => "CLOSING",
            10 => "LAST_ACK",
            11 => "TIME_WAIT",
            12 => "DELETE_TCB",
            _ => "UNKNOWN",
        }
    }

    fn process_names() -> HashMap<u32, String> {
        use std::ffi::c_void;
        use windows::Wdk::System::SystemInformation::{
            NtQuerySystemInformation, SYSTEM_INFORMATION_CLASS,
        };

        const SYSTEM_PROCESS_INFORMATION: i32 = 5;
        const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004u32 as i32;

        #[repr(C)]
        struct UnicodeString {
            length: u16,
            maximum_length: u16,
            buffer: *const u16,
        }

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

        let mut map = HashMap::with_capacity(256);
        map.insert(0, "System Idle".into());
        map.insert(4, "System".into());

        // One kernel query returns all PIDs and image names without per-process OpenProcess calls.
        let mut buf = vec![0u64; (512 << 10) / 8];
        let mut queried = false;
        loop {
            let mut size = 0u32;
            let bytes = (buf.len() * 8) as u32;
            let status = unsafe {
                NtQuerySystemInformation(
                    SYSTEM_INFORMATION_CLASS(SYSTEM_PROCESS_INFORMATION),
                    buf.as_mut_ptr() as *mut c_void,
                    bytes,
                    &mut size,
                )
                .0
            };
            if status == STATUS_INFO_LENGTH_MISMATCH && (bytes as usize) < (64 << 20) {
                let want = (size as usize).max(bytes as usize) * 2;
                buf.resize(want.div_ceil(8), 0);
                continue;
            }
            if status >= 0 {
                queried = true;
            }
            break;
        }
        if !queried {
            return map;
        }
        let total = buf.len() * 8;
        let base = buf.as_ptr() as *const u8;
        let mut offset = 0usize;
        while offset + std::mem::size_of::<SystemProcessInfo>() <= total {
            let p = unsafe { &*(base.add(offset) as *const SystemProcessInfo) };
            let pid = p.unique_process_id as u32;
            if pid != 0 && !p.image_name.buffer.is_null() && p.image_name.length > 0 {
                let chars = unsafe {
                    std::slice::from_raw_parts(p.image_name.buffer, p.image_name.length as usize / 2)
                };
                map.insert(pid, String::from_utf16_lossy(chars));
            }
            if p.next_entry_offset == 0 {
                break;
            }
            offset += p.next_entry_offset as usize;
        }
        map
    }

    fn query_table(
        fetch: impl Fn(Option<*mut core::ffi::c_void>, *mut u32) -> u32,
    ) -> Result<Vec<u64>, String> {
        let mut size = 0u32;
        let first = fetch(None, &mut size);
        if first == ERROR_SUCCESS.0 && size == 0 {
            return Ok(Vec::new());
        }
        if first != ERROR_INSUFFICIENT_BUFFER.0 && first != ERROR_SUCCESS.0 {
            return Err(format!("Windows IP Helper query failed (error {first})."));
        }
        for _ in 0..4 {
            let words = (size as usize).div_ceil(8).max(1);
            let mut buf = vec![0u64; words];
            size = (words * 8) as u32;
            let err = fetch(Some(buf.as_mut_ptr().cast()), &mut size);
            if err == ERROR_SUCCESS.0 {
                return Ok(buf);
            }
            if err == ERROR_INSUFFICIENT_BUFFER.0 {
                continue;
            }
            return Err(format!("Windows IP Helper table read failed (error {err})."));
        }
        Err("Network table changed repeatedly while reading.".into())
    }

    fn name_for(names: &HashMap<u32, String>, pid: u32) -> String {
        names
            .get(&pid)
            .cloned()
            .unwrap_or_else(|| format!("PID {pid}"))
    }

    pub(super) fn list_connections() -> Result<Vec<PortEntry>, String> {
        let names = process_names();
        let mut out = Vec::new();

        // TCP IPv4
        if let Ok(buf) = query_table(|ptr, size| unsafe {
            GetExtendedTcpTable(ptr, size, false, AF_INET.0 as u32, TCP_TABLE_OWNER_PID_ALL, 0)
        }) {
            let byte_len = buf.len() * 8;
            let header = std::mem::offset_of!(MIB_TCPTABLE_OWNER_PID, table);
            if byte_len >= std::mem::size_of::<u32>() {
                let table = buf.as_ptr().cast::<MIB_TCPTABLE_OWNER_PID>();
                let count = unsafe { (*table).dwNumEntries } as usize;
                let max_count = byte_len.saturating_sub(header) / std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
                let safe_count = count.min(max_count);
                let rows = unsafe {
                    std::slice::from_raw_parts(
                        std::ptr::addr_of!((*table).table) as *const MIB_TCPROW_OWNER_PID,
                        safe_count,
                    )
                };
                for r in rows {
                    out.push(PortEntry {
                        proto: "TCP",
                        local_addr: Ipv4Addr::from(r.dwLocalAddr.to_ne_bytes()).to_string(),
                        local_port: u16::from_be(r.dwLocalPort as u16),
                        remote_addr: Ipv4Addr::from(r.dwRemoteAddr.to_ne_bytes()).to_string(),
                        remote_port: if r.dwState == 2 { 0 } else { u16::from_be(r.dwRemotePort as u16) },
                        state: tcp_state_name(r.dwState),
                        pid: r.dwOwningPid,
                        process: name_for(&names, r.dwOwningPid),
                    });
                }
            }
        }

        // TCP IPv6
        if let Ok(buf) = query_table(|ptr, size| unsafe {
            GetExtendedTcpTable(ptr, size, false, AF_INET6.0 as u32, TCP_TABLE_OWNER_PID_ALL, 0)
        }) {
            let byte_len = buf.len() * 8;
            let header = std::mem::offset_of!(MIB_TCP6TABLE_OWNER_PID, table);
            if byte_len >= std::mem::size_of::<u32>() {
                let table = buf.as_ptr().cast::<MIB_TCP6TABLE_OWNER_PID>();
                let count = unsafe { (*table).dwNumEntries } as usize;
                let max_count = byte_len.saturating_sub(header) / std::mem::size_of::<MIB_TCP6ROW_OWNER_PID>();
                let safe_count = count.min(max_count);
                let rows = unsafe {
                    std::slice::from_raw_parts(
                        std::ptr::addr_of!((*table).table) as *const MIB_TCP6ROW_OWNER_PID,
                        safe_count,
                    )
                };
                for r in rows {
                    out.push(PortEntry {
                        proto: "TCP6",
                        local_addr: Ipv6Addr::from(r.ucLocalAddr).to_string(),
                        local_port: u16::from_be(r.dwLocalPort as u16),
                        remote_addr: Ipv6Addr::from(r.ucRemoteAddr).to_string(),
                        remote_port: if r.dwState == 2 { 0 } else { u16::from_be(r.dwRemotePort as u16) },
                        state: tcp_state_name(r.dwState),
                        pid: r.dwOwningPid,
                        process: name_for(&names, r.dwOwningPid),
                    });
                }
            }
        }

        // UDP IPv4
        if let Ok(buf) = query_table(|ptr, size| unsafe {
            GetExtendedUdpTable(ptr, size, false, AF_INET.0 as u32, UDP_TABLE_OWNER_PID, 0)
        }) {
            let byte_len = buf.len() * 8;
            let header = std::mem::offset_of!(MIB_UDPTABLE_OWNER_PID, table);
            if byte_len >= std::mem::size_of::<u32>() {
                let table = buf.as_ptr().cast::<MIB_UDPTABLE_OWNER_PID>();
                let count = unsafe { (*table).dwNumEntries } as usize;
                let max_count = byte_len.saturating_sub(header) / std::mem::size_of::<MIB_UDPROW_OWNER_PID>();
                let safe_count = count.min(max_count);
                let rows = unsafe {
                    std::slice::from_raw_parts(
                        std::ptr::addr_of!((*table).table) as *const MIB_UDPROW_OWNER_PID,
                        safe_count,
                    )
                };
                for r in rows {
                    out.push(PortEntry {
                        proto: "UDP",
                        local_addr: Ipv4Addr::from(r.dwLocalAddr.to_ne_bytes()).to_string(),
                        local_port: u16::from_be(r.dwLocalPort as u16),
                        remote_addr: "*".into(),
                        remote_port: 0,
                        state: "UDP",
                        pid: r.dwOwningPid,
                        process: name_for(&names, r.dwOwningPid),
                    });
                }
            }
        }

        // UDP IPv6
        if let Ok(buf) = query_table(|ptr, size| unsafe {
            GetExtendedUdpTable(ptr, size, false, AF_INET6.0 as u32, UDP_TABLE_OWNER_PID, 0)
        }) {
            let byte_len = buf.len() * 8;
            let header = std::mem::offset_of!(MIB_UDP6TABLE_OWNER_PID, table);
            if byte_len >= std::mem::size_of::<u32>() {
                let table = buf.as_ptr().cast::<MIB_UDP6TABLE_OWNER_PID>();
                let count = unsafe { (*table).dwNumEntries } as usize;
                let max_count = byte_len.saturating_sub(header) / std::mem::size_of::<MIB_UDP6ROW_OWNER_PID>();
                let safe_count = count.min(max_count);
                let rows = unsafe {
                    std::slice::from_raw_parts(
                        std::ptr::addr_of!((*table).table) as *const MIB_UDP6ROW_OWNER_PID,
                        safe_count,
                    )
                };
                for r in rows {
                    out.push(PortEntry {
                        proto: "UDP6",
                        local_addr: Ipv6Addr::from(r.ucLocalAddr).to_string(),
                        local_port: u16::from_be(r.dwLocalPort as u16),
                        remote_addr: "*".into(),
                        remote_port: 0,
                        state: "UDP",
                        pid: r.dwOwningPid,
                        process: name_for(&names, r.dwOwningPid),
                    });
                }
            }
        }

        Ok(out)
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::{PortEntry, parse_proc_net_table};
    use rayon::prelude::*;
    use std::collections::{HashMap, HashSet};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn collect_socket_inodes(content: &str, out: &mut HashSet<u64>) {
        for line in content.lines().skip(1) {
            if let Some(inode) = line.split_whitespace().nth(9).and_then(|s| s.parse::<u64>().ok())
                && inode != 0
            {
                out.insert(inode);
            }
        }
    }

    fn socket_inode_owners(needed: &HashSet<u64>) -> HashMap<u64, (u32, String)> {
        if needed.is_empty() {
            return HashMap::new();
        }
        let Ok(proc_dir) = fs::read_dir("/proc") else {
            return HashMap::new();
        };
        let pids: Vec<(u32, PathBuf)> = proc_dir
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let pid = name.parse::<u32>().ok()?;
                Some((pid, entry.path()))
            })
            .collect();
        let remaining = AtomicUsize::new(needed.len());
        let matches: Vec<Vec<(u64, u32, String)>> = pids
            .into_par_iter()
            .filter_map(|(pid, pdir)| {
                if remaining.load(Ordering::Relaxed) == 0 {
                    return None;
                }
                let fds = fs::read_dir(pdir.join("fd")).ok()?;
                let mut found: Vec<u64> = Vec::new();
                for fd in fds.flatten() {
                    let Ok(link) = fs::read_link(fd.path()) else {
                        continue;
                    };
                    let s = link.to_string_lossy();
                    if let Some(inode) = s
                        .strip_prefix("socket:[")
                        .and_then(|r| r.strip_suffix(']'))
                        .and_then(|n| n.parse::<u64>().ok())
                        && needed.contains(&inode)
                    {
                        found.push(inode);
                    }
                }
                if found.is_empty() {
                    return None;
                }
                let comm = fs::read_to_string(pdir.join("comm"))
                    .map(|c| c.trim().to_owned())
                    .unwrap_or_else(|_| format!("PID {pid}"));
                let hits: Vec<(u64, u32, String)> =
                    found.into_iter().map(|inode| (inode, pid, comm.clone())).collect();
                let _ = remaining.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |r| {
                    Some(r.saturating_sub(hits.len()))
                });
                Some(hits)
            })
            .collect();
        let mut map = HashMap::with_capacity(needed.len());
        for batch in matches {
            for (inode, pid, comm) in batch {
                map.entry(inode).or_insert((pid, comm));
            }
        }
        map
    }

    pub(super) fn list_connections() -> Result<Vec<PortEntry>, String> {
        let tables: Vec<(&'static str, bool, bool, String)> = [
            ("/proc/net/tcp", "TCP", false, false),
            ("/proc/net/tcp6", "TCP6", true, false),
            ("/proc/net/udp", "UDP", false, true),
            ("/proc/net/udp6", "UDP6", true, true),
        ]
        .into_iter()
        .filter_map(|(path, proto, ipv6, is_udp)| {
            fs::read_to_string(path).ok().map(|content| (proto, ipv6, is_udp, content))
        })
        .collect();
        let mut needed = HashSet::new();
        for (_, _, _, content) in &tables {
            collect_socket_inodes(content, &mut needed);
        }
        let owners = socket_inode_owners(&needed);
        let mut out = Vec::new();
        for (proto, ipv6, is_udp, content) in &tables {
            out.extend(parse_proc_net_table(content, proto, *ipv6, *is_udp, &owners));
        }
        Ok(out)
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{PortEntry, parse_lsof_network};
    use std::process::Command;

    pub(super) fn list_connections() -> Result<Vec<PortEntry>, String> {
        let out = Command::new("lsof")
            .args(["-nP", "-iTCP", "-iUDP", "-F", "pcnPT"])
            .output()
            .map_err(|e| format!("Could not run lsof: {e}"))?;
        Ok(parse_lsof_network(&String::from_utf8_lossy(&out.stdout)))
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod platform {
    use super::PortEntry;

    pub(super) fn list_connections() -> Result<Vec<PortEntry>, String> {
        Err("Network port listing is not supported on this platform.".into())
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_net_table(
    content: &str,
    proto: &'static str,
    ipv6: bool,
    is_udp: bool,
    owners: &std::collections::HashMap<u64, (u32, String)>,
) -> Vec<PortEntry> {
    let mut out = Vec::new();
    for line in content.lines().skip(1) {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 10 {
            continue;
        }
        let Some((local_addr, local_port)) = parse_proc_endpoint(parts[1], ipv6) else {
            continue;
        };
        let Some((remote_addr, remote_port)) = parse_proc_endpoint(parts[2], ipv6) else {
            continue;
        };
        let state = if is_udp {
            "UDP"
        } else {
            match u8::from_str_radix(parts[3], 16).unwrap_or(0) {
                0x01 => "ESTABLISHED",
                0x02 => "SYN_SENT",
                0x03 => "SYN_RCVD",
                0x04 => "FIN_WAIT_1",
                0x05 => "FIN_WAIT_2",
                0x06 => "TIME_WAIT",
                0x07 => "CLOSED",
                0x08 => "CLOSE_WAIT",
                0x09 => "LAST_ACK",
                0x0A => "LISTEN",
                0x0B => "CLOSING",
                _ => "UNKNOWN",
            }
        };
        let inode = parts[9].parse::<u64>().unwrap_or(0);
        let (pid, process) = owners
            .get(&inode)
            .cloned()
            .unwrap_or_else(|| (0, "—".into()));
        out.push(PortEntry {
            proto,
            local_addr,
            local_port,
            remote_addr,
            remote_port,
            state,
            pid,
            process,
        });
    }
    out
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_endpoint(field: &str, ipv6: bool) -> Option<(String, u16)> {
    let (hex_ip, hex_port) = field.split_once(':')?;
    let port = u16::from_str_radix(hex_port, 16).ok()?;
    if !ipv6 {
        let raw = u32::from_str_radix(hex_ip, 16).ok()?;
        let ip = std::net::Ipv4Addr::from(raw.to_ne_bytes());
        return Some((ip.to_string(), port));
    }
    if hex_ip.len() != 32 {
        return None;
    }
    let mut bytes = [0u8; 16];
    for chunk in 0..4 {
        let word = u32::from_str_radix(&hex_ip[chunk * 8..(chunk + 1) * 8], 16).ok()?;
        bytes[chunk * 4..(chunk + 1) * 4].copy_from_slice(&word.to_ne_bytes());
    }
    Some((std::net::Ipv6Addr::from(bytes).to_string(), port))
}

#[cfg(any(target_os = "macos", test))]
fn parse_lsof_network(output: &str) -> Vec<PortEntry> {
    let mut out = Vec::new();
    let mut pid = 0u32;
    let mut process = String::new();
    let mut proto: &'static str = "TCP";
    let mut name: Option<String> = None;
    let mut state: &'static str = "UDP";

    let flush = |out: &mut Vec<PortEntry>,
                 pid: u32,
                 process: &str,
                 proto: &'static str,
                 name: &mut Option<String>,
                 state: &mut &'static str| {
        let Some(endpoint) = name.take() else { return };
        let (local, remote) = match endpoint.split_once("->") {
            Some((l, r)) => (l, Some(r)),
            None => (endpoint.as_str(), None),
        };
        let (local_addr, local_port) = split_host_port(local);
        let (remote_addr, remote_port) = remote
            .map(split_host_port)
            .unwrap_or_else(|| ("*".into(), 0));
        let st = if proto.starts_with("UDP") { "UDP" } else { *state };
        out.push(PortEntry {
            proto,
            local_addr,
            local_port,
            remote_addr,
            remote_port,
            state: st,
            pid,
            process: if process.is_empty() {
                format!("PID {pid}")
            } else {
                process.to_owned()
            },
        });
        *state = "UNKNOWN";
    };

    for line in output.lines() {
        if let Some(rest) = line.strip_prefix('p') {
            flush(&mut out, pid, &process, proto, &mut name, &mut state);
            pid = rest.parse().unwrap_or(0);
            process.clear();
        } else if let Some(rest) = line.strip_prefix('c') {
            process = rest.to_owned();
        } else if let Some(rest) = line.strip_prefix('P') {
            flush(&mut out, pid, &process, proto, &mut name, &mut state);
            proto = match rest {
                "TCP" => "TCP",
                "UDP" => "UDP",
                _ => "TCP",
            };
        } else if let Some(rest) = line.strip_prefix('n') {
            flush(&mut out, pid, &process, proto, &mut name, &mut state);
            name = Some(rest.to_owned());
        } else if let Some(rest) = line.strip_prefix("TST=") {
            state = match rest {
                "LISTEN" => "LISTEN",
                "ESTABLISHED" => "ESTABLISHED",
                "CLOSE_WAIT" => "CLOSE_WAIT",
                "TIME_WAIT" => "TIME_WAIT",
                "SYN_SENT" => "SYN_SENT",
                "SYN_RCVD" => "SYN_RCVD",
                "FIN_WAIT_1" => "FIN_WAIT_1",
                "FIN_WAIT_2" => "FIN_WAIT_2",
                "CLOSING" => "CLOSING",
                "LAST_ACK" => "LAST_ACK",
                "CLOSED" => "CLOSED",
                _ => "UNKNOWN",
            };
        }
    }
    flush(&mut out, pid, &process, proto, &mut name, &mut state);
    out
}

#[cfg(any(target_os = "macos", test))]
fn split_host_port(s: &str) -> (String, u16) {
    let Some((host, port)) = s.rsplit_once(':') else {
        return (s.to_owned(), 0);
    };
    let clean_host = host.trim_start_matches('[').trim_end_matches(']').to_owned();
    let port_num = port.parse::<u16>().unwrap_or(0);
    (clean_host, port_num)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn parses_linux_proc_net_tcp_rows() {
        let sample = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 424242 1 0000000000000000 100 0 0 10 0
";
        let mut owners = HashMap::new();
        owners.insert(424242, (1234, "node".into()));
        let rows = parse_proc_net_table(sample, "TCP", false, false, &owners);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].local_addr, "127.0.0.1");
        assert_eq!(rows[0].local_port, 8080);
        assert_eq!(rows[0].state, "LISTEN");
        assert_eq!(rows[0].pid, 1234);
        assert_eq!(rows[0].process, "node");
    }

    #[test]
    fn parses_macos_lsof_network_rows() {
        let sample = "p512\ncnginx\nPTCP\nn*:8080\nTST=LISTEN\nPTCP\nn127.0.0.1:8080->127.0.0.1:54122\nTST=ESTABLISHED\n";
        let rows = parse_lsof_network(sample);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].local_port, 8080);
        assert_eq!(rows[0].state, "LISTEN");
        assert_eq!(rows[0].process, "nginx");
        assert_eq!(rows[1].remote_port, 54122);
        assert_eq!(rows[1].state, "ESTABLISHED");
    }
}
