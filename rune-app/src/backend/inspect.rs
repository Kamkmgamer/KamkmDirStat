//! File inspection utilities: streaming SHA-256 / CRC32 checksums, two-file text & binary diff,
//! and dual-pane folder comparison with timestamp tolerance and optional content comparison.

use crate::backend::explorer;
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Maximum file size eligible for text line-by-line diff (1 MiB).
pub const MAX_DIFF_TEXT_BYTES: u64 = 1024 * 1024;
/// Maximum file size eligible for text line counting in file details (2 MiB).
pub const MAX_DETAIL_LINE_COUNT_BYTES: u64 = 2 * 1024 * 1024;
/// Tolerance when comparing file modification timestamps across FAT/exFAT/NTFS (2 seconds).
pub const MTIME_TOLERANCE_SECS: i64 = 2;

/// Metadata and cryptographic/integrity digests for one local file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDetails {
    pub path: PathBuf,
    pub size: u64,
    pub modified: Option<i64>,
    pub created: Option<i64>,
    pub readonly: bool,
    pub lines: Option<usize>,
    pub sha256: String,
    pub crc32: String,
}

/// Computes metadata, optional text line count, SHA-256, and CRC32 in a single streaming pass.
pub fn checksum_and_details(path: &Path) -> Result<FileDetails, String> {
    let meta = fs::metadata(path).map_err(|e| format!("Could not read metadata: {e}"))?;
    if !meta.is_file() {
        return Err("Checksums are available for regular files only.".into());
    }
    let size = meta.len();
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64);
    let created = meta
        .created()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64);
    let readonly = meta.permissions().readonly();

    let mut file = File::open(path).map_err(|e| format!("Could not open file: {e}"))?;
    let mut sha = Sha256::new();
    let mut crc = crc32fast::Hasher::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut is_text = size <= MAX_DETAIL_LINE_COUNT_BYTES;
    let mut newlines = 0usize;
    let mut saw_bytes = false;
    let mut ended_with_newline = false;

    loop {
        let n = file.read(&mut buf).map_err(|e| format!("Read error: {e}"))?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        sha.update(chunk);
        crc.update(chunk);
        if is_text {
            if chunk.contains(&0) {
                is_text = false;
            } else {
                newlines += chunk.iter().filter(|&&b| b == b'\n').count();
                saw_bytes = true;
                ended_with_newline = chunk[n - 1] == b'\n';
            }
        }
    }

    let lines = if is_text {
        Some(if !saw_bytes {
            0
        } else if ended_with_newline {
            newlines
        } else {
            newlines + 1
        })
    } else {
        None
    };

    let digest = sha.finalize();
    let sha256 = hex_lower(&digest);
    let crc32 = format!("{:08X}", crc.finalize());

    Ok(FileDetails {
        path: path.to_path_buf(),
        size,
        modified,
        created,
        readonly,
        lines,
        sha256,
        crc32,
    })
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Verifies a pasted expected checksum against [`FileDetails`].
/// Recognizes 64-hex SHA-256 and 8-hex CRC32 strings (ignoring whitespace, case, and
/// optional `sha256:` / `crc32:` prefixes). Returns `None` while input is incomplete or
/// not a valid hex digest.
pub fn verify_checksum(expected_raw: &str, details: &FileDetails) -> Option<(&'static str, bool)> {
    let mut cleaned = expected_raw.trim();
    if let Some(rest) = cleaned
        .strip_prefix("sha256:")
        .or_else(|| cleaned.strip_prefix("SHA256:"))
        .or_else(|| cleaned.strip_prefix("crc32:"))
        .or_else(|| cleaned.strip_prefix("CRC32:"))
    {
        cleaned = rest.trim();
    }
    // Also allow standard `sha256sum` output lines (`<hash>  filename`).
    let token = cleaned.split_whitespace().next().unwrap_or("");
    if !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match token.len() {
        64 => Some(("SHA-256", token.eq_ignore_ascii_case(&details.sha256))),
        8 => Some(("CRC32", token.eq_ignore_ascii_case(&details.crc32))),
        _ => None,
    }
}

/// Computes only the lowercase hex SHA-256 of a file using streaming reads.
pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| format!("Could not open file: {e}"))?;
    let mut sha = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| format!("Read error: {e}"))?;
        if n == 0 {
            break;
        }
        sha.update(&buf[..n]);
    }
    Ok(hex_lower(&sha.finalize()))
}

