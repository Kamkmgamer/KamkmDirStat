//! Reads the master file table of an NTFS volume, ported from `internal/ntfs`.
//!
//! A direct NTFS scan reads the volume's master file table (MFT) in large sequential reads
//! instead of opening every folder. Every file and folder has a record there with its
//! names, parent folder and size, so one pass over the table gives the whole tree. It works
//! for anything implementing [`ReadAt`] that holds an NTFS volume, which lets the tests use
//! images built in memory.

mod tree;
mod volume;

pub use tree::add_mft_to_tree;
pub(crate) use tree::join_path;
pub use volume::open_volume;

use std::fmt;
use std::io;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, mpsc};

/// The root folder's record number.
pub const ROOT_RECORD: u32 = 5;

const ATTR_STANDARD_INFO: u32 = 0x10;
const ATTR_FILE_NAME: u32 = 0x30;
const ATTR_DATA: u32 = 0x80;
const ATTR_REPARSE: u32 = 0xC0;
const ATTR_END: u32 = 0xFFFF_FFFF;

const RECORD_IN_USE: u16 = 0x0001;
const RECORD_DIRECTORY: u16 = 0x0002;

const ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const NAMESPACE_DOS: u8 = 2;

const TAG_MOUNT_POINT: u32 = 0xA000_0003; // junctions and volume mount points
const TAG_SYMLINK: u32 = 0xA000_000C;

const CHUNK_SIZE: usize = 4 << 20;

/// Why a volume could not be read directly. The messages match the Go app's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NtfsError {
    /// Not an NTFS volume, or a folder rather than the top of a drive.
    NotNtfs,
    /// The volume is NTFS but Windows only lets administrators read it directly.
    #[cfg_attr(not(windows), allow(dead_code))]
    NeedsAdmin,
    /// The read was cancelled.
    Cancelled,
    /// Anything else, already worded for the user.
    Other(String),
}

impl fmt::Display for NtfsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NtfsError::NotNtfs => f.write_str("not an NTFS volume"),
            NtfsError::NeedsAdmin => {
                f.write_str("reading an NTFS drive directly needs administrator rights")
            }
            NtfsError::Cancelled => f.write_str("context canceled"),
            NtfsError::Other(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for NtfsError {}

/// Positional reads, like Go's `io.ReaderAt`.
pub trait ReadAt: Sync {
    /// Reads up to `buf.len()` bytes at `offset`, returning how many were read (0 at the end).
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize>;
}

impl ReadAt for [u8] {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let Ok(start) = usize::try_from(offset) else {
            return Ok(0);
        };
        if start >= self.len() {
            return Ok(0);
        }
        let n = buf.len().min(self.len() - start);
        buf[..n].copy_from_slice(&self[start..start + n]);
        Ok(n)
    }
}

impl ReadAt for Vec<u8> {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.as_slice().read_at(buf, offset)
    }
}

impl ReadAt for std::fs::File {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        #[cfg(unix)]
        {
            std::os::unix::fs::FileExt::read_at(self, buf, offset)
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::FileExt::seek_read(self, buf, offset)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (buf, offset);
            Err(io::Error::new(io::ErrorKind::Unsupported, "positional reads"))
        }
    }
}

/// Fills `buf` from `offset`. A short read at the end of the data is not an error, as Go's
/// callers ignore `io.EOF`; the rest of `buf` is left as it was.
fn read_full_at(r: &dyn ReadAt, buf: &mut [u8], offset: u64) -> io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        match r.read_at(&mut buf[done..], offset + done as u64) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Run {
    lcn: i64, // -1 for a sparse run
    clusters: i64,
}

/// An opened NTFS volume: where its MFT lies.
pub struct Volume<'a> {
    r: &'a dyn ReadAt,
    cluster_size: i64,
    record_size: usize,
    mft_runs: Vec<Run>,
    mft_size: i64,
}

/// Entry flag: the record is in use.
pub const USED: u8 = 1 << 0;
/// Entry flag: the record is a folder.
pub const DIR: u8 = 1 << 1;
/// Entry flag: junction, mount point or symbolic link: not listed, as in the other scans.
pub const LINK: u8 = 1 << 2;
/// Entry flag: the record has a name.
pub const NAMED: u8 = 1 << 3;
/// Entry flag: the name so far is only the 8.3 short name.
pub const SHORT_NAME: u8 = 1 << 4;

