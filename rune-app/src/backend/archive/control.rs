//! Condvar-based pause/resume/cancel coordination, active-time progress tracking,
//! and decompression-bomb byte budgeting for archive jobs.

use super::ArchiveError;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JobMode {
    #[default]
    Running,
    Paused,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobSnapshot {
    pub mode: JobMode,
    pub current: String,
    pub files_done: u64,
    pub files_total: u64,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub active_elapsed: Duration,
}

impl JobSnapshot {
    pub fn speed_bytes_per_sec(&self) -> f64 {
        let secs = self.active_elapsed.as_secs_f64();
        if secs > 0.005 {
            self.bytes_done as f64 / secs
        } else {
            0.0
        }
    }

    pub fn fraction(&self) -> f32 {
        if self.bytes_total > 0 {
            (self.bytes_done as f64 / self.bytes_total as f64).clamp(0.0, 1.0) as f32
        } else if self.files_total > 0 {
            (self.files_done as f64 / self.files_total as f64).clamp(0.0, 1.0) as f32
        } else {
            0.0
        }
    }

    pub fn eta(&self) -> Option<Duration> {
        if self.mode != JobMode::Running || self.bytes_total <= self.bytes_done {
            return None;
        }
        let speed = self.speed_bytes_per_sec();
        if speed < 1024.0 {
            return None;
        }
        let remaining = (self.bytes_total - self.bytes_done) as f64;
        Some(Duration::from_secs_f64((remaining / speed).min(86_400.0 * 7.0)))
    }
}

struct ModeState {
    mode: JobMode,
    current: String,
    active_elapsed: Duration,
    resumed_at: Option<Instant>,
}

struct SharedControl {
    state: Mutex<ModeState>,
    wake: Condvar,
    paused: AtomicBool,
    cancelled: Arc<AtomicBool>,
    files_done: AtomicU64,
    files_total: AtomicU64,
    bytes_done: AtomicU64,
    bytes_total: AtomicU64,
}

/// Cloneable execution controller for one background archive task.
///
/// Paused workers sleep on a [`Condvar`] rather than polling, and paused wall-clock
/// time is excluded from throughput and ETA calculations.
#[derive(Clone)]
pub struct JobControl {
    inner: Arc<SharedControl>,
}

impl Default for JobControl {
    fn default() -> Self {
        Self::new()
    }
}

impl JobControl {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(SharedControl {
                state: Mutex::new(ModeState {
                    mode: JobMode::Running,
                    current: String::new(),
                    active_elapsed: Duration::ZERO,
                    resumed_at: Some(Instant::now()),
                }),
                wake: Condvar::new(),
                paused: AtomicBool::new(false),
                cancelled: Arc::new(AtomicBool::new(false)),
                files_done: AtomicU64::new(0),
                files_total: AtomicU64::new(0),
                bytes_done: AtomicU64::new(0),
                bytes_total: AtomicU64::new(0),
            }),
        }
    }

    pub fn pause(&self) {
        let mut s = self.inner.state.lock().unwrap();
        if s.mode == JobMode::Running {
            if let Some(started) = s.resumed_at.take() {
                s.active_elapsed += started.elapsed();
            }
            s.mode = JobMode::Paused;
            self.inner.paused.store(true, Ordering::Release);
            self.inner.wake.notify_all();
        }
    }

    pub fn resume(&self) {
        let mut s = self.inner.state.lock().unwrap();
        if s.mode == JobMode::Paused {
            s.mode = JobMode::Running;
            s.resumed_at = Some(Instant::now());
            self.inner.paused.store(false, Ordering::Release);
            self.inner.wake.notify_all();
        }
    }

    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::SeqCst);
        self.inner.paused.store(false, Ordering::Release);
        let mut s = self.inner.state.lock().unwrap();
        if let Some(started) = s.resumed_at.take() {
            s.active_elapsed += started.elapsed();
        }
        s.mode = JobMode::Cancelled;
        self.inner.wake.notify_all();
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Relaxed)
    }

    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.inner.cancelled)
    }

    /// Block cleanly while paused, and abort with [`ArchiveError::Cancelled`] when cancelled.
    pub fn check(&self) -> Result<(), ArchiveError> {
        if self.inner.cancelled.load(Ordering::Relaxed) {
            return Err(ArchiveError::Cancelled);
        }
        if !self.inner.paused.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut s = self.inner.state.lock().unwrap();
        while s.mode == JobMode::Paused {
            s = self.inner.wake.wait(s).unwrap();
        }
        if s.mode == JobMode::Cancelled {
            Err(ArchiveError::Cancelled)
        } else {
            Ok(())
        }
    }

    pub fn set_totals(&self, files: u64, bytes: u64) {
        self.inner.files_total.store(files, Ordering::Relaxed);
        self.inner.bytes_total.store(bytes, Ordering::Relaxed);
    }

    pub fn set_current(&self, name: impl Into<String>) {
        if let Ok(mut s) = self.inner.state.lock() {
            s.current = name.into();
        }
    }

    pub fn inc_files(&self, delta: u64) {
        self.inner.files_done.fetch_add(delta, Ordering::Relaxed);
    }

    pub fn inc_bytes(&self, delta: u64) {
        self.inner.bytes_done.fetch_add(delta, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> JobSnapshot {
        let s = self.inner.state.lock().unwrap();
        let active_elapsed = s.active_elapsed
            + s.resumed_at
                .map_or(Duration::ZERO, |started| started.elapsed());
        JobSnapshot {
            mode: s.mode,
            current: s.current.clone(),
            files_done: self.inner.files_done.load(Ordering::Relaxed),
            files_total: self.inner.files_total.load(Ordering::Relaxed),
            bytes_done: self.inner.bytes_done.load(Ordering::Relaxed),
            bytes_total: self.inner.bytes_total.load(Ordering::Relaxed),
            active_elapsed,
        }
    }
}

/// Sentinel error embedded inside `io::Error` when a decompression-bomb budget trips.
#[derive(Debug)]
struct LimitExceededIo(u64);

impl std::fmt::Display for LimitExceededIo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "decompression limit exceeded ({} bytes)", self.0)
    }
}