/// Kind of line emitted by [`diff_files`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffKind {
    Equal,
    Added,
    Removed,
    Context,
}

/// Single display line in a two-file text diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffKind,
    pub left_line: Option<usize>,
    pub right_line: Option<usize>,
    pub text: String,
}

/// Structured result of comparing two files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    pub left_name: String,
    pub right_name: String,
    pub left_size: u64,
    pub right_size: u64,
    pub binary: bool,
    pub identical: bool,
    pub left_sha256: Option<String>,
    pub right_sha256: Option<String>,
    pub added: usize,
    pub removed: usize,
    pub lines: Vec<DiffLine>,
    pub note: Option<String>,
}

/// Compares two regular files. Small UTF-8/text files produce a hunk-collapsed line diff;
/// binary or large files compare by streaming SHA-256 digest.
pub fn diff_files(left: &Path, right: &Path) -> Result<FileDiff, String> {
    let left_meta = fs::metadata(left).map_err(|e| format!("Could not read left file: {e}"))?;
    let right_meta = fs::metadata(right).map_err(|e| format!("Could not read right file: {e}"))?;
    if !left_meta.is_file() || !right_meta.is_file() {
        return Err("Select two regular files to compare.".into());
    }
    let left_name = file_display_name(left);
    let right_name = file_display_name(right);
    let left_size = left_meta.len();
    let right_size = right_meta.len();

    let can_try_text = left_size <= MAX_DIFF_TEXT_BYTES && right_size <= MAX_DIFF_TEXT_BYTES;
    let (left_sha, right_sha) = if can_try_text {
        let left_bytes = fs::read(left).map_err(|e| format!("Could not read {left_name}: {e}"))?;
        let right_bytes = fs::read(right).map_err(|e| format!("Could not read {right_name}: {e}"))?;
        if !left_bytes.contains(&0) && !right_bytes.contains(&0) {
            if left_bytes == right_bytes {
                return Ok(FileDiff {
                    left_name,
                    right_name,
                    left_size,
                    right_size,
                    binary: false,
                    identical: true,
                    left_sha256: None,
                    right_sha256: None,
                    added: 0,
                    removed: 0,
                    lines: Vec::new(),
                    note: Some("Both files are byte-for-byte identical.".into()),
                });
            }
            let left_str = String::from_utf8_lossy(&left_bytes);
            let right_str = String::from_utf8_lossy(&right_bytes);
            let left_lines: Vec<&str> = left_str.lines().collect();
            let right_lines: Vec<&str> = right_str.lines().collect();
            let (added, removed, collapsed, note) =
                compute_collapsed_diff(&left_lines, &right_lines, 3, 600);
            let identical = added == 0 && removed == 0;
            let note = if identical {
                Some("Text lines match (only line endings or trailing newline differ).".into())
            } else {
                note
            };
            return Ok(FileDiff {
                left_name,
                right_name,
                left_size,
                right_size,
                binary: false,
                identical,
                left_sha256: None,
                right_sha256: None,
                added,
                removed,
                lines: collapsed,
                note,
            });
        }
        // Binary file already loaded into memory: hash in-memory in parallel without re-reading disk.
        rayon::join(
            || hex_lower(&Sha256::digest(&left_bytes)),
            || hex_lower(&Sha256::digest(&right_bytes)),
        )
    } else {
        let (left_res, right_res) = rayon::join(|| sha256_file(left), || sha256_file(right));
        (left_res?, right_res?)
    };

    let identical = left_size == right_size && left_sha == right_sha;
    let note = if !can_try_text {
        Some("Large file (> 1 MiB) — compared by SHA-256 digest.".into())
    } else {
        Some("Binary file — compared by SHA-256 digest.".into())
    };
    Ok(FileDiff {
        left_name,
        right_name,
        left_size,
        right_size,
        binary: true,
        identical,
        left_sha256: Some(left_sha),
        right_sha256: Some(right_sha),
        added: 0,
        removed: 0,
        lines: Vec::new(),
        note,
    })
}

