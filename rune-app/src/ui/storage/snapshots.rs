use crate::backend::tree::ScanTree;
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

const RETENTION: usize = 8;
pub(super) const PAGE_SIZE: usize = 100;
pub(super) const CHANGE_LIMIT: usize = 500;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Header {
    pub at: i64,
    pub bytes: u64,
    pub files: usize,
    pub incomplete: bool,
}

#[derive(Clone)]
pub(super) struct Snapshot {
    roots: Vec<PathBuf>,
    pub header: Header,
    pub path: PathBuf,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Record {
    pub path: String,
    pub bytes: u64,
}

fn key(path: &str) -> (&str, &str) {
    path.rsplit_once(std::path::MAIN_SEPARATOR)
        .unwrap_or(("", path))
}

fn json_line<T: Serialize>(out: &mut impl Write, value: &T) -> io::Result<()> {
    serde_json::to_writer(&mut *out, value)?;
    out.write_all(b"\n")
}

fn write_json_str_body(out: &mut impl Write, s: &str) -> io::Result<()> {
    let bytes = s.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let esc: &[u8] = match b {
            b'"' => b"\\\"",
            b'\\' => b"\\\\",
            0x08 => b"\\b",
            0x0c => b"\\f",
            b'\n' => b"\\n",
            b'\r' => b"\\r",
            b'\t' => b"\\t",
            0x00..=0x1f => {
                if start < i {
                    out.write_all(&bytes[start..i])?;
                }
                write!(out, "\\u{b:04x}")?;
                start = i + 1;
                continue;
            }
            _ => continue,
        };
        if start < i {
            out.write_all(&bytes[start..i])?;
        }
        out.write_all(esc)?;
        start = i + 1;
    }
    if start < bytes.len() {
        out.write_all(&bytes[start..])?;
    }
    Ok(())
}

fn write_u64_decimal(out: &mut impl Write, mut n: u64) -> io::Result<()> {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.write_all(&buf[i..])
}

fn read_line<T: DeserializeOwned>(
    input: &mut impl BufRead,
    line: &mut Vec<u8>,
) -> io::Result<Option<T>> {
    line.clear();
    if input.read_until(b'\n', line)? == 0 {
        return Ok(None);
    }
    Ok(Some(serde_json::from_slice(line)?))
}

fn parse_bytes_fast(line: &[u8]) -> Option<u64> {
    let mut end = line.len();
    while end > 0 && (line[end - 1] == b'\n' || line[end - 1] == b'\r') {
        end -= 1;
    }
    if end == 0 || line[end - 1] != b'}' {
        return None;
    }
    end -= 1;
    let digits_end = end;
    while end > 0 && line[end - 1].is_ascii_digit() {
        end -= 1;
    }
    if end == digits_end {
        return None;
    }
    const MARKER: &[u8] = b",\"bytes\":";
    if end < MARKER.len() || &line[end - MARKER.len()..end] != MARKER {
        return None;
    }
    let mut value = 0u64;
    for &b in &line[end..digits_end] {
        value = value.checked_mul(10)?.checked_add(u64::from(b - b'0'))?;
    }
    Some(value)
}