/// What the scan keeps per record. Records are numbered by their position in the table.
/// Packed to exactly 24 bytes with filenames stored in [`Index::names`] (zero per-record
/// heap allocations).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Entry {
    pub size: i64,
    pub parent: u32,
    pub name_off: u32,
    pub name_len: u16,
    /// The parent's expected sequence number.
    pub parent_seq: u16,
    pub seq: u16,
    pub flags: u8,
    /// Further names (hard links) not counted again, up to 255.
    pub links: u8,
}

const _: () = assert!(std::mem::size_of::<Entry>() == 24);

/// Information found in an extension record, which belongs to its base record.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Extra {
    base: u32,
    size: i64,
    has_data: bool,
    name: String,
    short: bool, // name is only an 8.3 short name
    parent: u32,
    pseq: u16,
    link: bool,
}

/// The parsed table.
#[derive(Debug, Default)]
pub struct Index {
    pub entries: Vec<Entry>,
    /// Contiguous UTF-8 arena holding every record's filename referenced by `(name_off, name_len)`.
    pub names: Vec<u8>,
    pub damaged: usize,
}

fn floor_char_boundary(s: &str, max: usize) -> usize {
    let mut i = max.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

impl Index {
    /// Returns the UTF-8 filename of record `r` (empty if unnamed).
    #[inline]
    pub fn name(&self, r: usize) -> &str {
        let b = self.name_bytes(r);
        // SAFETY: only valid UTF-8 is appended to `self.names`.
        unsafe { std::str::from_utf8_unchecked(b) }
    }

    /// Returns the raw UTF-8 filename bytes of record `r`.
    #[inline]
    pub fn name_bytes(&self, r: usize) -> &[u8] {
        let e = &self.entries[r];
        if e.name_len == 0 {
            return &[];
        }
        let off = e.name_off as usize;
        let len = e.name_len as usize;
        &self.names[off..off + len]
    }

    /// Sets the filename of record `r` by appending to the contiguous name arena.
    pub fn set_name(&mut self, r: usize, name: &str) {
        if name.is_empty() {
            self.clear_name(r);
            return;
        }
        let off = self.names.len();
        if off > u32::MAX as usize {
            self.clear_name(r);
            return;
        }
        let max_len = (u16::MAX as usize).min((u32::MAX as usize) - off);
        let len = if name.len() <= max_len {
            name.len()
        } else {
            floor_char_boundary(name, max_len)
        };
        if len == 0 {
            self.clear_name(r);
            return;
        }
        self.names.extend_from_slice(&name.as_bytes()[..len]);
        self.entries[r].name_off = off as u32;
        self.entries[r].name_len = len as u16;
    }

    /// Clears the filename of record `r`.
    #[inline]
    #[allow(dead_code)]
    pub fn clear_name(&mut self, r: usize) {
        self.entries[r].name_off = 0;
        self.entries[r].name_len = 0;
    }
}

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}
fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
}

