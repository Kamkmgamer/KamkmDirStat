use super::analysis::Row;
use super::{AppState, El, Palette, Report, btn_sm, buttons, job, note};
use std::io;

pub(super) fn view(p: Palette) -> El {
    let controls = buttons().child(
        btn_sm("device-summary", None, "Read device health", false, p)
            .on_press(|s: &mut AppState| job(s, |_| summary())),
    );
    #[cfg(windows)]
    let controls = controls.child(
        btn_sm("manage-startup", None, "Manage startup apps ↗", false, p).on_press(|s: &mut AppState| {
            if let Err(e) = crate::backend::open::open_default("ms-settings:startupapps") {
                s.tools.status = e.to_string();
            }
        }),
    );
    #[cfg(windows)]
    let controls=controls.child(btn_sm("sample-tcp",None,"Measure TCP by process · 2s",false,p)
        .help("Temporarily enable byte counters on established local IPv4 TCP connections. May require administrator rights.")
        .on_press(|s:&mut AppState|job(s,tcp::sample)));
    rune::col()
        .gap(10.)
        .child(note(
            "Health data depends on the hardware, drivers and current account permissions.",
            p,
        ))
        .child(controls)
}

#[cfg(windows)]
fn summary() -> io::Result<Report> {
    use std::os::windows::process::CommandExt;
    // Only fixed commands. Never interpolate a path, profile or other editable value.
    let script = r#"
[Console]::OutputEncoding=[Text.UTF8Encoding]::new()
Get-PhysicalDisk -ErrorAction SilentlyContinue | ForEach-Object {
  $disk=$_
  $r=$disk | Get-StorageReliabilityCounter -ErrorAction SilentlyContinue
  $details=@($disk.HealthStatus, $disk.MediaType, "$([math]::Round($disk.Size/1GB,1)) GiB")
  if ($null -ne $r.Temperature) { $details+="$($r.Temperature) °C" }
  if ($null -ne $r.Wear) { $details+="$($r.Wear)% wear" }
  if ($null -ne $r.PowerOnHours) { $details+="$($r.PowerOnHours) hours" }
  "$($disk.FriendlyName)`t$($details -join ' · ')"
}
Get-CimInstance -Namespace root/wmi -Class MSStorageDriver_FailurePredictStatus -ErrorAction SilentlyContinue | ForEach-Object {
  "SMART · $($_.InstanceName)`tFailure predicted = $($_.PredictFailure)"
}
$design=Get-CimInstance -Namespace root/wmi -Class BatteryStaticData -ErrorAction SilentlyContinue
$charge=Get-CimInstance -Namespace root/wmi -Class BatteryFullChargedCapacity -ErrorAction SilentlyContinue
Get-CimInstance -Namespace root/wmi -Class BatteryStatus -ErrorAction SilentlyContinue | ForEach-Object {
  $b=$_
  $d=($design | Where-Object InstanceName -eq $b.InstanceName).DesignedCapacity
  $f=($charge | Where-Object InstanceName -eq $b.InstanceName).FullChargedCapacity
  $values=@()
  if ($d -gt 0 -and $f -gt 0) { $values+="$([math]::Round(100*$f/$d))% of design capacity" }
  if ($b.Discharging -and $b.DischargeRate -gt 0 -and $b.DischargeRate -lt 1000000) { $values+="$($b.DischargeRate/1000) W discharge" }
  if ($b.Charging -and $b.ChargeRate -gt 0 -and $b.ChargeRate -lt 1000000) { $values+="$($b.ChargeRate/1000) W charging" }
  if ($values.Count) { "Battery`t$($values -join ' · ')" }
}
Get-CimInstance -Namespace root/LibreHardwareMonitor -Class Sensor -ErrorAction SilentlyContinue | Where-Object {
  $_.Name -like 'CPU Package*' -and $_.SensorType -in @('Temperature','Power')
} | ForEach-Object { "$($_.Name) · $($_.SensorType)`t$($_.Value) $(if ($_.SensorType -eq 'Power'){'W'}else{'°C'})" }
"#;
    let root = std::env::var_os("SystemRoot").ok_or_else(|| io::Error::other("Missing Windows directory."))?;
    let output = std::process::Command::new(
        std::path::PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"),
    )
    .args(["-NoProfile", "-NonInteractive", "-Command", script])
    .creation_flags(0x08000000)
    .output()?;
    let rows: Vec<_> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(path, detail)| Row {
            path: path.into(),
            detail: detail.into(),
            ..Default::default()
        })
        .collect();
    if rows.is_empty() {
        return Err(io::Error::other(
            "No health readings available. Check your storage driver or account permissions.",
        ));
    }
    Ok(Report {
        rows,
        description: "Local hardware · snapshot on request · missing sensor readings are omitted".into(),
    })
}

