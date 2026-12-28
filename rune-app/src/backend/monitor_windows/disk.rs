//! PDH can block while loading a provider. Sample on a separate thread at 1 Hz,
//! independent of the display rate and without delaying the first CPU sample.
use crate::backend::monitor::{CancelToken, DiskSample};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::{
    Win32::System::Performance::*,
    core::{PCWSTR, w},
};

#[derive(Default)]
pub(super) struct Sampler {
    value: Arc<Mutex<Option<(Instant, DiskSample)>>>,
    stop: CancelToken,
}

impl Sampler {
    pub(super) fn start() -> Self {
        let sampler = Self::default();
        let stop = sampler.stop.clone();
        let value = sampler.value.clone();
        let _ = std::thread::Builder::new().name("disk-counters".into()).spawn(move || {
            let mut query = Query::open();
            while stop.sleep(Duration::from_secs(1)) {
                *value.lock().unwrap() = query.collect().map(|d| (Instant::now(), d));
            }
        });
        sampler
    }
    pub(super) fn latest(&self) -> Option<DiskSample> {
        self.value
            .lock()
            .unwrap()
            .filter(|(at, _)| at.elapsed() < Duration::from_secs(4))
            .map(|(_, d)| d)
    }
}
impl Drop for Sampler {
    fn drop(&mut self) {
        self.stop.cancel()
    }
}

use std::collections::HashMap;
use windows::Win32::{
    Storage::FileSystem::*,
    System::{
        IO::DeviceIoControl,
        Ioctl::{DISK_PERFORMANCE, IOCTL_DISK_PERFORMANCE},
    },
};
type Counters = HashMap<u32, DISK_PERFORMANCE>;

struct Query {
    last: Counters,
    names: Vec<u16>,
    frequency: PDH_HCOUNTER,
    query: PDH_HQUERY,
}
impl Drop for Query {
    fn drop(&mut self) {
        if !self.query.is_invalid() {
            unsafe {
                PdhCloseQuery(self.query);
            }
        }
    }
}

fn counters(names: &mut [u16]) -> Counters {
    let mut result = HashMap::new();
    let n = unsafe { QueryDosDeviceW(PCWSTR::null(), Some(names)) } as usize;
    for name in names[..n].split(|c| *c == 0) {
        if name.len() < 14 || name[0] != b'P' as u16 {
            continue;
        }
        let name = String::from_utf16_lossy(name);
        let Some(id) = name.strip_prefix("PhysicalDrive").and_then(|v| v.parse::<u32>().ok()) else {
            continue;
        };
        let path = super::wide(&format!(r"\\.\PhysicalDrive{id}"));
        // No read/write access. Never keep handles between samples (removable media).
        let Ok(h) = (unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                Default::default(),
                None,
            )
        }) else {
            continue;
        };
        let h = super::Handle(h);
        let mut perf = DISK_PERFORMANCE::default();
        let len = std::mem::size_of_val(&perf) as u32;
        let mut returned = 0;
        if unsafe {
            DeviceIoControl(
                h.0,
                IOCTL_DISK_PERFORMANCE,
                None,
                0,
                Some(std::ptr::from_mut(&mut perf).cast()),
                len,
                Some(&mut returned),
                None,
            )
        }
        .is_ok()
            && returned >= len
        {
            result.insert(id, perf);
        }
    }
    result
}

impl Query {
    fn open() -> Self {
        let mut names = vec![0; 65536];
        let last = counters(&mut names);
        let mut q = Self {
            last,
            names,
            frequency: Default::default(),
            query: Default::default(),
        };
        unsafe {
            if PdhOpenQueryW(PCWSTR::null(), 0, &mut q.query) == 0
                && PdhAddEnglishCounterW(
                    q.query,
                    w!(r"\Processor Information(_Total)\Processor Frequency"),
                    0,
                    &mut q.frequency,
                ) == 0
            {
                PdhCollectQueryData(q.query);
            }
        }
        q
    }
    fn collect(&mut self) -> Option<DiskSample> {
        let now = counters(&mut self.names);
        let mut sample = DiskSample::default();
        let (mut count, mut active, mut elapsed, mut ops) = (0u32, 0., 0., 0u64);
        for (id, n) in &now {
            let Some(o) = self.last.get(id) else { continue };
            if n.QueryTime <= o.QueryTime
                || n.BytesRead < o.BytesRead
                || n.BytesWritten < o.BytesWritten
                || n.ReadTime < o.ReadTime
                || n.WriteTime < o.WriteTime
                || n.IdleTime < o.IdleTime
            {
                continue;
            }
            let ticks = (n.QueryTime - o.QueryTime) as f64;
            sample.read += (n.BytesRead - o.BytesRead) as f64 * 1e7 / ticks;
            sample.write += (n.BytesWritten - o.BytesWritten) as f64 * 1e7 / ticks;
            active += (100.0 - 100.0 * (n.IdleTime - o.IdleTime) as f64 / ticks).clamp(0., 100.);
            count += 1;
            elapsed += ((n.ReadTime - o.ReadTime) as f64 + (n.WriteTime - o.WriteTime) as f64) / 1e4;
            ops += n.ReadCount.wrapping_sub(o.ReadCount) as u64 + n.WriteCount.wrapping_sub(o.WriteCount) as u64;
        }
        self.last = now;
        if count == 0 {
            return None;
        }
        sample.active = Some(active / count as f64);
        sample.latency_ms = (ops > 0).then(|| elapsed / ops as f64);
        let mut v = PDH_FMT_COUNTERVALUE::default();
        unsafe {
            if !self.frequency.is_invalid()
                && PdhCollectQueryData(self.query) == 0
                && PdhGetFormattedCounterValue(self.frequency, PDH_FMT_DOUBLE, None, &mut v) == 0
                && v.CStatus <= 1
            {
                sample.mhz = Some(v.Anonymous.doubleValue);
            }
        }
        Some(sample)
    }
}
#[cfg(test)]
mod tests {
    #[test]
    fn process_counter_layout() {
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::offset_of!(super::super::SystemProcessInfo, transferred), 232);
    }
    #[test]
    #[ignore = "requires local physical disk counters"]
    fn live() {
        let mut query = super::Query::open();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let disk = query.collect().unwrap();
        println!("{disk:?}");
        assert!(disk.read >= 0.0 && disk.write >= 0.0);
    }
}
