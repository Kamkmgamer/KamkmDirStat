//! The pure parts of live indexes, ported from `index_windows.go`: change journal records,
//! applying them to an index, and making an index from a drive's master file table.
//!
//! The change journal is a log NTFS keeps of every file created, renamed, changed or
//! deleted on a drive. An index read from the master file table is kept current by reading
//! the journal from the point the table was read at.

use crate::backend::ntfs;
use crate::backend::search::Index;
use std::collections::HashMap;

pub const FSCTL_QUERY_USN_JOURNAL: u32 = 0x0009_00f4;
pub const FSCTL_READ_USN_JOURNAL: u32 = 0x0009_00bb;
pub const FSCTL_CREATE_USN_JOURNAL: u32 = 0x0009_00e7;

pub const USN_DATA_OVERWRITE: u32 = 0x0000_0001;
pub const USN_DATA_EXTEND: u32 = 0x0000_0002;
pub const USN_DATA_TRUNCATION: u32 = 0x0000_0004;
pub const USN_FILE_CREATE: u32 = 0x0000_0100;
pub const USN_FILE_DELETE: u32 = 0x0000_0200;
pub const USN_RENAME_OLD_NAME: u32 = 0x0000_1000;
pub const USN_RENAME_NEW_NAME: u32 = 0x0000_2000;
pub const USN_HARD_LINK_CHANGE: u32 = 0x0001_0000;
pub const USN_REPARSE_CHANGE: u32 = 0x0010_0000;

pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// USN_JOURNAL_DATA_V0.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct UsnJournalData {
    pub id: u64,
    pub first_usn: i64,
    pub next_usn: i64,
    pub lowest_valid_usn: i64,
    pub max_usn: i64,
    pub maximum_size: u64,
    pub allocation_delta: u64,
}

/// READ_USN_JOURNAL_DATA_V0.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct ReadUsnJournalData {
    pub start_usn: i64,
    pub reason_mask: u32,
    pub return_only_on_close: u32,
    pub timeout: u64,
    pub bytes_to_wait_for: u64,
    pub usn_journal_id: u64,
}

/// One change journal record.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UsnRecord {
    /// MFT record numbers.
    pub reference: u32,
    pub parent: u32,
    pub reason: u32,
    pub attrs: u32,
    pub name: String,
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

/// Parses the records FSCTL_READ_USN_JOURNAL returns after its first 8 bytes. Version 2
/// and 3 records are understood; others are skipped.
pub fn parse_usn_records(b: &[u8]) -> Vec<UsnRecord> {
    let mut out = Vec::new();
    let mut off = 0usize;
    while off + 8 <= b.len() {
        let length = u32_at(b, off) as usize;
        if length < 8 || off + length > b.len() {
            break;
        }
        let rec = &b[off..off + length];
        off += length;
        let mut r = UsnRecord::default();
        let (name_len, name_off);
        match u16_at(rec, 4) {
            2 => {
                if rec.len() < 60 {
                    continue;
                }
                r.reference = (u64_at(rec, 8) & 0xFFFF_FFFF_FFFF) as u32;
                r.parent = (u64_at(rec, 16) & 0xFFFF_FFFF_FFFF) as u32;
                r.reason = u32_at(rec, 40);
                r.attrs = u32_at(rec, 52);
                name_len = u16_at(rec, 56) as usize;
                name_off = u16_at(rec, 58) as usize;
            }
            3 => {
                if rec.len() < 76 {
                    continue;
                }
                r.reference = (u64_at(rec, 8) & 0xFFFF_FFFF_FFFF) as u32;
                r.parent = (u64_at(rec, 24) & 0xFFFF_FFFF_FFFF) as u32;
                r.reason = u32_at(rec, 56);
                r.attrs = u32_at(rec, 68);
                name_len = u16_at(rec, 72) as usize;
                name_off = u16_at(rec, 74) as usize;
            }
            _ => continue,
        }
        if name_off + name_len > rec.len() || name_len % 2 != 0 {
            continue;
        }
        r.name = ntfs::decode_utf16_le_name(&rec[name_off..name_off + name_len]);
        out.push(r);
    }
    out
}