#[cfg(not(windows))]
fn summary() -> io::Result<Report> {
    let components = sysinfo::Components::new_with_refreshed_list();
    let rows: Vec<_> = components
        .list()
        .iter()
        .filter_map(|v| {
            v.temperature().map(|t| Row {
                path: v.label().into(),
                detail: format!("{t:.1} °C"),
                ..Default::default()
            })
        })
        .collect();
    if rows.is_empty() {
        return Err(io::Error::other("No temperature sensors available."));
    }
    Ok(Report {
        rows,
        description: "Temperature sensors".into(),
    })
}

#[cfg(windows)]
mod tcp {
    use super::*;
    use crate::{backend::net_ports, format::format_rate};
    use std::{
        collections::HashMap,
        net::Ipv4Addr,
        sync::atomic::{AtomicBool, Ordering},
        time::{Duration, Instant},
    };
    use windows::Win32::NetworkManagement::IpHelper::*;

    struct Connection {
        row: MIB_TCPROW_LH,
        enabled_here: bool,
    }
    impl Connection {
        fn read(&self) -> Option<(bool, u64, u64)> {
            let mut state = [0u8; 1];
            let mut data = TCP_ESTATS_DATA_ROD_v0::default();
            // The IP Helper binding takes an aligned output struct as a byte slice.
            let status = unsafe {
                let out = std::slice::from_raw_parts_mut(
                    std::ptr::from_mut(&mut data).cast::<u8>(),
                    std::mem::size_of_val(&data),
                );
                GetPerTcpConnectionEStats(
                    &self.row,
                    TcpConnectionEstatsData,
                    Some(&mut state),
                    0,
                    None,
                    0,
                    Some(out),
                    0,
                )
            };
            (status == 0).then_some((state[0] != 0, data.DataBytesIn, data.DataBytesOut))
        }
        fn start(p: &net_ports::PortEntry) -> Option<(Self, u64, u64)> {
            let addr = |addr: &str| addr.parse::<Ipv4Addr>().ok().map(|v| u32::from_ne_bytes(v.octets()));
            let mut c = Self {
                row: MIB_TCPROW_LH {
                    Anonymous: MIB_TCPROW_LH_0 { dwState: 5 },
                    dwLocalAddr: addr(&p.local_addr)?,
                    dwLocalPort: p.local_port.to_be() as u32,
                    dwRemoteAddr: addr(&p.remote_addr)?,
                    dwRemotePort: p.remote_port.to_be() as u32,
                },
                enabled_here: false,
            };
            let (enabled, rx, tx) = c.read()?;
            if enabled {
                return Some((c, rx, tx));
            }
            if unsafe { SetPerTcpConnectionEStats(&c.row, TcpConnectionEstatsData, &[1], 0, 0) } != 0 {
                return None;
            }
            c.enabled_here = true;
            let (true, rx, tx) = c.read()? else {
                return None;
            };
            Some((c, rx, tx))
        }
    }
    impl Drop for Connection {
        fn drop(&mut self) {
            if self.enabled_here {
                unsafe {
                    SetPerTcpConnectionEStats(&self.row, TcpConnectionEstatsData, &[0], 0, 0);
                }
            }
        }
    }
    pub(super) fn sample(stop: &AtomicBool) -> io::Result<Report> {
        let entries = net_ports::list_connections().map_err(io::Error::other)?;
        let mut connections = vec![];
        let mut skipped = 0;
        for p in entries
            .iter()
            .filter(|p| p.proto == "TCP" && p.state == "ESTABLISHED" && !p.local_addr.contains(':'))
        {
            if let Some(sample) = Connection::start(p) {
                connections.push((p, sample));
            } else {
                skipped += 1;
            }
        }
        if connections.is_empty() {
            return Err(io::Error::other(if skipped > 0 {
                "Counter access unavailable. Try running as administrator."
            } else {
                "No established IPv4 TCP connections."
            }));
        }
        let start = Instant::now();
        for _ in 0..20 {
            if stop.load(Ordering::Relaxed) {
                return Err(io::Error::other("Stopped."));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let seconds = start.elapsed().as_secs_f64();
        let mut totals = HashMap::<(u32, String), (u64, u64)>::new();
        for (p, (counter, rx, tx)) in connections {
            if let Some((true, a, b)) = counter.read()
                && a >= rx
                && b >= tx
            {
                let rates = totals.entry((p.pid, p.process.clone())).or_default();
                rates.0 += a - rx;
                rates.1 += b - tx;
            } else {
                skipped += 1;
            }
        }
        let mut totals: Vec<_> = totals.into_iter().collect();
        totals.sort_by_key(|(_, v)| std::cmp::Reverse(v.0 + v.1));
        Ok(Report {
            description: format!("Established IPv4 TCP connections only · {skipped} unavailable or closed"),
            rows: totals
                .into_iter()
                .map(|((pid, name), (r, w))| Row {
                    path: format!("{name} · PID {pid}"),
                    detail: format!(
                        "Received {} · Sent {}",
                        format_rate(r as f64 / seconds),
                        format_rate(w as f64 / seconds)
                    ),
                    ..Default::default()
                })
                .collect(),
        })
    }
}