fn parse_canonical_record_into(line: &[u8], path_out: &mut String) -> Option<u64> {
    const PREFIX: &[u8] = b"{\"path\":\"";
    const MARKER: &[u8] = b"\",\"bytes\":";
    if !line.starts_with(PREFIX) {
        return None;
    }
    let mut end = line.len();
    while end > 0 && (line[end - 1] == b'\n' || line[end - 1] == b'\r') {
        end -= 1;
    }
    if end == 0 || line[end - 1] != b'}' {
        return None;
    }
    end -= 1;
    let digits_end = end;
    while end > 0 && line[end - 1].is_ascii_digit() {
        end -= 1;
    }
    if end == digits_end || end < PREFIX.len() + MARKER.len() {
        return None;
    }
    let marker_start = end - MARKER.len();
    if &line[marker_start..end] != MARKER {
        return None;
    }
    let mut bytes = 0u64;
    for &b in &line[end..digits_end] {
        bytes = bytes.checked_mul(10)?.checked_add(u64::from(b - b'0'))?;
    }
    let raw = std::str::from_utf8(&line[PREFIX.len()..marker_start]).ok()?;
    let raw_bytes = raw.as_bytes();
    path_out.clear();
    let mut seg_start = 0usize;
    let mut i = 0usize;
    while i < raw_bytes.len() {
        match raw_bytes[i] {
            b'"' => return None,
            b'\\' => {
                if seg_start < i {
                    path_out.push_str(&raw[seg_start..i]);
                }
                let esc = *raw_bytes.get(i + 1)?;
                let ch = match esc {
                    b'"' => '"',
                    b'\\' => '\\',
                    b'/' => '/',
                    b'b' => '\x08',
                    b'f' => '\x0c',
                    b'n' => '\n',
                    b'r' => '\r',
                    b't' => '\t',
                    _ => return None,
                };
                path_out.push(ch);
                i += 2;
                seg_start = i;
            }
            _ => i += 1,
        }
    }
    if seg_start < raw_bytes.len() {
        path_out.push_str(&raw[seg_start..]);
    }
    Some(bytes)
}

fn parse_record_into(line: &[u8], path_out: &mut String) -> io::Result<u64> {
    if let Some(bytes) = parse_canonical_record_into(line, path_out) {
        return Ok(bytes);
    }
    let rec: Record = serde_json::from_slice(line)?;
    path_out.clear();
    path_out.push_str(&rec.path);
    Ok(rec.bytes)
}

pub(super) struct Reader {
    input: BufReader<GzDecoder<BufReader<File>>>,
    line: Vec<u8>,
    pub header: Header,
}

impl Reader {
    pub fn open(path: &Path) -> io::Result<Self> {
        let mut input = BufReader::with_capacity(
            128 * 1024,
            GzDecoder::new(BufReader::with_capacity(64 * 1024, File::open(path)?)),
        );
        let mut line = Vec::with_capacity(256);
        let header = read_line(&mut input, &mut line)?
            .ok_or_else(|| io::Error::other("Empty scan snapshot."))?;
        Ok(Self {
            input,
            line,
            header,
        })
    }

    pub fn advance_raw(&mut self) -> io::Result<bool> {
        self.line.clear();
        Ok(self.input.read_until(b'\n', &mut self.line)? != 0)
    }

    pub fn raw_line(&self) -> &[u8] {
        &self.line
    }

    #[allow(dead_code)]
    pub fn next(&mut self) -> io::Result<Option<Record>> {
        read_line(&mut self.input, &mut self.line)
    }

    /// Reads the next record's byte size without allocating or parsing the path string.
    pub fn next_bytes(&mut self) -> io::Result<Option<u64>> {
        if !self.advance_raw()? {
            return Ok(None);
        }
        if let Some(bytes) = parse_bytes_fast(&self.line) {
            return Ok(Some(bytes));
        }
        let rec: Record = serde_json::from_slice(&self.line)?;
        Ok(Some(rec.bytes))
    }

    /// Advances until a record whose `bytes` is in `sizes` is found, skipping JSON
    /// path parsing for non-matching lines.
    pub fn next_if_size_in(
        &mut self,
        sizes: &HashSet<u64>,
        cancel: &AtomicBool,
    ) -> io::Result<Option<Record>> {
        loop {
            cancelled(cancel)?;
            if !self.advance_raw()? {
                return Ok(None);
            }
            if let Some(bytes) = parse_bytes_fast(&self.line) {
                if !sizes.contains(&bytes) {
                    continue;
                }
                let mut path = String::new();
                let parsed_bytes = parse_record_into(&self.line, &mut path)?;
                return Ok(Some(Record {
                    path,
                    bytes: parsed_bytes,
                }));
            }
            let rec: Record = serde_json::from_slice(&self.line)?;
            if sizes.contains(&rec.bytes) {
                return Ok(Some(rec));
            }
        }
    }
}