impl<'a> Volume<'a> {
    /// Reads the boot sector and the MFT's own record to find where the table lies.
    pub fn open(r: &'a dyn ReadAt) -> Result<Volume<'a>, NtfsError> {
        let mut boot = vec![0u8; 4096];
        read_full_at(r, &mut boot, 0).map_err(|e| NtfsError::Other(os_text(&e)))?;
        if &boot[3..11] != b"NTFS    " {
            return Err(NtfsError::NotNtfs);
        }
        let sector = i64::from(u16_at(&boot, 0x0B));
        let mut per_cluster = i64::from(boot[0x0D]);
        if per_cluster > 0x80 {
            // stored as a negative power of two on large-cluster volumes
            per_cluster = 1i64 << (256 - per_cluster);
        }
        let cluster_size = sector * per_cluster;
        if !(256..=4096).contains(&sector) || !(512..=(2 << 20)).contains(&cluster_size) {
            return Err(NtfsError::Other(format!(
                "unsupported NTFS geometry: {sector}-byte sectors, {cluster_size}-byte clusters"
            )));
        }
        let n = boot[0x40] as i8;
        let record_size: i64 = if n < 0 {
            1i64 << (-i64::from(n))
        } else {
            i64::from(n) * cluster_size
        };
        if !(512..=(64 << 10)).contains(&record_size) || record_size % 512 != 0 {
            return Err(NtfsError::Other(format!(
                "unsupported MFT record size {record_size}"
            )));
        }
        let record_size = record_size as usize;
        let mft_start = u64_at(&boot, 0x30).wrapping_mul(cluster_size as u64);
        let mut first = vec![0u8; (record_size as i64).max(cluster_size).max(4096) as usize];
        read_full_at(r, &mut first, mft_start)
            .map_err(|e| NtfsError::Other(format!("read the MFT: {}", os_text(&e))))?;
        let record = &mut first[..record_size];
        if !apply_fixups(record) {
            return Err(NtfsError::Other("the MFT's first record is damaged".into()));
        }
        let mut found: Option<(Vec<Run>, i64)> = None;
        each_attribute(record, |kind, a| {
            if kind != ATTR_DATA || a[8] == 0 || a[9] != 0 || u64_at(a, 0x10) != 0 {
                return true;
            }
            let off = usize::from(u16_at(a, 0x20));
            if off > a.len() {
                return true;
            }
            let Ok(runs) = decode_runs(&a[off..]) else {
                return true;
            };
            let clusters: i64 = runs.iter().map(|r| r.clusters).sum();
            // A very fragmented MFT continues its run list in other records. That is rare
            // and not supported here; the caller falls back to listing folders.
            let last_vcn = u64_at(a, 0x18) as i64;
            if last_vcn.wrapping_add(1) != clusters {
                return true;
            }
            found = Some((runs, u64_at(a, 0x30) as i64));
            false
        });
        match found {
            Some((runs, size)) if size >= record_size as i64 * 16 => Ok(Volume {
                r,
                cluster_size,
                record_size,
                mft_runs: runs,
                mft_size: size,
            }),
            _ => Err(NtfsError::Other("could not find the complete MFT".into())),
        }
    }

    /// Parses the whole MFT. `cancelled` is polled between reads. `progress` is called, from
    /// several threads, with the number of records parsed and the running totals of files
    /// and bytes.
    pub fn read(
        &self,
        cancelled: &(dyn Fn() -> bool + Sync),
        progress: Option<&(dyn Fn(i64, i64, i64) + Sync)>,
    ) -> Result<Index, NtfsError> {
        let rs = self.record_size;
        let total = (self.mft_size / rs as i64) as usize;
        let entries = Mutex::new(vec![Entry::default(); total]);
        let chunk_records = CHUNK_SIZE / rs;
        let cluster = self.cluster_size;

        let (chunk_tx, chunk_rx) = mpsc::sync_channel::<(usize, Vec<u8>)>(4);
        let chunk_rx = Mutex::new(chunk_rx);
        let (spare_tx, spare_rx) = mpsc::channel::<Vec<u8>>();
        let read_err: Mutex<Option<NtfsError>> = Mutex::new(None);
        let parsed = AtomicI64::new(0);
        let files = AtomicI64::new(0);
        let bytes = AtomicI64::new(0);
        let damaged = AtomicI64::new(0);
        let extras: Mutex<Vec<Extra>> = Mutex::new(Vec::new());
        let worker_parts: Mutex<Vec<(Vec<u8>, Vec<(usize, usize)>)>> = Mutex::new(Vec::new());

        std::thread::scope(|scope| {
            // The reader: large sequential reads of each run of the table.
            scope.spawn(|| {
                let (chunk_tx, spare_rx) = (chunk_tx, spare_rx);
                let mut record = 0usize;
                for run in &self.mft_runs {
                    let run_bytes = run.clusters * cluster;
                    let mut done = 0i64;
                    while done < run_bytes && record < total {
                        if cancelled() {
                            *read_err.lock().unwrap() = Some(NtfsError::Cancelled);
                            return;
                        }
                        let mut n = (run_bytes - done)
                            .min((chunk_records * rs) as i64)
                            .min((total - record) as i64 * rs as i64);
                        n -= n % rs as i64;
                        if n <= 0 {
                            break;
                        }
                        // Raw volume reads must cover whole sectors, so each read is
                        // rounded up to a cluster.
                        let read_len = ((n + cluster - 1) / cluster * cluster).min(run_bytes - done);
                        let want = read_len.max(n) as usize;
                        let mut buf = spare_rx.try_recv().unwrap_or_default();
                        buf.resize(want, 0);
                        if run.lcn < 0 {
                            buf.fill(0); // sparse: no records here
                        } else if let Err(e) = read_full_at(
                            self.r,
                            &mut buf[..read_len as usize],
                            (run.lcn * cluster + done) as u64,
                        ) {
                            *read_err.lock().unwrap() =
                                Some(NtfsError::Other(format!("read the MFT: {}", os_text(&e))));
                            return;
                        }
                        buf.truncate(n as usize);
                        if chunk_tx.send((record, buf)).is_err() {
                            return;
                        }
                        record += n as usize / rs;
                        done += n;
                    }
                }
            });
            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .clamp(4, 12);
            for _ in 0..workers {
                let spare_tx = spare_tx.clone();
                let (chunk_rx, entries, extras, worker_parts) =
                    (&chunk_rx, &entries, &extras, &worker_parts);
                let (parsed, files, bytes, damaged) = (&parsed, &files, &bytes, &damaged);
                scope.spawn(move || {
                    let mut local_extras = Vec::new();
                    let mut parsed_entries = Vec::new();
                    let mut local_names = Vec::new();
                    let mut local_chunks = Vec::new();
                    loop {
                        let next = chunk_rx.lock().unwrap().recv();
                        let Ok((first, mut data)) = next else { break };
                        let count = data.len() / rs;
                        parsed_entries.clear();
                        parsed_entries.resize(count, Entry::default());
                        let (mut f, mut b, mut d) = (0i64, 0i64, 0i64);
                        for (i, e) in parsed_entries.iter_mut().enumerate() {
                            let (extra, kind) = parse_record(
                                &mut data[i * rs..(i + 1) * rs],
                                e,
                                &mut local_names,
                            );
                            match kind {
                                RecordKind::Damaged => d += 1,
                                RecordKind::Extension => local_extras.push(extra),
                                RecordKind::File => {
                                    f += 1;
                                    b += e.size;
                                }
                                _ => {}
                            }
                        }
                        {
                            let mut all = entries.lock().unwrap();
                            all[first..first + count].copy_from_slice(&parsed_entries);
                        }
                        local_chunks.push((first, count));
                        let _ = spare_tx.send(data);
                        files.fetch_add(f, Ordering::Relaxed);
                        bytes.fetch_add(b, Ordering::Relaxed);
                        damaged.fetch_add(d, Ordering::Relaxed);
                        let p = parsed.fetch_add(count as i64, Ordering::Relaxed) + count as i64;
                        if let Some(progress) = progress {
                            progress(p, files.load(Ordering::Relaxed), bytes.load(Ordering::Relaxed));
                        }
                    }
                    if !local_extras.is_empty() {
                        extras.lock().unwrap().append(&mut local_extras);
                    }
                    if !local_names.is_empty() {
                        worker_parts.lock().unwrap().push((local_names, local_chunks));
                    }
                });
            }
            drop(spare_tx);
        });
        if let Some(e) = read_err.into_inner().unwrap() {
            return Err(e);
        }
        let mut entries = entries.into_inner().unwrap();
        let parts = worker_parts.into_inner().unwrap();
        let total_name_bytes: usize = parts.iter().map(|(n, _)| n.len()).sum();
        let mut parts_iter = parts.into_iter();
        let mut names = if let Some((mut first_names, _)) = parts_iter.next() {
            // Reuse worker 0's buffer directly (base_off == 0 needs no entry offset adjustment).
            first_names.reserve(total_name_bytes.saturating_sub(first_names.len()));
            first_names
        } else {
            Vec::new()
        };
        for (part_names, chunks) in parts_iter {
            let base_off = names.len();
            if base_off.saturating_add(part_names.len()) <= u32::MAX as usize {
                names.extend_from_slice(&part_names);
                drop(part_names);
                let base_u32 = base_off as u32;
                for (first, count) in chunks {
                    for e in &mut entries[first..first + count] {
                        if e.name_len > 0 {
                            e.name_off += base_u32;
                        }
                    }
                }
            } else {
                // Defensive: total names exceed 4 GiB; pack what fits and clear the rest.
                for (first, count) in chunks {
                    for e in &mut entries[first..first + count] {
                        if e.name_len > 0 {
                            let s = e.name_off as usize;
                            let l = e.name_len as usize;
                            if names.len().saturating_add(l) <= u32::MAX as usize {
                                e.name_off = names.len() as u32;
                                names.extend_from_slice(&part_names[s..s + l]);
                            } else {
                                e.name_off = 0;
                                e.name_len = 0;
                            }
                        }
                    }
                }
            }
        }
        let mut idx = Index {
            entries,
            names,
            damaged: damaged.load(Ordering::Relaxed) as usize,
        };
        idx.apply_extras(extras.into_inner().unwrap());
        Ok(idx)
    }
}

/// The message of an I/O error without Rust's " (os error N)" suffix, as Go prints it.
pub(crate) fn os_text(e: &io::Error) -> String {
    let s = e.to_string();
    match s.rfind(" (os error ") {
        Some(i) if s.ends_with(')') => s[..i].to_string(),
        _ => s,
    }
}

/// Restores the last two bytes of each 512-byte block, which NTFS replaces with a check
/// value so torn writes can be detected. It reports whether the record is intact.
fn apply_fixups(record: &mut [u8]) -> bool {
    if record.len() < 48 || &record[0..4] != b"FILE" {
        return false;
    }
    let offset = usize::from(u16_at(record, 4));
    let count = usize::from(u16_at(record, 6));
    if count != record.len() / 512 + 1 || offset + 2 * count > record.len() {
        return false;
    }
    let check = [record[offset], record[offset + 1]];
    for i in 1..count {
        let end = i * 512 - 2;
        if record[end] != check[0] || record[end + 1] != check[1] {
            return false;
        }
        record[end] = record[offset + 2 * i];
        record[end + 1] = record[offset + 2 * i + 1];
    }
    true
}

/// Calls `f` with each attribute's type and bytes until `f` returns false.
fn each_attribute<'a>(record: &'a [u8], mut f: impl FnMut(u32, &'a [u8]) -> bool) {
    let mut offset = usize::from(u16_at(record, 0x14));
    let used = (u32_at(record, 0x18) as usize).min(record.len());
    while offset + 16 <= used {
        let kind = u32_at(record, offset);
        if kind == ATTR_END {
            return;
        }
        let length = u32_at(record, offset + 4) as usize;
        if length < 16 || offset + length > used {
            return;
        }
        let a = &record[offset..offset + length];
        if (a[8] == 0 && length < 24) || (a[8] != 0 && length < 0x40) {
            return;
        }
        if !f(kind, a) {
            return;
        }
        offset += length;
    }
}

/// A resident attribute's value, or None if it does not fit.
fn resident_value<'a>(a: &'a [u8]) -> Option<&'a [u8]> {
    if a[8] != 0 {
        return None;
    }
    let size = u32_at(a, 0x10) as usize;
    let offset = usize::from(u16_at(a, 0x14));
    if offset + size > a.len() {
        return None;
    }
    Some(&a[offset..offset + size])
}