impl std::error::Error for LimitExceededIo {}

pub(crate) fn extract_limit_error(err: &io::Error) -> Option<u64> {
    err.get_ref()
        .and_then(|inner| inner.downcast_ref::<LimitExceededIo>())
        .map(|marker| marker.0)
}

/// Thread-safe shared byte budget preventing zip bombs across parallel workers.
#[derive(Clone)]
pub struct ByteBudget {
    limit: Option<u64>,
    used: Arc<AtomicU64>,
}

impl ByteBudget {
    pub fn new(limit: u64) -> Self {
        Self {
            limit: Some(limit),
            used: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn unlimited() -> Self {
        Self {
            limit: None,
            used: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn limit(&self) -> Option<u64> {
        self.limit
    }

    /// Reserves up to `requested` bytes without exceeding the configured limit.
    /// Returns the number of bytes actually reserved (at least 1 when `requested > 0`),
    /// or `SizeLimitExceeded` if the budget is already exhausted.
    fn reserve_io(&self, requested: usize) -> io::Result<usize> {
        if requested == 0 {
            return Ok(0);
        }
        let Some(limit) = self.limit else {
            return Ok(requested);
        };
        let mut cur = self.used.load(Ordering::Relaxed);
        loop {
            let remaining = limit.saturating_sub(cur);
            if remaining == 0 {
                return Err(io::Error::other(LimitExceededIo(limit)));
            }
            let take = (requested as u64).min(remaining);
            match self.used.compare_exchange_weak(
                cur,
                cur + take,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(take as usize),
                Err(actual) => cur = actual,
            }
        }
    }

    fn refund(&self, unused: u64) {
        if self.limit.is_some() && unused > 0 {
            self.used.fetch_sub(unused, Ordering::Relaxed);
        }
    }
}

/// Owned `Read` adapter that cooperates with pause/cancel and reports progress bytes.
pub struct MeteredReader<R> {
    inner: R,
    control: JobControl,
}

impl<R> MeteredReader<R> {
    pub fn new(inner: R, control: JobControl) -> Self {
        Self { inner, control }
    }
}

impl<R: Read> Read for MeteredReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.control
            .check()
            .map_err(|_| io::Error::new(io::ErrorKind::Interrupted, "Operation cancelled"))?;
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.control.inc_bytes(n as u64);
        }
        Ok(n)
    }
}

/// Owned `Write` adapter that cooperates with pause/cancel, enforces [`ByteBudget`], and tracks bytes.
pub struct MeteredWriter<W> {
    inner: W,
    control: JobControl,
    budget: Option<ByteBudget>,
}

impl<W> MeteredWriter<W> {
    pub fn new(inner: W, control: JobControl, budget: Option<ByteBudget>) -> Self {
        Self {
            inner,
            control,
            budget,
        }
    }
}

impl<W: Write> Write for MeteredWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.control
            .check()
            .map_err(|_| io::Error::new(io::ErrorKind::Interrupted, "Operation cancelled"))?;
        if buf.is_empty() {
            return Ok(0);
        }
        let allowed = match &self.budget {
            Some(budget) => budget.reserve_io(buf.len())?,
            None => buf.len(),
        };
        match self.inner.write(&buf[..allowed]) {
            Ok(n) => {
                if n < allowed
                    && let Some(budget) = &self.budget
                {
                    budget.refund((allowed - n) as u64);
                }
                if n > 0 {
                    self.control.inc_bytes(n as u64);
                }
                Ok(n)
            }
            Err(err) => {
                if let Some(budget) = &self.budget {
                    budget.refund(allowed as u64);
                }
                Err(err)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_and_cancel_wake_cleanly_via_condvar() {
        let control = JobControl::new();
        control.pause();
        let worker = control.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(worker.check());
        });
        assert!(rx.recv_timeout(Duration::from_millis(30)).is_err());
        control.resume();
        assert!(rx.recv_timeout(Duration::from_secs(2)).unwrap().is_ok());
        handle.join().unwrap();

        control.cancel();
        assert!(control.check().unwrap_err().is_cancelled());
    }

    #[test]
    fn byte_budget_rejects_excessive_output_and_handles_short_writes() {
        struct ShortWriter {
            written: usize,
        }
        impl Write for ShortWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                let n = buf.len().min(3);
                self.written += n;
                Ok(n)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let budget = ByteBudget::new(10);
        let control = JobControl::new();
        let mut writer = MeteredWriter::new(ShortWriter { written: 0 }, control, Some(budget));
        writer.write_all(&[1u8; 10]).unwrap();
        assert_eq!(writer.inner.written, 10);
        let err = writer.write(&[2u8; 4]).unwrap_err();
        assert_eq!(extract_limit_error(&err), Some(10));
    }
}