pub(super) fn cancelled(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(AtomicOrdering::Relaxed) {
        Err(io::Error::other("Cancelled."))
    } else {
        Ok(())
    }
}

pub(super) fn record(
    base: &Path,
    roots: &[String],
    tree: &ScanTree,
    errors: usize,
    cancel: &AtomicBool,
) -> io::Result<Snapshot> {
    cancelled(cancel)?;
    let mut roots = roots.to_vec();
    // Windows directories can opt into case sensitivity. Retain the scanner's spelling.
    roots.sort_unstable();
    roots.dedup();
    let key = Sha256::digest(serde_json::to_vec(&roots)?);
    let folder = base.join(data_encoding::HEXLOWER.encode(&key));
    fs::create_dir_all(&folder)?;
    let mut folders: Vec<(usize, String)> = (0..tree.len())
        .filter(|&id| tree.is_dir(id) && !tree.deleted(id))
        .map(|id| (id, tree.path_of(id)))
        .collect();
    folders.sort_unstable_by(|a, b| {
        a.1.trim_end_matches(tree.separator)
            .cmp(b.1.trim_end_matches(tree.separator))
    });
    let header = Header {
        at: chrono::Utc::now().timestamp_millis(),
        bytes: tree.size(tree.root),
        files: tree.files(tree.root),
        incomplete: tree.incomplete(tree.root) || errors != 0,
    };
    let mut tmp = tempfile::Builder::new()
        .prefix("scan-")
        .suffix(".tmp")
        .tempfile_in(&folder)?;
    {
        // Buffer uncompressed JSON writes *before* GzEncoder so flate2 compresses 64 KiB
        // chunks at a time instead of millions of tiny per-token deflate + CRC32 calls.
        let mut out = BufWriter::with_capacity(
            64 * 1024,
            GzEncoder::new(tmp.as_file_mut(), Compression::fast()),
        );
        json_line(&mut out, &header)?;
        let mut files: Vec<usize> = Vec::new();
        let mut escaped_prefix = Vec::<u8>::with_capacity(256);
        let mut sep_buf = [0u8; 4];
        let sep_str = tree.separator.encode_utf8(&mut sep_buf);
        for (folder_id, folder_path) in folders {
            cancelled(cancel)?;
            files.extend(
                tree.children(folder_id)
                    .filter(|&id| !tree.is_dir(id) && !tree.deleted(id)),
            );
            if files.is_empty() {
                continue;
            }
            files.sort_unstable_by(|&a, &b| tree.name(a).cmp(tree.name(b)));
            escaped_prefix.clear();
            if !folder_path.is_empty() {
                write_json_str_body(&mut escaped_prefix, &folder_path)?;
                if !folder_path.ends_with(tree.separator) {
                    write_json_str_body(&mut escaped_prefix, sep_str)?;
                }
            }
            for (idx, file_id) in files.drain(..).enumerate() {
                if idx & 0x3ff == 0 {
                    cancelled(cancel)?;
                }
                out.write_all(b"{\"path\":\"")?;
                out.write_all(&escaped_prefix)?;
                write_json_str_body(&mut out, tree.name(file_id))?;
                out.write_all(b"\",\"bytes\":")?;
                write_u64_decimal(&mut out, tree.size(file_id))?;
                out.write_all(b"}\n")?;
            }
        }
        let gz = out.into_inner().map_err(io::IntoInnerError::into_error)?;
        gz.finish()?.flush()?;
    }
    let stem = tmp.path().file_stem().unwrap_or_default().to_string_lossy();
    let path = folder.join(format!("{:016}-{stem}.scan.gz", header.at));
    cancelled(cancel)?;
    tmp.persist_noclobber(&path)?;
    if let Ok(paths) = paths(&folder) {
        for old in paths.into_iter().skip(RETENTION) {
            let _ = fs::remove_file(old);
        }
    }
    let roots = roots.into_iter().filter(|p| !p.contains('\0')).map(PathBuf::from).collect();
    Ok(Snapshot { header, path, roots })
}