/// Decodes a non-resident attribute's run list: pairs of length and cluster offset, each
/// offset relative to the previous run.
fn decode_runs(b: &[u8]) -> Result<Vec<Run>, NtfsError> {
    let damaged = || NtfsError::Other("damaged run list".into());
    let mut runs = Vec::new();
    let mut lcn: i64 = 0;
    let mut i = 0;
    while i < b.len() && b[i] != 0 {
        let length_size = usize::from(b[i] & 0x0F);
        let offset_size = usize::from(b[i] >> 4);
        i += 1;
        if length_size == 0 || length_size > 8 || offset_size > 8 || i + length_size + offset_size > b.len() {
            return Err(damaged());
        }
        let mut length: i64 = 0;
        for j in (0..length_size).rev() {
            length = (length << 8) | i64::from(b[i + j]);
        }
        i += length_size;
        if offset_size == 0 {
            runs.push(Run { lcn: -1, clusters: length });
            continue;
        }
        let mut delta = i64::from(b[i + offset_size - 1] as i8); // sign-extend the top byte
        for j in (0..offset_size - 1).rev() {
            delta = (delta << 8) | i64::from(b[i + j]);
        }
        i += offset_size;
        lcn = lcn.wrapping_add(delta);
        if length <= 0 || lcn < 0 {
            return Err(damaged());
        }
        runs.push(Run { lcn, clusters: length });
    }
    Ok(runs)
}

