//! Client for the monitor protocol of `internal/monitor/remote_monitor.py`.
//!
//! The script prints a header line (`SSM1 gzip`, or `SSM1 unsupported` without /proc;
//! the SSH command prints `SSM1 unavailable` without Python 3), then sends messages as a
//! 4-byte big-endian length followed by gzip-compressed JSON: a `hello`, a `sample` about
//! once a second, a `result` for each request, or an `error`. Requests go to its standard
//! input as JSON lines (see [`MonitorAction`]).
//!
//! Everything here works over any blocking `Read` and `Write`: a local child process's
//! pipes on Linux, or an SSH exec channel for servers. Port of the protocol half of
//! monitor.go and of internal/wire.

// Public API for the UI and the SSH backend; parts are wired up in a later round.
#![allow(dead_code)]

use super::monitor::{
    ActionResult, GpuSample, MonitorAction, MonitorHello, MonitorSample, NetIfaceSample, ProcessSample, RunContext,
    RunError, round1, sum_network,
};
use serde::Deserialize;
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

/// The sampler, embedded unchanged from the Go app.
pub const REMOTE_MONITOR_SCRIPT: &str = include_str!("../../../internal/monitor/remote_monitor.py");

/// The header line's prefix.
pub const HEADER_PREFIX: &str = "SSM1 ";
/// How long the script may take to send its header.
pub const HEADER_TIMEOUT: Duration = Duration::from_secs(20);

const MAX_FRAME: u32 = 8 << 20; // compressed
const MAX_MESSAGE: u64 = 32 << 20; // JSON
const MAX_HEADER_SCAN: usize = 64 << 10;

/// Quotes `s` as one word for a POSIX shell.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The command to run on a server over SSH: the script with Python 3, or a header saying
/// Python is missing.
pub fn remote_command() -> String {
    format!(
        "if command -v python3 >/dev/null 2>&1; then exec python3 -u -c {}; else printf 'SSM1 unavailable\\n'; fi",
        shell_quote(REMOTE_MONITOR_SCRIPT)
    )
}

/// How frames are encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameEncoding {
    /// gzip-compressed JSON, as the script sends.
    Gzip,
    /// Plain JSON.
    Json,
}

impl FrameEncoding {
    /// The encoding a header names, or None when the header is not a working monitor.
    pub fn from_header(header: &str) -> Option<Self> {
        match header {
            "gzip" => Some(FrameEncoding::Gzip),
            "json" | "plain" => Some(FrameEncoding::Json),
            _ => None,
        }
    }
}

/// Skips any login banner and returns the rest of the first line that starts with
/// `prefix`, trimmed, or "" if there is none in the first 64 KiB (wire.Header).
pub fn read_header<R: BufRead>(r: &mut R, prefix: &str) -> String {
    let mut size = 0usize;
    let mut line = Vec::new();
    while size < MAX_HEADER_SCAN {
        line.clear();
        let limit = (MAX_HEADER_SCAN - size) as u64;
        let n = match r.by_ref().take(limit).read_until(b'\n', &mut line) {
            Ok(n) => n,
            Err(_) => return String::new(),
        };
        if n == 0 {
            return String::new();
        }
        size += n;
        let text = String::from_utf8_lossy(&line);
        if let Some(rest) = text.strip_prefix(prefix) {
            return rest.trim().to_string();
        }
        if !line.ends_with(b"\n") {
            return String::new();
        }
    }
    String::new()
}

fn read_full<R: Read>(r: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// Reads one message into reusable `payload` and `data` buffers (returning JSON in `data`).
/// Errors read like Go's: "EOF" at a clean end, "unexpected EOF" in the middle of a frame.
pub fn read_frame_into<R: Read>(
    r: &mut R,
    encoding: FrameEncoding,
    payload: &mut Vec<u8>,
    data: &mut Vec<u8>,
) -> Result<(), String> {
    let mut len = [0u8; 4];
    let n = read_full(r, &mut len).map_err(|e| e.to_string())?;
    if n == 0 {
        return Err("EOF".into());
    }
    if n < 4 {
        return Err("unexpected EOF".into());
    }
    let length = u32::from_be_bytes(len);
    if length == 0 || length > MAX_FRAME {
        return Err("The remote report frame is too large.".into());
    }
    payload.resize(length as usize, 0);
    if read_full(r, payload).map_err(|e| e.to_string())? < payload.len() {
        return Err("unexpected EOF".into());
    }
    // Accept either encoding whatever the header said: gzip starts with 1f 8b.
    let gzipped = payload.starts_with(&[0x1f, 0x8b]) || (encoding == FrameEncoding::Gzip && !payload.starts_with(b"{"));
    data.clear();
    if gzipped {
        flate2::read::GzDecoder::new(&payload[..])
            .take(MAX_MESSAGE + 1)
            .read_to_end(data)
            .map_err(|e| format!("gzip: {e}"))?;
    } else {
        std::mem::swap(payload, data);
    }
    if data.len() as u64 > MAX_MESSAGE {
        return Err("The remote report is too large.".into());
    }
    Ok(())
}

/// Reads one message and returns its JSON. Errors read like Go's: "EOF" at a clean end,
/// "unexpected EOF" in the middle of a frame.
pub fn read_frame<R: Read>(r: &mut R, encoding: FrameEncoding) -> Result<Vec<u8>, String> {
    let mut payload = Vec::new();
    let mut data = Vec::new();
    read_frame_into(r, encoding, &mut payload, &mut data)?;
    Ok(data)
}

/// Writes `value` as one gzip frame, as the script does (wire.Write).
pub fn write_frame<W: Write, T: serde::Serialize>(w: &mut W, value: &T) -> std::io::Result<()> {
    let data = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(3));
    z.write_all(&data)?;
    let payload = z.finish()?;
    w.write_all(&(payload.len() as u32).to_be_bytes())?;
    w.write_all(&payload)?;
    w.flush()
}