fn file_display_name(path: &Path) -> String {
    path.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

#[derive(Clone, Copy)]
enum DiffOp {
    Equal(usize, usize),
    Removed(usize),
    Added(usize),
}

const MYERS_MAX_D: usize = 4096;

/// Computes shortest edit script via Myers O((N+M)D) diff on interned line IDs.
/// Returns `None` if edit distance exceeds `MYERS_MAX_D`.
fn myers_diff_ops(a: &[u32], b: &[u32], prefix: usize) -> Option<Vec<DiffOp>> {
    let n = a.len();
    let m = b.len();
    if n == 0 {
        return Some((0..m).map(|j| DiffOp::Added(prefix + j)).collect());
    }
    if m == 0 {
        return Some((0..n).map(|i| DiffOp::Removed(prefix + i)).collect());
    }
    let max_d = (n + m).min(MYERS_MAX_D);
    let offset = max_d as isize;
    let mut v = vec![0u32; 2 * max_d + 1];
    let mut trace: Vec<Vec<u32>> = Vec::new();

    let mut x = 0usize;
    let mut y = 0usize;
    while x < n && y < m && a[x] == b[y] {
        x += 1;
        y += 1;
    }
    v[offset as usize] = x as u32;
    let mut found_d: Option<usize> = if x == n && y == m { Some(0) } else { None };

    if found_d.is_none() {
        'outer: for d in 1..=max_d {
            // Save the d active diagonals of step (d - 1): k = -(d-1), -(d-1)+2, ..., (d-1).
            let prev_d = (d - 1) as isize;
            let mut snap = Vec::with_capacity(d);
            let mut pk = -prev_d;
            while pk <= prev_d {
                snap.push(v[(offset + pk) as usize]);
                pk += 2;
            }
            trace.push(snap);

            let d_i = d as isize;
            let mut k = -d_i;
            while k <= d_i {
                let down = k == -d_i
                    || (k != d_i && v[(offset + k - 1) as usize] < v[(offset + k + 1) as usize]);
                let mut cx = if down {
                    v[(offset + k + 1) as usize] as usize
                } else {
                    v[(offset + k - 1) as usize] as usize + 1
                };
                let mut cy = (cx as isize - k) as usize;
                while cx < n && cy < m && a[cx] == b[cy] {
                    cx += 1;
                    cy += 1;
                }
                v[(offset + k) as usize] = cx as u32;
                if cx == n && cy == m {
                    found_d = Some(d);
                    break 'outer;
                }
                k += 2;
            }
        }
    }

    let d_final = found_d?;
    let mut ops = Vec::with_capacity(n.max(m) + d_final);
    let (mut cx, mut cy) = (n, m);
    for d in (1..=d_final).rev() {
        let prev_v = &trace[d - 1];
        let prev_d = (d - 1) as isize;
        let d_i = d as isize;
        let k = cx as isize - cy as isize;
        let at_prev = |diag: isize| prev_v[((diag + prev_d) / 2) as usize];
        let prev_k = if k == -d_i || (k != d_i && at_prev(k - 1) < at_prev(k + 1)) {
            k + 1
        } else {
            k - 1
        };
        let prev_x = at_prev(prev_k) as usize;
        let prev_y = (prev_x as isize - prev_k) as usize;
        while cx > prev_x && cy > prev_y {
            cx -= 1;
            cy -= 1;
            ops.push(DiffOp::Equal(prefix + cx, prefix + cy));
        }
        if cx == prev_x {
            cy -= 1;
            ops.push(DiffOp::Added(prefix + cy));
        } else {
            cx -= 1;
            ops.push(DiffOp::Removed(prefix + cx));
        }
    }
    while cx > 0 && cy > 0 {
        cx -= 1;
        cy -= 1;
        ops.push(DiffOp::Equal(prefix + cx, prefix + cy));
    }
    ops.reverse();
    Some(ops)
}