impl Index {
    /// Merges what extension records hold into their base records. Large or heavily
    /// fragmented files and big folders keep some attributes in extension records.
    fn apply_extras(&mut self, extras: Vec<Extra>) {
        for x in extras {
            let base = x.base as usize;
            if base >= self.entries.len() {
                continue;
            }
            if x.has_data && self.entries[base].flags & DIR == 0 {
                self.entries[base].size = x.size;
            }
            // A long name in an extension record replaces a short name from the base record.
            let flags = self.entries[base].flags;
            if !x.name.is_empty() && (flags & NAMED == 0 || (flags & SHORT_NAME != 0 && !x.short)) {
                self.set_name(base, &x.name);
                let e = &mut self.entries[base];
                e.parent = x.parent;
                e.parent_seq = x.pseq;
                e.flags = (e.flags & !SHORT_NAME) | NAMED;
                if x.short {
                    e.flags |= SHORT_NAME;
                }
            }
            if x.link {
                self.entries[base].flags |= LINK;
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordKind {
    Unused,
    Damaged,
    Extension,
    File,
    Directory,
}

/// Fills `e` from one MFT record (appending its UTF-8 filename to `names`), or returns what
/// an extension record adds to its base record.
fn parse_record(record: &mut [u8], e: &mut Entry, names: &mut Vec<u8>) -> (Extra, RecordKind) {
    if &record[0..4] != b"FILE" {
        return (Extra::default(), RecordKind::Unused); // never used, or cleared
    }
    if !apply_fixups(record) {
        return (Extra::default(), RecordKind::Damaged);
    }
    let record = &*record;
    let flags = u16_at(record, 0x16);
    if flags & RECORD_IN_USE == 0 {
        return (Extra::default(), RecordKind::Unused);
    }
    let base = u64_at(record, 0x20) & 0xFFFF_FFFF_FFFF;
    let mut name_raw: &[u8] = &[];
    let mut parent: u64 = 0;
    let mut name_space: i32 = -1;
    let mut long_names = 0i32;
    let mut size: i64 = 0;
    let mut has_data = false;
    // The reparse tag comes from the $REPARSE_POINT attribute when it is resident, which
    // it is for links; otherwise from the copy kept with the file name.
    let (mut si_reparse, mut rp_found) = (false, false);
    let (mut rp_tag, mut fn_tag) = (0u32, 0u32);
    each_attribute(record, |kind, a| {
        match kind {
            ATTR_STANDARD_INFO => {
                if let Some(v) = resident_value(a).filter(|v| v.len() >= 0x24) {
                    si_reparse = u32_at(v, 0x20) & ATTRIBUTE_REPARSE_POINT != 0;
                }
            }
            ATTR_FILE_NAME => {
                let Some(v) = resident_value(a).filter(|v| v.len() >= 0x42) else {
                    return true;
                };
                let (length, ns) = (usize::from(v[0x40]), v[0x41]);
                if 0x42 + 2 * length > v.len() {
                    return true;
                }
                if ns != NAMESPACE_DOS {
                    long_names += 1;
                }
                // Skip short 8.3 names when a long name exists; keep the first long name, so
                // a file with several hard links is counted once.
                if (ns == NAMESPACE_DOS && name_space >= 0)
                    || (name_space >= 0 && name_space != i32::from(NAMESPACE_DOS))
                {
                    return true;
                }
                name_raw = &v[0x42..0x42 + 2 * length];
                parent = u64_at(v, 0);
                name_space = i32::from(ns);
                if u32_at(v, 0x38) & ATTRIBUTE_REPARSE_POINT != 0 {
                    fn_tag = u32_at(v, 0x3C);
                }
            }
            ATTR_DATA => {
                if a[9] != 0 {
                    return true; // named streams are not counted, as in Explorer
                }
                if a[8] == 0 {
                    size = i64::from(u32_at(a, 0x10));
                    has_data = true;
                } else if u64_at(a, 0x10) == 0 {
                    size = u64_at(a, 0x30) as i64;
                    has_data = true;
                }
            }
            ATTR_REPARSE => {
                if let Some(v) = resident_value(a).filter(|v| v.len() >= 4) {
                    rp_tag = u32_at(v, 0);
                    rp_found = true;
                }
            }
            _ => {}
        }
        true
    });
    let link = (rp_found && is_link_tag(rp_tag))
        || (!rp_found && (si_reparse || fn_tag != 0) && is_link_tag(fn_tag));
    let short = name_space == i32::from(NAMESPACE_DOS);
    if base != 0 {
        let mut x = Extra { base: base as u32, size, has_data, link, ..Extra::default() };
        if name_space >= 0 {
            x.name = decode_utf16_le_name(name_raw);
            x.parent = (parent & 0xFFFF_FFFF_FFFF) as u32;
            x.pseq = (parent >> 48) as u16;
            x.short = short;
        }
        return (x, RecordKind::Extension);
    }
    *e = Entry {
        size,
        seq: u16_at(record, 0x10),
        flags: USED,
        links: (long_names - 1).clamp(0, 255) as u8,
        ..Entry::default()
    };
    if name_space >= 0 {
        let (off, len) = decode_utf16_le_into(name_raw, names);
        e.name_off = off;
        e.name_len = len;
        e.parent = (parent & 0xFFFF_FFFF_FFFF) as u32;
        e.parent_seq = (parent >> 48) as u16;
        e.flags |= NAMED;
        if short {
            e.flags |= SHORT_NAME;
        }
    }
    if link {
        e.flags |= LINK;
    }
    if flags & RECORD_DIRECTORY != 0 {
        e.flags |= DIR;
        e.size = 0;
        return (Extra::default(), RecordKind::Directory);
    }
    (Extra::default(), RecordKind::File)
}

/// Decodes a UTF-16LE filename directly into a contiguous UTF-8 byte arena `out` with zero
/// per-record heap allocations, returning `(offset, byte_len)`.
pub(crate) fn decode_utf16_le_into(bytes: &[u8], out: &mut Vec<u8>) -> (u32, u16) {
    let start = out.len();
    let units_len = bytes.len() / 2;
    if units_len == 0 || start > u32::MAX as usize {
        return (0, 0);
    }
    let mut ascii = true;
    for chunk in bytes.chunks_exact(2) {
        if chunk[1] != 0 || chunk[0] >= 0x80 {
            ascii = false;
            break;
        }
    }
    if ascii {
        let cap_len = units_len.min(u16::MAX as usize);
        if start.saturating_add(cap_len) > u32::MAX as usize {
            return (0, 0);
        }
        out.reserve(cap_len);
        for chunk in bytes.chunks_exact(2).take(cap_len) {
            out.push(chunk[0]);
        }
        return (start as u32, (out.len() - start) as u16);
    }
    let mut enc = [0u8; 4];
    for res in std::char::decode_utf16(
        bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]])),
    ) {
        let ch = res.unwrap_or(char::REPLACEMENT_CHARACTER);
        let encoded = ch.encode_utf8(&mut enc).as_bytes();
        let next_len = (out.len() - start) + encoded.len();
        if next_len > u16::MAX as usize || out.len().saturating_add(encoded.len()) > u32::MAX as usize {
            break;
        }
        out.extend_from_slice(encoded);
    }
    let written = out.len() - start;
    if written == 0 {
        (0, 0)
    } else {
        (start as u32, written as u16)
    }
}