fn paths(folder: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths: Vec<_> = fs::read_dir(folder)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().ends_with(".scan.gz"))
        })
        .collect();
    paths.sort_unstable_by(|a, b| b.cmp(a));
    Ok(paths)
}

pub(super) fn history(
    current: &Snapshot,
    cancel: &AtomicBool,
) -> io::Result<(Vec<Snapshot>, usize)> {
    let mut answer = Vec::new();
    let mut unreadable = 0;
    let dir = current
        .path
        .parent()
        .ok_or_else(|| io::Error::other("Missing scan history folder."))?;
    for path in paths(dir)?.into_iter().filter(|path| path < &current.path) {
        cancelled(cancel)?;
        match Reader::open(&path) {
            Ok(reader) => answer.push(Snapshot {
                header: reader.header,
                roots: current.roots.clone(),
                path,
            }),
            Err(_) => unreadable += 1,
        }
    }
    Ok((answer, unreadable))
}

#[derive(Clone, Serialize)]
pub(super) struct Change {
    pub path: String,
    pub before: Option<u64>,
    pub after: Option<u64>,
}

impl Change {
    pub fn delta(&self) -> i128 {
        i128::from(self.after.unwrap_or(0)) - i128::from(self.before.unwrap_or(0))
    }
}

#[derive(Clone, Default, Serialize)]
pub(super) struct Changes {
    pub count: usize,
    pub rows: Vec<Change>,
}

impl Changes {
    fn add(&mut self, row: Change) {
        self.count += 1;
        self.rows.push(row);
        if self.rows.len() == CHANGE_LIMIT * 2 {
            self.trim();
        }
    }

    fn trim(&mut self) {
        self.rows.sort_unstable_by(|a, b| {
            b.delta()
                .abs()
                .cmp(&a.delta().abs())
                .then_with(|| a.path.cmp(&b.path))
        });
        self.rows.truncate(CHANGE_LIMIT);
    }
}

#[derive(Clone, Default, Serialize)]
pub(super) struct Comparison {
    pub added: Changes,
    pub removed: Changes,
    pub changed: Changes,
    pub growth: Changes,
    pub folders: Changes,
    pub applications: Changes,
}