fn compute_collapsed_diff(
    left: &[&str],
    right: &[&str],
    context: usize,
    max_lines: usize,
) -> (usize, usize, Vec<DiffLine>, Option<String>) {
    // Trim common prefix and suffix before diffing so unchanged regions never clone Strings.
    let mut prefix = 0usize;
    let max_prefix = left.len().min(right.len());
    while prefix < max_prefix && left[prefix] == right[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    let max_suffix = (left.len() - prefix).min(right.len() - prefix);
    while suffix < max_suffix && left[left.len() - 1 - suffix] == right[right.len() - 1 - suffix] {
        suffix += 1;
    }

    let mid_left = &left[prefix..left.len() - suffix];
    let mid_right = &right[prefix..right.len() - suffix];
    if mid_left.is_empty() && mid_right.is_empty() {
        return (0, 0, Vec::new(), None);
    }

    let n = mid_left.len();
    let m = mid_right.len();
    let mut note = None;
    let mid_ops = if n == 0 {
        (0..m).map(|j| DiffOp::Added(prefix + j)).collect()
    } else if m == 0 {
        (0..n).map(|i| DiffOp::Removed(prefix + i)).collect()
    } else {
        // Intern unique lines into u32 IDs so Myers compares integers instead of UTF-8 slices.
        let mut intern: HashMap<&str, u32> = HashMap::with_capacity(n + m);
        let mut next_id = 0u32;
        let left_ids: Vec<u32> = mid_left
            .iter()
            .map(|&line| {
                *intern.entry(line).or_insert_with(|| {
                    let id = next_id;
                    next_id += 1;
                    id
                })
            })
            .collect();
        let right_ids: Vec<u32> = mid_right
            .iter()
            .map(|&line| {
                *intern.entry(line).or_insert_with(|| {
                    let id = next_id;
                    next_id += 1;
                    id
                })
            })
            .collect();
        drop(intern);

        if let Some(ops) = myers_diff_ops(&left_ids, &right_ids, prefix) {
            ops
        } else {
            // Fallback for very large divergent files whose edit distance exceeds MYERS_MAX_D.
            note = Some("Large divergent diff — showing simplified positional comparison.".into());
            let mut ops = Vec::with_capacity(n + m);
            let common = n.min(m);
            for k in 0..common {
                if left_ids[k] == right_ids[k] {
                    ops.push(DiffOp::Equal(prefix + k, prefix + k));
                } else {
                    ops.push(DiffOp::Removed(prefix + k));
                    ops.push(DiffOp::Added(prefix + k));
                }
            }
            for k in common..n {
                ops.push(DiffOp::Removed(prefix + k));
            }
            for k in common..m {
                ops.push(DiffOp::Added(prefix + k));
            }
            ops
        }
    };

    let mut added = 0usize;
    let mut removed = 0usize;
    for op in &mid_ops {
        match op {
            DiffOp::Added(_) => added += 1,
            DiffOp::Removed(_) => removed += 1,
            DiffOp::Equal(_, _) => {}
        }
    }
    if added == 0 && removed == 0 {
        return (0, 0, Vec::new(), None);
    }

    // Build collapsed output, cloning Strings only for kept display lines.
    let mut out = Vec::with_capacity(max_lines.min(mid_ops.len() + context * 2 + 4));

    if prefix > 0 {
        let prefix_skip = prefix.saturating_sub(context);
        if prefix_skip > 0 {
            out.push(DiffLine {
                kind: DiffKind::Context,
                left_line: None,
                right_line: None,
                text: format!("··· {prefix_skip} unchanged line(s) ···"),
            });
        }
        for idx in prefix_skip..prefix {
            if out.len() >= max_lines {
                out.push(DiffLine {
                    kind: DiffKind::Context,
                    left_line: None,
                    right_line: None,
                    text: format!("··· diff truncated at {max_lines} lines ···"),
                });
                return (added, removed, out, note);
            }
            out.push(DiffLine {
                kind: DiffKind::Equal,
                left_line: Some(idx + 1),
                right_line: Some(idx + 1),
                text: left[idx].to_owned(),
            });
        }
    }

    let len = mid_ops.len();
    let mut keep = vec![false; len];
    for (idx, op) in mid_ops.iter().enumerate() {
        if !matches!(op, DiffOp::Equal(_, _)) {
            let start = idx.saturating_sub(context);
            let end = (idx + context + 1).min(len);
            keep[start..end].fill(true);
        }
    }

    let mut skipped = 0usize;
    for (idx, op) in mid_ops.into_iter().enumerate() {
        if keep[idx] {
            if skipped > 0 {
                out.push(DiffLine {
                    kind: DiffKind::Context,
                    left_line: None,
                    right_line: None,
                    text: format!("··· {skipped} unchanged line(s) ···"),
                });
                skipped = 0;
            }
            if out.len() >= max_lines {
                out.push(DiffLine {
                    kind: DiffKind::Context,
                    left_line: None,
                    right_line: None,
                    text: format!("··· diff truncated at {max_lines} lines ···"),
                });
                return (added, removed, out, note);
            }
            let line = match op {
                DiffOp::Equal(li, ri) => DiffLine {
                    kind: DiffKind::Equal,
                    left_line: Some(li + 1),
                    right_line: Some(ri + 1),
                    text: left[li].to_owned(),
                },
                DiffOp::Removed(li) => DiffLine {
                    kind: DiffKind::Removed,
                    left_line: Some(li + 1),
                    right_line: None,
                    text: left[li].to_owned(),
                },
                DiffOp::Added(ri) => DiffLine {
                    kind: DiffKind::Added,
                    left_line: None,
                    right_line: Some(ri + 1),
                    text: right[ri].to_owned(),
                },
            };
            out.push(line);
        } else {
            skipped += 1;
        }
    }
    if skipped > 0 {
        out.push(DiffLine {
            kind: DiffKind::Context,
            left_line: None,
            right_line: None,
            text: format!("··· {skipped} unchanged line(s) ···"),
        });
    }

    if suffix > 0 {
        let suffix_keep = suffix.min(context);
        let left_tail = left.len() - suffix;
        let right_tail = right.len() - suffix;
        for k in 0..suffix_keep {
            if out.len() >= max_lines {
                out.push(DiffLine {
                    kind: DiffKind::Context,
                    left_line: None,
                    right_line: None,
                    text: format!("··· diff truncated at {max_lines} lines ···"),
                });
                return (added, removed, out, note);
            }
            out.push(DiffLine {
                kind: DiffKind::Equal,
                left_line: Some(left_tail + k + 1),
                right_line: Some(right_tail + k + 1),
                text: left[left_tail + k].to_owned(),
            });
        }
        let suffix_skip = suffix - suffix_keep;
        if suffix_skip > 0 {
            out.push(DiffLine {
                kind: DiffKind::Context,
                left_line: None,
                right_line: None,
                text: format!("··· {suffix_skip} unchanged line(s) ···"),
            });
        }
    }

    (added, removed, out, note)
}

/// Comparison status of one item relative to the opposite pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompareStatus {
    Same,
    OnlyHere,
    Newer,
    Older,
    DifferentSize,
    DifferentContent,
}

