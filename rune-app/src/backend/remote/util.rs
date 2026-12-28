//! Small helpers shared by the scan methods: timers and cancellation hooks that close a
//! channel to unblock a stalled read (Go's `time.AfterFunc` and `context.AfterFunc`), and
//! header reading with both.

use super::{CancelToken, HEADER_TIMEOUT};
use std::io::{BufRead, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

/// Runs `f` once after `d` unless dropped first (Go's `time.AfterFunc` with `Stop`).
/// Backed by the shared SSH Tokio runtime instead of spawning an OS thread per RPC.
pub(crate) struct Deadline {
    task: tokio::task::JoinHandle<()>,
    fired: Arc<AtomicBool>,
}

impl Deadline {
    pub(crate) fn new(d: Duration, f: impl FnOnce() + Send + 'static) -> Deadline {
        let fired = Arc::new(AtomicBool::new(false));
        let flag = fired.clone();
        let task = crate::backend::sshc::rt().spawn(async move {
            tokio::time::sleep(d).await;
            flag.store(true, Ordering::SeqCst);
            f();
        });
        Deadline { task, fired }
    }

    /// Whether the time ran out.
    pub(crate) fn fired(&self) -> bool {
        self.fired.load(Ordering::SeqCst)
    }
}

impl Drop for Deadline {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Runs `f` if `cancel` is cancelled while the hook is alive (Go's `context.AfterFunc`).
pub(crate) struct Hook(Arc<AtomicBool>);

impl Hook {
    pub(crate) fn new(cancel: &CancelToken, f: impl FnOnce() + Send + 'static) -> Hook {
        let armed = Arc::new(AtomicBool::new(true));
        let a = armed.clone();
        cancel.on_cancel(move || {
            if a.load(Ordering::SeqCst) {
                f();
            }
        });
        Hook(armed)
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// How waiting for a program's header line ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Header {
    /// The rest of the header line ("" when the output ended without one).
    Line(String),
    /// Nothing within [`HEADER_TIMEOUT`]; the channel was closed.
    Timeout,
    /// The scan was cancelled; the channel was closed.
    Cancelled,
}

/// Reads the first line starting with `prefix`, skipping login banners, closing the channel
/// through `abort` on timeout or cancellation.
pub(crate) fn read_header<R: BufRead>(
    r: &mut R,
    prefix: &str,
    abort: Arc<dyn Fn() + Send + Sync>,
    cancel: &CancelToken,
    timeout: Duration,
) -> Header {
    let timer = {
        let abort = abort.clone();
        Deadline::new(timeout, move || abort())
    };
    let hook = Hook::new(cancel, move || abort());
    let line = crate::backend::monitor_proto::read_header(r, prefix);
    drop(hook);
    if cancel.is_cancelled() {
        return Header::Cancelled;
    }
    if timer.fired() {
        return Header::Timeout;
    }
    Header::Line(line)
}

/// [`read_header`] with the usual [`HEADER_TIMEOUT`].
pub(crate) fn read_header_default<R: BufRead>(
    r: &mut R,
    prefix: &str,
    abort: Arc<dyn Fn() + Send + Sync>,
    cancel: &CancelToken,
) -> Header {
    read_header(r, prefix, abort, cancel, header_timeout())
}

/// The header timeout; tests shorten it.
pub(crate) fn header_timeout() -> Duration {
    #[cfg(test)]
    {
        if let Some(d) = TEST_HEADER_TIMEOUT.with(|t| t.get()) {
            return d;
        }
    }
    HEADER_TIMEOUT
}

#[cfg(test)]
thread_local! {
    /// A shorter header timeout for the current test thread.
    pub(crate) static TEST_HEADER_TIMEOUT: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
}

/// Counts the bytes read through it.
pub(crate) struct Counting<R> {
    pub inner: R,
    pub count: u64,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.count += n as u64;
        Ok(n)
    }
}

/// Quotes `s` as one word for a POSIX shell (wire.ShellQuote).
pub(crate) fn shell_quote(s: &str) -> String {
    crate::backend::monitor_proto::shell_quote(s)
}

/// Waits up to `d` for `f` to finish on another thread; false when it did not.
pub(crate) fn wait_for(d: Duration, f: impl FnOnce() + Send + 'static) -> bool {
    let (tx, rx) = mpsc::channel::<()>();
    let _ = std::thread::Builder::new().name("remote-wait".into()).spawn(move || {
        f();
        let _ = tx.send(());
    });
    rx.recv_timeout(d).is_ok()
}