pub(super) fn compare(
    old: &Snapshot,
    new: &Snapshot,
    cancel: &AtomicBool,
) -> io::Result<Comparison> {
    let roots = &new.roots;
    let (mut old, mut new) = (Reader::open(&old.path)?, Reader::open(&new.path)?);
    let mut has_old = old.advance_raw()?;
    let mut has_new = new.advance_raw()?;
    let mut old_path = String::with_capacity(256);
    let mut new_path = String::with_capacity(256);
    let mut old_bytes = 0u64;
    let mut new_bytes = 0u64;
    let mut old_parsed = false;
    let mut new_parsed = false;
    let mut out = Comparison::default();
    // Accumulate before trimming the individual-file lists. Small files often
    // account for most of the growth in caches and build trees.
    let mut folders = std::collections::HashMap::<String, (u64, u64)>::new();
    let mut applications = std::collections::HashMap::<String, (u64, u64)>::new();
    let mut tally = |path: &str, before: u64, after: u64| {
        if let Some(name) = super::tools::application(path) {
            let totals = applications.entry(name).or_default();
            totals.0 = totals.0.saturating_add(before);
            totals.1 = totals.1.saturating_add(after);
        }
        for folder in Path::new(path).ancestors().skip(1) {
            let k = folder.as_os_str().to_string_lossy();
            let totals =
                if let Some(v) = folders.get_mut(k.as_ref()) { v } else { folders.entry(k.into_owned()).or_default() };
            totals.0 = totals.0.saturating_add(before);
            totals.1 = totals.1.saturating_add(after);
            if roots.iter().any(|root| root == folder) {
                break;
            }
        }
    };
    while has_old || has_new {
        cancelled(cancel)?;
        if has_old && has_new && old.raw_line() == new.raw_line() {
            has_old = old.advance_raw()?;
            has_new = new.advance_raw()?;
            old_parsed = false;
            new_parsed = false;
            continue;
        }
        if has_old && !old_parsed {
            old_bytes = parse_record_into(old.raw_line(), &mut old_path)?;
            old_parsed = true;
        }
        if has_new && !new_parsed {
            new_bytes = parse_record_into(new.raw_line(), &mut new_path)?;
            new_parsed = true;
        }
        let order = match (has_old, has_new) {
            (true, true) => key(&old_path).cmp(&key(&new_path)),
            (true, false) => Ordering::Less,
            _ => Ordering::Greater,
        };
        let change = match order {
            Ordering::Less => {
                tally(&old_path, old_bytes, 0);
                out.removed.add(Change {
                    path: old_path.clone(),
                    before: Some(old_bytes),
                    after: None,
                });
                has_old = old.advance_raw()?;
                old_parsed = false;
                continue;
            }
            Ordering::Greater => {
                let change = Change {
                    path: new_path.clone(),
                    before: None,
                    after: Some(new_bytes),
                };
                has_new = new.advance_raw()?;
                new_parsed = false;
                change
            }
            Ordering::Equal => {
                let b_old = old_bytes;
                let b_new = new_bytes;
                has_old = old.advance_raw()?;
                has_new = new.advance_raw()?;
                old_parsed = false;
                new_parsed = false;
                if b_old == b_new {
                    continue;
                }
                Change {
                    path: new_path.clone(),
                    before: Some(b_old),
                    after: Some(b_new),
                }
            }
        };
        tally(&change.path, change.before.unwrap_or_default(), change.after.unwrap_or_default());
        if change.delta() > 0 {
            out.growth.add(Change {
                path: change.path.clone(),
                before: change.before,
                after: change.after,
            });
        }
        if change.before.is_some() {
            out.changed.add(change);
        } else {
            out.added.add(change);
        }
    }
    for (path, (before, after)) in applications {
        if before != after {
            out.applications.add(Change { path, before: Some(before), after: Some(after) });
        }
    }
    for (path, (before, after)) in folders {
        if before != after {
            out.folders.add(Change { path, before: Some(before), after: Some(after) });
        }
    }
    for rows in [
        &mut out.folders,
        &mut out.applications,
        &mut out.added,
        &mut out.removed,
        &mut out.changed,
        &mut out.growth,
    ] {
        rows.trim();
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_paths_in_order_even_when_folders_share_a_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().to_string_lossy().into_owned();
        let snap = |items: &[(&str, u64)], errors| {
            let mut tree = ScanTree::new_root(base.clone(), base.clone(), true);
            let sibling = tree.add_node(
                0,
                "a-1".into(),
                dir.path().join("a-1").to_string_lossy().into_owned(),
                0,
                true,
                false,
            );
            let sub = tree.add_node(
                0,
                "a".into(),
                dir.path().join("a").to_string_lossy().into_owned(),
                0,
                true,
                false,
            );
            for (i, (name, bytes)) in items.iter().enumerate() {
                tree.add_node(
                    if i % 2 == 0 { sub } else { sibling },
                    (*name).into(),
                    String::new(),
                    *bytes,
                    false,
                    false,
                );
            }
            tree.finalize();
            record(
                dir.path(),
                std::slice::from_ref(&base),
                &tree,
                errors,
                &AtomicBool::new(false),
            )
            .unwrap()
        };
        let old = snap(
            &[("removed", 4), ("grew", 5), ("shrunk", 9), ("same", 10)],
            0,
        );
        let new = snap(&[("added", 3), ("grew", 8), ("shrunk", 1), ("same", 10)], 1);
        let cancel = AtomicBool::new(false);
        let c = compare(&old, &new, &cancel).unwrap();
        assert_eq!(
            (
                c.added.count,
                c.removed.count,
                c.changed.count,
                c.growth.count
            ),
            (1, 1, 2, 2)
        );
        assert_eq!(c.changed.rows[0].delta(), -8);
        assert!(new.header.incomplete);
        cancel.store(true, AtomicOrdering::Relaxed);
        assert!(compare(&old, &new, &cancel).is_err());
    }
}