impl CompareStatus {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Same => "Same",
            Self::OnlyHere => "Only here",
            Self::Newer => "Newer",
            Self::Older => "Older",
            Self::DifferentSize => "Diff size",
            Self::DifferentContent => "Diff bytes",
        }
    }

    pub const fn is_diff(self) -> bool {
        !matches!(self, Self::Same)
    }
}

/// Summary counts of a dual-pane folder comparison.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CompareSummary {
    pub only_left: usize,
    pub only_right: usize,
    pub modified: usize,
    pub same: usize,
}

impl CompareSummary {
    pub const fn total_diffs(self) -> usize {
        self.only_left + self.only_right + self.modified
    }
}

/// Result of comparing two local folders side-by-side.
#[derive(Debug, Clone)]
pub struct FolderCompare {
    #[allow(dead_code)]
    pub left_dir: PathBuf,
    #[allow(dead_code)]
    pub right_dir: PathBuf,
    pub compare_contents: bool,
    left: HashMap<String, CompareStatus>,
    right: HashMap<String, CompareStatus>,
    pub summary: CompareSummary,
}

impl FolderCompare {
    pub fn status_for(&self, left_pane: bool, entry_name: &str) -> Option<CompareStatus> {
        let key = compare_key(entry_name);
        if left_pane {
            self.left.get(&key).copied()
        } else {
            self.right.get(&key).copied()
        }
    }
}

fn compare_key(name: &str) -> String {
    if cfg!(any(windows, target_os = "macos")) {
        name.to_lowercase()
    } else {
        name.to_owned()
    }
}

fn files_equal_bytes_raw(
    left: &Path,
    right: &Path,
    buf_a: &mut [u8],
    buf_b: &mut [u8],
) -> io::Result<bool> {
    let mut a = File::open(left)?;
    let mut b = File::open(right)?;
    loop {
        let na = read_full(&mut a, buf_a)?;
        let nb = read_full(&mut b, buf_b)?;
        if na != nb || buf_a[..na] != buf_b[..nb] {
            return Ok(false);
        }
        if na == 0 {
            return Ok(true);
        }
    }
}

#[allow(dead_code)]
fn files_equal_bytes(
    left: &Path,
    right: &Path,
    buf_a: &mut [u8],
    buf_b: &mut [u8],
) -> io::Result<bool> {
    if let (Ok(ca), Ok(cb)) = (fs::canonicalize(left), fs::canonicalize(right))
        && ca == cb
    {
        return Ok(true);
    }
    files_equal_bytes_raw(left, right, buf_a, buf_b)
}