/// The JSON line that sends `a` to the script.
pub fn encode_request(a: &MonitorAction) -> Vec<u8> {
    let mut line = serde_json::to_vec(a).unwrap_or_default();
    line.push(b'\n');
    line
}

/// One message from the script.
#[derive(Debug, Clone, PartialEq)]
pub enum ProtoMessage {
    Hello(MonitorHello),
    Sample(Box<MonitorSample>),
    Result(ActionResult),
    /// The script failed; the text is for the user.
    Error(String),
}

/// How to read samples.
#[derive(Debug, Clone)]
pub struct ProtocolOptions {
    /// Set when the script runs on this computer (KAMKM_LOCAL=1) to this app's PID: its
    /// child processes are marked protected.
    pub local_app_pid: Option<u32>,
    pub header_timeout: Duration,
}

impl Default for ProtocolOptions {
    fn default() -> Self {
        ProtocolOptions { local_app_pid: None, header_timeout: HEADER_TIMEOUT }
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct WireCpu {
    total: f64,
    user: f64,
    system: f64,
    iowait: Option<f64>,
    cores: Vec<f64>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct WireMemory {
    total: f64,
    available: f64,
    used: f64,
    free: f64,
    buffers: f64,
    cached: f64,
    shmem: f64,
    dirty: f64,
    swap_total: f64,
    swap_used: f64,
    commit_used: Option<f64>,
    commit_limit: Option<f64>,
    wired: Option<f64>,
    compressed: Option<f64>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct WireGpu {
    vendor: String,
    name: String,
    util: Option<f64>,
    mem_used: Option<f64>,
    mem_total: Option<f64>,
    temp: Option<f64>,
    power: Option<f64>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct WireInterface {
    name: String,
    rx: f64,
    tx: f64,
    rx_total: f64,
    tx_total: f64,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct WireProcess {
    io: Option<[f64; 2]>,
    pid: f64,
    ppid: f64,
    start: f64,
    name: String,
    user: String,
    own: bool,
    cpu: f64,
    rss: f64,
    mem: f64,
    kernel: bool,
    protected: bool,
    cmd: String,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct WireSample {
    disk: Option<super::monitor::DiskSample>,
    time: f64,
    uptime: f64,
    load: Vec<f64>,
    cpu: WireCpu,
    memory: WireMemory,
    gpus: Vec<WireGpu>,
    gpu_note: String,
    network: Vec<WireInterface>,
    processes: Vec<WireProcess>,
    process_activity: Vec<WireProcess>,
    process_count: usize,
}

fn bytes(v: f64) -> u64 {
    if v.is_finite() && v > 0.0 { v as u64 } else { 0 }
}

fn convert_process(p: WireProcess, local_app_pid: Option<u32>) -> ProcessSample {
    let ppid = bytes(p.ppid) as u32;
    ProcessSample {
        pid: bytes(p.pid) as u32,
        name: p.name,
        user: p.user,
        cpu_pct: p.cpu.max(0.0) as f32,
        mem_bytes: bytes(p.rss),
        start_time: bytes(p.start),
        ppid,
        own: p.own,
        mem_pct: p.mem.max(0.0) as f32,
        kernel: p.kernel,
        protected: p.protected || (local_app_pid.is_some() && Some(ppid) == local_app_pid),
        cmd: p.cmd,
        io_bps: p.io,
    }
}

#[derive(Deserialize)]
struct MsgType<'a> {
    #[serde(rename = "type", borrow)]
    kind: Option<std::borrow::Cow<'a, str>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct WireError {
    error: String,
}

fn convert_wire_sample(w: WireSample, hello: Option<&MonitorHello>, opts: &ProtocolOptions) -> MonitorSample {
    let hello = hello.cloned().unwrap_or_default();
    // Run locally, the script also lists every process for the history; use that list.
    let complete = !w.process_activity.is_empty() || w.process_count == w.processes.len();
    let rows = if w.process_activity.is_empty() { w.processes } else { w.process_activity };
    let processes: Vec<ProcessSample> = rows.into_iter().map(|p| convert_process(p, opts.local_app_pid)).collect();
    let m = &w.memory;
    let mut s = MonitorSample {
        timestamp_ms: if w.time > 0.0 { (w.time * 1000.0) as i64 } else { chrono::Utc::now().timestamp_millis() },
        host_name: hello.host,
        os_name: hello.system,
        cpu_brand: hello.cpu_model,
        uptime_secs: bytes(w.uptime),
        cpu_pct: w.cpu.total as f32,
        cpu_user_pct: w.cpu.user as f32,
        cpu_kernel_pct: w.cpu.system as f32,
        cpu_iowait_pct: w.cpu.iowait.map(|v| v as f32),
        per_core: w.cpu.cores.iter().map(|&c| round1(c) as f32).collect(),
        load_avg: w.load,
        mem_total: bytes(m.total),
        mem_used: bytes(m.used),
        mem_available: bytes(m.available),
        mem_cached: bytes(m.cached),
        mem_free: bytes(m.free),
        mem_buffers: bytes(m.buffers),
        mem_dirty: bytes(m.dirty),
        mem_shmem: bytes(m.shmem),
        mem_wired: m.wired.map(bytes),
        mem_compressed: m.compressed.map(bytes),
        commit_used: m.commit_used.map(bytes),
        commit_limit: m.commit_limit.map(bytes),
        swap_total: bytes(m.swap_total),
        swap_used: bytes(m.swap_used),
        gpus: w
            .gpus
            .iter()
            .map(|g| GpuSample::new(&g.vendor, &g.name, g.util, g.mem_used, g.mem_total, g.temp, g.power))
            .collect(),
        gpu_note: w.gpu_note,
        disk: w.disk,
        interfaces: w
            .network
            .iter()
            .map(|i| NetIfaceSample {
                name: i.name.clone(),
                rx_bps: i.rx.max(0.0),
                tx_bps: i.tx.max(0.0),
                total_rx: bytes(i.rx_total),
                total_tx: bytes(i.tx_total),
            })
            .collect(),
        total_process_count: if w.process_count > 0 { w.process_count } else { processes.len() },
        processes,
        processes_complete: complete,
        ..Default::default()
    };
    sum_network(&mut s);
    s
}

/// Turns a `sample` message into the sample model. `hello` fills the host, OS and CPU names.
pub fn convert_sample(value: serde_json::Value, hello: Option<&MonitorHello>, opts: &ProtocolOptions) -> Result<MonitorSample, String> {
    let w: WireSample = serde_json::from_value(value).map_err(|_| "The monitor sent an invalid message.".to_string())?;
    Ok(convert_wire_sample(w, hello, opts))
}

/// Fast prefix scan for `{"type":"<kind>"...}` so `parse_message` parses JSON in a single pass
/// in the common case where `"type"` is the first key. Returns `None` if `"type"` is not first
/// or contains escapes, in which case `parse_message` falls back to `MsgType`.
fn fast_msg_type(data: &[u8]) -> Option<&str> {
    let skip_ws = |mut i: usize| -> usize {
        while i < data.len() && matches!(data[i], b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        }
        i
    };
    let mut i = skip_ws(0);
    if data.get(i) != Some(&b'{') {
        return None;
    }
    i = skip_ws(i + 1);
    const TYPE_KEY: &[u8] = b"\"type\"";
    if !data.get(i..)?.starts_with(TYPE_KEY) {
        return None;
    }
    i = skip_ws(i + TYPE_KEY.len());
    if data.get(i) != Some(&b':') {
        return None;
    }
    i = skip_ws(i + 1);
    if data.get(i) != Some(&b'"') {
        return None;
    }
    i += 1;
    let start = i;
    while i < data.len() {
        match data[i] {
            b'"' => return std::str::from_utf8(&data[start..i]).ok(),
            b'\\' | 0x00..=0x1f => return None,
            _ => i += 1,
        }
    }
    None
}

/// Reads one message's JSON. Unknown or malformed messages are errors with Go's wording.
pub fn parse_message(data: &[u8], hello: Option<&MonitorHello>, opts: &ProtocolOptions) -> Result<ProtoMessage, String> {
    let invalid = || "The monitor sent an invalid message.".to_string();
    if let Some(kind) = fast_msg_type(data) {
        return match kind {
            "hello" => Ok(ProtoMessage::Hello(serde_json::from_slice(data).map_err(|_| invalid())?)),
            "sample" => {
                let w: WireSample = serde_json::from_slice(data).map_err(|_| invalid())?;
                Ok(ProtoMessage::Sample(Box::new(convert_wire_sample(w, hello, opts))))
            }
            "result" => Ok(ProtoMessage::Result(serde_json::from_slice(data).map_err(|_| invalid())?)),
            "error" => {
                let e: WireError = serde_json::from_slice(data).map_err(|_| invalid())?;
                Ok(ProtoMessage::Error(e.error))
            }
            _ => {
                // Ensure malformed JSON with an unknown `"type"` prefix still reports invalid JSON.
                let _: MsgType<'_> = serde_json::from_slice(data).map_err(|_| invalid())?;
                Err("The monitor sent an unknown message.".into())
            }
        };
    }
    // Fallback when `"type"` is not the first JSON key.
    let tag: MsgType<'_> = serde_json::from_slice(data).map_err(|_| invalid())?;
    match tag.kind.as_deref().unwrap_or_default() {
        "hello" => Ok(ProtoMessage::Hello(serde_json::from_slice(data).map_err(|_| invalid())?)),
        "sample" => {
            let w: WireSample = serde_json::from_slice(data).map_err(|_| invalid())?;
            Ok(ProtoMessage::Sample(Box::new(convert_wire_sample(w, hello, opts))))
        }
        "result" => Ok(ProtoMessage::Result(serde_json::from_slice(data).map_err(|_| invalid())?)),
        "error" => {
            let e: WireError = serde_json::from_slice(data).map_err(|_| invalid())?;
            Ok(ProtoMessage::Error(e.error))
        }
        _ => Err("The monitor sent an unknown message.".into()),
    }
}

/// The meaning of a header that is not a working monitor, for the user.
pub fn header_error(header: &str, where_: &str) -> String {
    if header == "unsupported" {
        format!("Monitoring needs Linux; {where_} has no /proc file system.")
    } else {
        format!("Monitoring needs Python 3 on {where_}.")
    }
}

/// A synchronous client over one reader and writer, for callers that drive the protocol
/// themselves. [`run_protocol`] is the threaded version a session uses.
pub struct ProtocolClient<R: Read, W: Write> {
    reader: BufReader<R>,
    writer: W,
    encoding: FrameEncoding,
    hello: Option<MonitorHello>,
    options: ProtocolOptions,
    payload_buf: Vec<u8>,
    data_buf: Vec<u8>,
}

impl<R: Read, W: Write> ProtocolClient<R, W> {
    pub fn new(reader: R, writer: W, options: ProtocolOptions) -> Self {
        ProtocolClient {
            reader: BufReader::with_capacity(64 << 10, reader),
            writer,
            encoding: FrameEncoding::Gzip,
            hello: None,
            options,
            payload_buf: Vec::new(),
            data_buf: Vec::new(),
        }
    }

    /// Reads the header line. `where_` names the computer in errors ("the server").
    pub fn read_header(&mut self, where_: &str) -> Result<(), String> {
        let header = read_header(&mut self.reader, HEADER_PREFIX);
        self.encoding = FrameEncoding::from_header(&header).ok_or_else(|| header_error(&header, where_))?;
        Ok(())
    }

    /// The next message. An `error` message from the script is returned as an error.
    pub fn next_message(&mut self) -> Result<ProtoMessage, String> {
        read_frame_into(&mut self.reader, self.encoding, &mut self.payload_buf, &mut self.data_buf)
            .map_err(|e| format!("The monitor stopped unexpectedly: {e}"))?;
        let message = parse_message(&self.data_buf, self.hello.as_ref(), &self.options)?;
        match &message {
            ProtoMessage::Hello(h) => self.hello = Some(h.clone()),
            ProtoMessage::Error(e) => return Err(e.clone()),
            _ => {}
        }
        Ok(message)
    }

    /// Sends a request.
    pub fn send(&mut self, a: &MonitorAction) -> std::io::Result<()> {
        self.writer.write_all(&encode_request(a))?;
        self.writer.flush()
    }

    /// Asks the script to finish.
    pub fn close(&mut self) -> std::io::Result<()> {
        self.writer.write_all(b"{\"type\":\"close\"}\n")?;
        self.writer.flush()
    }

    pub fn hello(&self) -> Option<&MonitorHello> {
        self.hello.as_ref()
    }
}

enum Event {
    Header(String),
    Frame(Vec<u8>),
    Failed(String),
}

/// Talks to `remote_monitor.py` over its standard output (`reader`) and input (`writer`),
/// publishing what it sends through `ctx` and sending `ctx`'s queued actions, until the
/// script stops, fails or `ctx` is cancelled. `abort` closes the connection; it is called
/// when a write fails, and the caller should call it (or close the transport) after this
/// returns so the reading thread ends. `where_` names the computer in errors ("the
/// server", "this computer"). Port of monitor.go's monitorProtocol.
pub fn run_protocol<R, W>(
    reader: R,
    writer: W,
    abort: Arc<dyn Fn() + Send + Sync>,
    where_: &str,
    ctx: &RunContext,
    opts: &ProtocolOptions,
) -> Result<(), RunError>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    let (tx, rx) = mpsc::sync_channel::<Event>(8);
    let (recycle_tx, recycle_rx) = mpsc::sync_channel::<Vec<u8>>(8);
    let spawned = std::thread::Builder::new().name("monitor-read".into()).spawn(move || {
        let mut r = BufReader::with_capacity(64 << 10, reader);
        let header = read_header(&mut r, HEADER_PREFIX);
        let encoding = FrameEncoding::from_header(&header);
        if tx.send(Event::Header(header)).is_err() {
            return;
        }
        let Some(encoding) = encoding else { return };
        let mut payload = Vec::new();
        loop {
            let mut data = recycle_rx.try_recv().unwrap_or_default();
            match read_frame_into(&mut r, encoding, &mut payload, &mut data) {
                Ok(()) => {
                    if tx.send(Event::Frame(data)).is_err() {
                        return;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Event::Failed(e));
                    return;
                }
            }
        }
    });
    if let Err(e) = spawned {
        return Err(RunError::Failed(format!("Could not start the monitor: {e}")));
    }

    let tick = Duration::from_millis(100);
    let deadline = Instant::now() + opts.header_timeout;
    let header = loop {
        if ctx.cancel.is_cancelled() {
            return Err(RunError::Canceled);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(RunError::Failed(format!("The monitor did not start on {where_} in time.")));
        }
        match rx.recv_timeout(tick.min(deadline - now)) {
            Ok(Event::Header(h)) => break h,
            Ok(_) => break String::new(),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break String::new(),
        }
    };
    if FrameEncoding::from_header(&header).is_none() {
        return Err(RunError::Failed(header_error(&header, where_)));
    }

    let stop = Arc::new(AtomicBool::new(false));
    {
        let (stop, cancel, actions, abort) = (stop.clone(), ctx.cancel.clone(), ctx.actions.clone(), abort.clone());
        let sample_ms = ctx.sample_ms.clone();
        let mut writer = writer;
        let _ = std::thread::Builder::new().name("monitor-write".into()).spawn(move || {
            let mut sent = 1000;
            while !stop.load(Ordering::SeqCst) && !cancel.is_cancelled() {
                let ms = sample_ms.load(Ordering::Relaxed);
                if ms != sent {
                    if writeln!(writer, "{{\"type\":\"interval\",\"ms\":{ms}}}").and_then(|_| writer.flush()).is_err() {
                        abort();
                        return;
                    }
                    sent = ms;
                }
                if let Some(a) = actions.recv_timeout(tick) {
                    let line = encode_request(&a);
                    drop(a);
                    if writer.write_all(&line).and_then(|_| writer.flush()).is_err() {
                        abort();
                        return;
                    }
                }
            }
            // Dropping the writer closes the script's input, which ends it.
        });
    }

    let mut hello: Option<MonitorHello> = None;
    let result = loop {
        match rx.recv_timeout(tick) {
            Ok(Event::Frame(mut data)) => {
                let parsed = parse_message(&data, hello.as_ref(), opts);
                data.clear();
                if data.capacity() <= (1 << 20) {
                    let _ = recycle_tx.try_send(data);
                }
                let current = match parsed {
                    Err(e) => break Err(RunError::Failed(e)),
                    Ok(ProtoMessage::Hello(h)) => {
                        hello = Some(h.clone());
                        ctx.set_hello(h)
                    }
                    Ok(ProtoMessage::Sample(s)) => ctx.publish_sample(*s),
                    Ok(ProtoMessage::Result(r)) => ctx.add_result(r),
                    Ok(ProtoMessage::Error(e)) => break Err(RunError::Failed(e)),
                };
                if !current {
                    break Err(RunError::Canceled);
                }
            }
            Ok(Event::Header(_)) => {}
            Ok(Event::Failed(e)) => {
                if ctx.cancel.is_cancelled() {
                    break Err(RunError::Canceled);
                }
                break Err(RunError::Failed(format!("The monitor stopped unexpectedly: {e}")));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if ctx.cancel.is_cancelled() {
                    break Err(RunError::Canceled);
                }
                break Err(RunError::Failed("The monitor stopped unexpectedly: EOF".into()));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if ctx.cancel.is_cancelled() {
                    break Err(RunError::Canceled);
                }
            }
        }
    };
    stop.store(true, Ordering::SeqCst);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::monitor::{CancelToken, MonitorStatus, Updater, action_queue};
    use serde_json::json;
    use std::io::Cursor;
    use std::sync::Mutex;

    fn frames(header: &str, messages: &[serde_json::Value]) -> Vec<u8> {
        let mut out = format!("Welcome to the server\n{header}\n").into_bytes();
        for m in messages {
            write_frame(&mut out, m).unwrap();
        }
        out
    }

    fn hello() -> serde_json::Value {
        json!({"type": "hello", "platform": "linux", "privilege": "sudo-password", "user": "kamal", "host": "box",
               "system": "Linux 6.8.0", "machine": "x86_64", "cpuModel": "AMD EPYC"})
    }

    /// A sample as remote_monitor.py sends it, trimmed.
    fn sample(activity: bool) -> serde_json::Value {
        let rows = json!([
            {"pid": 1, "ppid": 0, "start": 5, "name": "systemd", "user": "root", "own": false, "cpu": 0.0, "rss": 12_000_000,
             "mem": 0.1, "kernel": false, "cmd": "/sbin/init", "protected": true},
            {"pid": 4242, "ppid": 1, "start": 991, "name": "python3", "user": "kamal", "own": true, "cpu": 12.5, "rss": 80_000_000,
             "mem": 1.25, "kernel": false, "cmd": "python3 -u -c", "protected": false}
        ]);
        let unchosen = json!({"pid": 77, "ppid": 4000, "start": 3, "name": "child", "user": "kamal", "own": true, "cpu": 0.0,
                              "rss": 1000, "mem": 0.0, "kernel": false});
        let mut activity_rows = rows.as_array().unwrap().clone();
        activity_rows.push(unchosen);
        json!({"type": "sample", "time": 1_700_000_000.5, "uptime": 3600.7, "load": [0.5, 0.25, 0.1],
               "cpu": {"total": 25.0, "user": 20.0, "system": 4.0, "iowait": 1.0, "cores": [50.0, 0.0]},
               "memory": {"total": 8_000_000_000i64, "available": 6_000_000_000i64, "used": 2_000_000_000i64, "free": 1_000_000_000,
                          "buffers": 100, "cached": 3_000_000_000i64, "shmem": 5, "dirty": 7, "swapTotal": 1000, "swapUsed": 10},
               "gpus": [{"vendor": "NVIDIA", "name": "RTX 4090", "util": 33.0, "memUsed": 1048576.0, "memTotal": 25769803776.0,
                         "temp": 51.0, "power": null}],
               "gpuNote": "",
               "network": [{"name": "eth0", "rx": 100.0, "tx": 50.0, "rxTotal": 10, "txTotal": 20},
                           {"name": "wlan0", "rx": 1.0, "tx": 2.0, "rxTotal": 3, "txTotal": 4}],
               "processes": rows, "processActivity": if activity { json!(activity_rows) } else { json!([]) },
               "processCount": 3})
    }

    #[test]
    fn header_skips_banners() {
        let mut r = Cursor::new(b"Welcome to the server\nSSM1 gzip\r\nrest".to_vec());
        assert_eq!(read_header(&mut r, HEADER_PREFIX), "gzip");
        let mut rest = String::new();
        r.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "rest", "header read past its line");
        assert_eq!(read_header(&mut Cursor::new(b"banner only\n".to_vec()), HEADER_PREFIX), "");
        let long = format!("{}SSM1 gzip\n", "x\n".repeat(40 << 10));
        assert_eq!(read_header(&mut Cursor::new(long.into_bytes()), HEADER_PREFIX), "", "found after the limit");
    }

    #[test]
    fn frames_round_trip() {
        let mut buf = Vec::new();
        write_frame(&mut buf, &json!({"type": "hello"})).unwrap();
        write_frame(&mut buf, &json!([1, 2, 3])).unwrap();
        let mut r = Cursor::new(buf);
        assert_eq!(read_frame(&mut r, FrameEncoding::Gzip).unwrap(), br#"{"type":"hello"}"#);
        assert_eq!(read_frame(&mut r, FrameEncoding::Gzip).unwrap(), b"[1,2,3]");
        assert_eq!(read_frame(&mut r, FrameEncoding::Gzip).unwrap_err(), "EOF");
        // Plain JSON frames are accepted too.
        let mut plain = 2u32.to_be_bytes().to_vec();
        plain.extend_from_slice(b"{}");
        assert_eq!(read_frame(&mut Cursor::new(plain), FrameEncoding::Json).unwrap(), b"{}");
    }

    #[test]
    fn bad_frames_are_rejected() {
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("empty", 0u32.to_be_bytes().to_vec()),
            ("too large", (MAX_FRAME + 1).to_be_bytes().to_vec()),
            ("cut short", [10u32.to_be_bytes().to_vec(), vec![1, 2, 3]].concat()),
            ("not gzip", [4u32.to_be_bytes().to_vec(), vec![1, 2, 3, 4]].concat()),
        ];
        for (name, frame) in cases {
            assert!(read_frame(&mut Cursor::new(frame), FrameEncoding::Gzip).is_err(), "{name} frame accepted");
        }
    }

    #[test]
    fn request_lines_match_go() {
        let a = MonitorAction::end_process(5, 4242, 991, false, Some("hunter2".into()));
        assert_eq!(
            encode_request(&a),
            b"{\"id\":5,\"type\":\"kill\",\"pid\":4242,\"start\":991,\"signal\":\"TERM\",\"password\":\"hunter2\"}\n"
        );
    }

    #[test]
    fn remote_command_quotes_the_script() {
        let cmd = remote_command();
        assert!(cmd.starts_with("if command -v python3"));
        assert!(cmd.contains("SSM1 unavailable"));
        assert!(REMOTE_MONITOR_SCRIPT.contains("def process_table"));
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }

    #[test]
    fn client_reads_recorded_session() {
        let result = json!({"type": "result", "id": 5, "ok": false, "message": "sudo refused the command."});
        let stream = frames("SSM1 gzip", &[hello(), sample(false), result]);
        let mut written = Vec::new();
        let mut c = ProtocolClient::new(Cursor::new(stream), &mut written, ProtocolOptions::default());
        c.read_header("the server").unwrap();
        let ProtoMessage::Hello(h) = c.next_message().unwrap() else { panic!("no hello") };
        assert!(h.needs_password() && h.platform == "linux" && h.cpu_model == "AMD EPYC");
        let ProtoMessage::Sample(s) = c.next_message().unwrap() else { panic!("no sample") };
        assert_eq!(s.host_name, "box");
        assert_eq!(s.os_name, "Linux 6.8.0");
        assert_eq!(s.cpu_pct, 25.0);
        assert_eq!(s.cpu_user_pct, 20.0);
        assert_eq!(s.cpu_kernel_pct, 4.0);
        assert_eq!(s.cpu_iowait_pct, Some(1.0));
        assert_eq!(s.per_core, vec![50.0, 0.0]);
        assert_eq!(s.mem_total, 8_000_000_000);
        assert_eq!(s.mem_cached, 3_000_000_000);
        assert_eq!(s.load_avg, vec![0.5, 0.25, 0.1]);
        assert_eq!(s.uptime_secs, 3600);
        assert_eq!(s.timestamp_ms, 1_700_000_000_500);
        assert_eq!(s.gpus[0].util, Some(33.0));
        assert_eq!(s.gpus[0].mem_total_mb, 24576);
        assert_eq!(s.gpus[0].power_w, None);
        assert_eq!(s.net_rx_bps, 101.0);
        assert_eq!(s.net_tx_bps, 52.0);
        assert_eq!(s.total_process_count, 3);
        assert_eq!(s.processes.len(), 2);
        assert!(!s.processes_complete);
        assert!(s.processes[0].protected);
        assert_eq!(s.processes[1].start_time, 991);
        assert_eq!(s.processes[1].user, "kamal");
        let ProtoMessage::Result(r) = c.next_message().unwrap() else { panic!("no result") };
        assert_eq!((r.id, r.ok), (Some(5), false));
        assert_eq!(c.next_message().unwrap_err(), "The monitor stopped unexpectedly: EOF");
        c.send(&MonitorAction::drop_caches(9, None)).unwrap();
        drop(c);
        assert_eq!(written, b"{\"id\":9,\"type\":\"dropcaches\"}\n");
    }

    #[test]
    fn local_activity_gives_the_full_list() {
        let opts = ProtocolOptions { local_app_pid: Some(4000), ..Default::default() };
        let s = convert_sample(sample(true), None, &opts).unwrap();
        assert!(s.processes_complete);
        assert_eq!(s.processes.len(), 3);
        let child = s.processes.iter().find(|p| p.pid == 77).unwrap();
        assert!(child.protected, "the app's own children are protected");
    }

    #[test]
    fn headers_and_messages_map_to_go_errors() {
        let mut c = ProtocolClient::new(Cursor::new(b"SSM1 unavailable\n".to_vec()), Vec::new(), ProtocolOptions::default());
        assert_eq!(c.read_header("the server").unwrap_err(), "Monitoring needs Python 3 on the server.");
        let mut c = ProtocolClient::new(Cursor::new(b"SSM1 unsupported\n".to_vec()), Vec::new(), ProtocolOptions::default());
        assert_eq!(c.read_header("the server").unwrap_err(), "Monitoring needs Linux; the server has no /proc file system.");
        let o = ProtocolOptions::default();
        assert_eq!(parse_message(b"nope", None, &o).unwrap_err(), "The monitor sent an invalid message.");
        assert_eq!(parse_message(br#"{"type":"x"}"#, None, &o).unwrap_err(), "The monitor sent an unknown message.");
        assert_eq!(
            parse_message(br#"{"type":"error","error":"boom"}"#, None, &o).unwrap(),
            ProtoMessage::Error("boom".into())
        );
    }

    /// A reader that blocks until the test drops its sender, like a stalled connection.
    struct Blocking(mpsc::Receiver<Vec<u8>>, Cursor<Vec<u8>>);
    impl Read for Blocking {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            loop {
                let n = self.1.read(buf)?;
                if n > 0 {
                    return Ok(n);
                }
                match self.0.recv() {
                    Ok(more) => self.1 = Cursor::new(more),
                    Err(_) => return Ok(0),
                }
            }
        }
    }

    /// A writer the test can read back.
    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);
    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn context(status: Arc<Mutex<MonitorStatus>>) -> (RunContext, mpsc::SyncSender<MonitorAction>) {
        let (tx, rx) = action_queue(16);
        let update = Updater::new(move |f| {
            f(&mut status.lock().unwrap());
            true
        });
        (RunContext::new(CancelToken::new(), rx, update, "root@box:22", None), tx)
    }

    #[test]
    fn run_protocol_publishes_and_sends_actions() {
        let status = Arc::new(Mutex::new(MonitorStatus { connecting: true, ..Default::default() }));
        let (ctx, actions) = context(status.clone());
        let (more, rx) = mpsc::channel();
        let reader = Blocking(rx, Cursor::new(frames("SSM1 gzip", &[hello(), sample(false)])));
        let written = Shared::default();
        let aborted = Arc::new(AtomicBool::new(false));
        let abort: Arc<dyn Fn() + Send + Sync> = {
            let aborted = aborted.clone();
            Arc::new(move || aborted.store(true, Ordering::SeqCst))
        };
        let runner = {
            let (ctx, written) = (ctx.clone(), written.clone());
            std::thread::spawn(move || run_protocol(reader, written, abort, "the server", &ctx, &ProtocolOptions::default()))
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while status.lock().unwrap().seq < 1 {
            assert!(Instant::now() < deadline, "no sample");
            std::thread::sleep(Duration::from_millis(5));
        }
        {
            let s = status.lock().unwrap();
            assert!(!s.connecting);
            assert_eq!(s.hello.as_ref().unwrap().user, "kamal");
        }
        actions.try_send(MonitorAction::end_process(3, 4242, 991, true, None)).unwrap();
        while written.0.lock().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "action not written");
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut reply = Vec::new();
        write_frame(&mut reply, &json!({"type": "result", "id": 3, "ok": true, "message": "Force-ended process 4242."})).unwrap();
        more.send(reply).unwrap();
        while status.lock().unwrap().result(3).is_none() {
            assert!(Instant::now() < deadline, "no result");
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(more); // the connection ends
        let result = runner.join().unwrap();
        assert_eq!(result, Err(RunError::Failed("The monitor stopped unexpectedly: EOF".into())));
        assert_eq!(
            String::from_utf8(written.0.lock().unwrap().clone()).unwrap(),
            "{\"id\":3,\"type\":\"kill\",\"pid\":4242,\"start\":991,\"signal\":\"KILL\"}\n"
        );
        assert!(!aborted.load(Ordering::SeqCst));
    }

    #[test]
    fn run_protocol_times_out_without_header() {
        let (ctx, _actions) = context(Arc::new(Mutex::new(MonitorStatus::default())));
        let (_more, rx) = mpsc::channel::<Vec<u8>>();
        let opts = ProtocolOptions { header_timeout: Duration::from_millis(200), ..Default::default() };
        let result = run_protocol(Blocking(rx, Cursor::new(Vec::new())), Vec::new(), Arc::new(|| {}), "the server", &ctx, &opts);
        assert_eq!(result, Err(RunError::Failed("The monitor did not start on the server in time.".into())));
    }

    /// Runs the real script on a server through the ssh command. Opt in with
    /// `KAMKM_TEST_SSH=host cargo test live_server -- --ignored`. It only samples and sends
    /// one request that is refused (a stale start time), so nothing on the server changes.
    #[test]
    #[ignore]
    fn live_server_over_ssh() {
        use crate::backend::monitor::{MonitorSession, MonitorTarget, ProtoTransport, RemoteConnector};
        let Ok(host) = std::env::var("KAMKM_TEST_SSH") else { return };
        let connect: RemoteConnector = Arc::new(move |_cancel| {
            let mut child = std::process::Command::new("ssh")
                .args(["-T", "-o", "BatchMode=yes", &host, &remote_command()])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .map_err(|e| e.to_string())?;
            let reader = Box::new(child.stdout.take().unwrap());
            let writer = Box::new(child.stdin.take().unwrap());
            let child = Arc::new(Mutex::new(child));
            Ok(ProtoTransport {
                reader,
                writer,
                abort: Arc::new(move || {
                    let mut c = child.lock().unwrap();
                    let _ = c.kill();
                    let _ = c.wait();
                }),
            })
        });
        let session = MonitorSession::new();
        session.start(MonitorTarget::remote("live", connect));
        let deadline = Instant::now() + Duration::from_secs(60);
        while session.status().seq < 2 {
            let s = session.status();
            assert!(s.running, "monitor stopped: {:?}", s.error);
            assert!(Instant::now() < deadline, "no samples: {s:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
        let s = session.status();
        let sample = s.sample.unwrap();
        eprintln!("{:?}", s.hello);
        eprintln!(
            "cpu {}% on {} cores, mem {} of {} MiB, {} of {} processes, gpus {:?} {}",
            sample.cpu_pct,
            sample.per_core.len(),
            sample.mem_used >> 20,
            sample.mem_total >> 20,
            sample.processes.len(),
            sample.total_process_count,
            sample.gpus,
            sample.gpu_note
        );
        assert!(sample.mem_total > 0 && !sample.processes.is_empty());
        let p = sample.processes.iter().find(|p| !p.protected && !p.kernel).unwrap();
        session.action(MonitorAction::end_process(1, p.pid, p.start_time + 1, true, None)).unwrap();
        while session.status().result(1).is_none() {
            assert!(Instant::now() < deadline, "no result");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(session.status().result(1).unwrap().message, "The process had already exited.");
    }

    #[test]
    fn run_protocol_stops_when_cancelled() {
        let (ctx, _actions) = context(Arc::new(Mutex::new(MonitorStatus::default())));
        let (_more, rx) = mpsc::channel();
        let reader = Blocking(rx, Cursor::new(frames("SSM1 gzip", &[hello()])));
        let cancel = ctx.cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            cancel.cancel();
        });
        let result = run_protocol(reader, Vec::new(), Arc::new(|| {}), "the server", &ctx, &ProtocolOptions::default());
        assert_eq!(result, Err(RunError::Canceled));
    }
}