/// Decodes a UTF-16LE filename (at most 255 code units on NTFS) without heap-allocating a
/// temporary `Vec<u16>`, taking a direct ASCII fast path for the common case.
pub(crate) fn decode_utf16_le_name(bytes: &[u8]) -> String {
    let len = bytes.len() / 2;
    let mut ascii = true;
    for chunk in bytes.chunks_exact(2) {
        if chunk[1] != 0 || chunk[0] >= 0x80 {
            ascii = false;
            break;
        }
    }
    if ascii {
        let mut out = Vec::with_capacity(len);
        for chunk in bytes.chunks_exact(2) {
            out.push(chunk[0]);
        }
        // SAFETY: every byte pushed is < 0x80 (valid ASCII / UTF-8).
        return unsafe { String::from_utf8_unchecked(out) };
    }
    if len <= 256 {
        let mut units = [0u16; 256];
        for (dst, chunk) in units[..len].iter_mut().zip(bytes.chunks_exact(2)) {
            *dst = u16::from_le_bytes([chunk[0], chunk[1]]);
        }
        return String::from_utf16_lossy(&units[..len]);
    }
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

fn is_link_tag(tag: u32) -> bool {
    tag == TAG_MOUNT_POINT || tag == TAG_SYMLINK
}

#[cfg(test)]
pub(crate) mod tests;