/// Makes the changes that journal records describe and reports whether anything changed.
/// `need` collects the slots whose size, or whether they are links (true), has to be read
/// from the drive.
pub fn apply_usn_records(idx: &Index, records: &[UsnRecord], need: &mut HashMap<i64, bool>) -> bool {
    let mut changed = false;
    idx.update(|u| {
        for r in records {
            let slot = i64::from(r.reference);
            if !(16..=(1 << 31) - 2).contains(&slot) {
                continue; // NTFS's own files
            }
            if r.reason & USN_FILE_DELETE != 0 {
                u.remove(slot);
                need.remove(&slot);
                changed = true;
                continue;
            }
            let entry = u.entry(slot);
            let ok = entry.is_some();
            let (mut size, dir) = entry.map(|(_, _, s, d)| (s, d)).unwrap_or((0, false));
            let named = r.reason & (USN_FILE_CREATE | USN_RENAME_NEW_NAME) != 0;
            if ok && !named {
                if !need.contains_key(&slot)
                    && !dir
                    && r.reason & (USN_DATA_OVERWRITE | USN_DATA_EXTEND | USN_DATA_TRUNCATION) != 0
                {
                    need.insert(slot, false);
                }
                if r.reason & USN_REPARSE_CHANGE != 0 {
                    need.insert(slot, true);
                }
                continue;
            }
            if r.reason & USN_RENAME_OLD_NAME != 0 && !named {
                continue; // the record with the new name follows
            }
            if ok && r.reason & USN_HARD_LINK_CHANGE != 0 && r.reason & USN_RENAME_NEW_NAME == 0 {
                continue; // another name for a file that is listed already
            }
            let parent = i64::from(r.parent);
            if !matches!(u.entry(parent), Some((_, _, _, true))) {
                u.remove(slot); // moved somewhere the index does not cover
                need.remove(&slot);
                changed = true;
                continue;
            }
            let dir = r.attrs & FILE_ATTRIBUTE_DIRECTORY != 0;
            if !ok || dir {
                size = 0;
            }
            u.set(slot, &r.name, parent, size, dir);
            changed = true;
            let reparse = r.attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0;
            if !dir || reparse {
                let was = need.get(&slot).copied().unwrap_or(false);
                need.insert(slot, was || reparse);
            }
        }
    });
    changed
}

/// Makes a live index of a drive from its master file table, with each entry in the slot of
/// its record number. System files, links, orphans and anything not beneath the root are
/// left out.
pub fn mft_to_index(m: &ntfs::Index, root: &str) -> Index {
    const UNKNOWN: u8 = 0;
    const INSIDE: u8 = 1;
    const OUTSIDE: u8 = 2;
    let entries = &m.entries;
    let n = entries.len();
    let mut state = vec![UNKNOWN; n];
    let root_record = ntfs::ROOT_RECORD as usize;
    if root_record < n {
        state[root_record] = INSIDE;
    }
    let mut chain: Vec<u32> = Vec::new();
    // Whether directory record r is in a folder that leads to the root.
    let mut within = |mut r: u32| -> bool {
        chain.clear();
        while (r as usize) < n && state[r as usize] == UNKNOWN {
            let e = &entries[r as usize];
            let want = ntfs::USED | ntfs::DIR | ntfs::NAMED;
            if r < 16 || e.flags & want != want || e.flags & ntfs::LINK != 0 || chain.len() > 4096 {
                break;
            }
            chain.push(r);
            let p = e.parent;
            if p as usize >= n || entries[p as usize].seq != e.parent_seq || p == r {
                r = n as u32;
                break;
            }
            r = p;
        }
        let result = (r as usize) < n && state[r as usize] == INSIDE;
        let mark = if result { INSIDE } else { OUTSIDE };
        for &c in chain.iter() {
            state[c as usize] = mark;
        }
        result
    };
    // First pass: resolve directory reachability into `state` and compute total active name bytes.
    let mut total_bytes = root.len();
    for (r, e) in entries.iter().enumerate() {
        let want = ntfs::USED | ntfs::NAMED;
        if r < 16 || e.flags & want != want || e.flags & ntfs::LINK != 0 {
            continue;
        }
        let p = e.parent;
        if p as usize >= n || entries[p as usize].seq != e.parent_seq {
            continue;
        }
        let dir = e.flags & ntfs::DIR != 0;
        if (dir && !within(r as u32)) || (!dir && !within(p)) {
            continue;
        }
        total_bytes = total_bytes.saturating_add(e.name_len as usize);
    }
    let x = Index::new_live();
    x.update(|u| {
        u.grow(n);
        u.reserve_names(total_bytes);
        u.set(i64::from(ntfs::ROOT_RECORD), root, -1, 0, true);
        for (r, e) in entries.iter().enumerate() {
            let want = ntfs::USED | ntfs::NAMED;
            if r < 16 || e.flags & want != want || e.flags & ntfs::LINK != 0 {
                continue;
            }
            let p = e.parent;
            if p as usize >= n || entries[p as usize].seq != e.parent_seq {
                continue;
            }
            let dir = e.flags & ntfs::DIR != 0;
            let ok = if dir { state[r] == INSIDE } else { state[p as usize] == INSIDE };
            if !ok {
                continue;
            }
            u.set(r as i64, m.name(r), i64::from(p), e.size, dir);
        }
    });
    x
}

/// The path of a folder from its trail of names, the first being the drive's root, as Go's
/// `filepath.Join` makes it.
pub fn join_drive_path(names: &[String]) -> String {
    let mut cap = 0usize;
    let mut has_any = false;
    let mut ends_with_sep = false;
    for n in names.iter().filter(|n| !n.is_empty()) {
        if has_any && !ends_with_sep {
            cap += 1;
        }
        cap += n.len();
        ends_with_sep = n.ends_with('\\');
        has_any = true;
    }
    let mut out = String::with_capacity(cap);
    for n in names.iter().filter(|n| !n.is_empty()) {
        if !out.is_empty() && !out.ends_with('\\') {
            out.push('\\');
        }
        out.push_str(n);
    }
    out
}