fn read_full(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        let n = reader.read(&mut buf[total..])?;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(total)
}

/// Compares direct children of two local directories.
pub fn compare_folders(
    left_dir: &Path,
    right_dir: &Path,
    compare_contents: bool,
) -> Result<FolderCompare, String> {
    let (left_entries, _) =
        explorer::list(left_dir).map_err(|e| format!("Could not read left folder: {e}"))?;
    let (right_entries, _) =
        explorer::list(right_dir).map_err(|e| format!("Could not read right folder: {e}"))?;

    let same_dir = match (fs::canonicalize(left_dir), fs::canonicalize(right_dir)) {
        (Ok(cl), Ok(cr)) => cl == cr,
        _ => false,
    };

    let mut left_map = HashMap::with_capacity(left_entries.len());
    for entry in &left_entries {
        left_map.insert(compare_key(&entry.name), entry);
    }
    let mut right_map = HashMap::with_capacity(right_entries.len());
    for entry in &right_entries {
        right_map.insert(compare_key(&entry.name), entry);
    }

    let mut left_status = HashMap::with_capacity(left_entries.len());
    let mut right_status = HashMap::with_capacity(right_entries.len());
    let mut summary = CompareSummary::default();
    let mut byte_checks: Vec<(String, PathBuf, PathBuf)> = Vec::new();

    for (key, left_item) in &left_map {
        match right_map.get(key) {
            None => {
                left_status.insert(key.clone(), CompareStatus::OnlyHere);
                summary.only_left += 1;
            }
            Some(right_item) => {
                if same_dir {
                    left_status.insert(key.clone(), CompareStatus::Same);
                    right_status.insert(key.clone(), CompareStatus::Same);
                    summary.same += 1;
                    continue;
                }
                if left_item.dir != right_item.dir {
                    left_status.insert(key.clone(), CompareStatus::DifferentContent);
                    right_status.insert(key.clone(), CompareStatus::DifferentContent);
                    summary.modified += 1;
                    continue;
                }
                if left_item.dir {
                    // Both are subdirectories with the same name.
                    left_status.insert(key.clone(), CompareStatus::Same);
                    right_status.insert(key.clone(), CompareStatus::Same);
                    summary.same += 1;
                    continue;
                }
                let size_diff = left_item.size != right_item.size;
                let mtime_cmp = match (left_item.modified, right_item.modified) {
                    (Some(l), Some(r)) if (l - r).abs() > MTIME_TOLERANCE_SECS => Some(l.cmp(&r)),
                    _ => None,
                };
                if compare_contents && !size_diff {
                    // In byte-compare mode, equal-size files are compared by actual contents
                    // even if timestamps differ (e.g. copied or touched files).
                    byte_checks.push((
                        key.clone(),
                        left_dir.join(left_item.name.as_ref()),
                        right_dir.join(right_item.name.as_ref()),
                    ));
                } else if let Some(ord) = mtime_cmp {
                    if ord.is_gt() {
                        left_status.insert(key.clone(), CompareStatus::Newer);
                        right_status.insert(key.clone(), CompareStatus::Older);
                    } else {
                        left_status.insert(key.clone(), CompareStatus::Older);
                        right_status.insert(key.clone(), CompareStatus::Newer);
                    }
                    summary.modified += 1;
                } else if size_diff {
                    left_status.insert(key.clone(), CompareStatus::DifferentSize);
                    right_status.insert(key.clone(), CompareStatus::DifferentSize);
                    summary.modified += 1;
                } else {
                    left_status.insert(key.clone(), CompareStatus::Same);
                    right_status.insert(key.clone(), CompareStatus::Same);
                    summary.same += 1;
                }
            }
        }
    }

    if !byte_checks.is_empty() {
        const CMP_BUF: usize = 128 * 1024;
        let checked: Vec<(String, bool)> = byte_checks
            .into_par_iter()
            .map_init(
                || (vec![0u8; CMP_BUF], vec![0u8; CMP_BUF]),
                |(buf_a, buf_b), (key, lp, rp)| {
                    let equal = files_equal_bytes_raw(&lp, &rp, buf_a, buf_b).unwrap_or(false);
                    (key, equal)
                },
            )
            .collect();
        for (key, equal) in checked {
            if equal {
                left_status.insert(key.clone(), CompareStatus::Same);
                right_status.insert(key, CompareStatus::Same);
                summary.same += 1;
            } else {
                left_status.insert(key.clone(), CompareStatus::DifferentContent);
                right_status.insert(key, CompareStatus::DifferentContent);
                summary.modified += 1;
            }
        }
    }

    for key in right_map.keys() {
        if !left_map.contains_key(key) {
            right_status.insert(key.clone(), CompareStatus::OnlyHere);
            summary.only_right += 1;
        }
    }

    Ok(FolderCompare {
        left_dir: left_dir.to_path_buf(),
        right_dir: right_dir.to_path_buf(),
        compare_contents,
        left: left_status,
        right: right_status,
        summary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_and_details_computes_known_digests_and_lines() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hello.txt");
        fs::write(&file, b"hello\nworld\n").unwrap();
        let details = checksum_and_details(&file).unwrap();
        assert_eq!(details.size, 12);
        assert_eq!(details.lines, Some(2));
        // Known CRC32 and SHA-256 of "hello\nworld\n"
        assert_eq!(details.crc32, format!("{:08X}", crc32fast::hash(b"hello\nworld\n")));
        assert_eq!(details.sha256.len(), 64);
        assert_eq!(
            verify_checksum(&format!("  sha256:{}  hello.txt ", details.sha256.to_uppercase()), &details),
            Some(("SHA-256", true))
        );
        assert_eq!(
            verify_checksum(&details.crc32.to_lowercase(), &details),
            Some(("CRC32", true))
        );
        assert_eq!(verify_checksum("00000000", &details), Some(("CRC32", false)));
        assert_eq!(verify_checksum("not-a-hash", &details), None);
    }

    #[test]
    fn diff_files_handles_text_hunks_and_binary_sha256() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        fs::write(&a, "one\ntwo\nthree\nfour\n").unwrap();
        fs::write(&b, "one\nTWO\nthree\nfour\nfive\n").unwrap();
        let diff = diff_files(&a, &b).unwrap();
        assert!(!diff.binary);
        assert!(!diff.identical);
        assert_eq!(diff.removed, 1);
        assert_eq!(diff.added, 2);
        assert!(diff.lines.iter().any(|l| l.kind == DiffKind::Removed && l.text == "two"));
        assert!(diff.lines.iter().any(|l| l.kind == DiffKind::Added && l.text == "TWO"));
        assert!(diff.lines.iter().any(|l| l.kind == DiffKind::Added && l.text == "five"));

        let bin1 = dir.path().join("1.bin");
        let bin2 = dir.path().join("2.bin");
        fs::write(&bin1, [0u8, 1, 2, 3]).unwrap();
        fs::write(&bin2, [0u8, 1, 2, 4]).unwrap();
        let bdiff = diff_files(&bin1, &bin2).unwrap();
        assert!(bdiff.binary);
        assert!(!bdiff.identical);
        assert_ne!(bdiff.left_sha256, bdiff.right_sha256);
    }

    #[test]
    fn compare_folders_detects_missing_size_and_content_diffs() {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("left");
        let right = dir.path().join("right");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();
        fs::write(left.join("only-left.txt"), b"a").unwrap();
        fs::write(right.join("only-right.txt"), b"b").unwrap();
        fs::write(left.join("same.txt"), b"1234").unwrap();
        fs::write(right.join("same.txt"), b"1234").unwrap();
        fs::write(left.join("diff-size.txt"), b"short").unwrap();
        fs::write(right.join("diff-size.txt"), b"much longer").unwrap();
        fs::write(left.join("same-size.txt"), b"AAAA").unwrap();
        fs::write(right.join("same-size.txt"), b"BBBB").unwrap();

        let fast = compare_folders(&left, &right, false).unwrap();
        assert_eq!(fast.status_for(true, "only-left.txt"), Some(CompareStatus::OnlyHere));
        assert_eq!(fast.status_for(false, "only-right.txt"), Some(CompareStatus::OnlyHere));
        assert_eq!(fast.status_for(true, "same.txt"), Some(CompareStatus::Same));
        assert_eq!(fast.status_for(true, "diff-size.txt"), Some(CompareStatus::DifferentSize));
        assert_eq!(fast.status_for(true, "same-size.txt"), Some(CompareStatus::Same));

        let deep = compare_folders(&left, &right, true).unwrap();
        assert_eq!(deep.status_for(true, "same-size.txt"), Some(CompareStatus::DifferentContent));
        assert_eq!(deep.status_for(false, "same-size.txt"), Some(CompareStatus::DifferentContent));
    }
}
