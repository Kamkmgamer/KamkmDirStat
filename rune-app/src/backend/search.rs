//! Finds entries of a scan or a drive by name and type. Port of `internal/search`
//! (`search.go`, `fuzzy.go`, `index_io.go`).
//!
//! Names are matched fuzzily, as fzf does: the letters of the query must appear in order,
//! and matches that are consecutive or start words rank first. An [`Index`] stores every
//! entry in a few flat arrays, about 23 bytes plus the name each, instead of a tree of
//! nodes, and is searched on every core. It can be saved to and read back from a file in
//! Go's `KDSIDX2` format ([`Index::save`], [`read_index`]).
//!
//! The JSON shapes of [`Query`], [`Hit`], [`QueryResult`] and [`TypeStat`] match the Go app.
//!
//! The older [`search_tree`] API over an in-memory [`ScanTree`] is kept for the current UI;
//! it now uses the same matcher and filters.

// The UI moves to this API in a later round; until then parts of it are only used by tests.
#![allow(dead_code)]

pub mod fuzzy;
mod index_io;

#[allow(unused_imports)]
pub use fuzzy::{Token, go_lower, match_positions, parse_tokens};
#[allow(unused_imports)]
pub use index_io::{INDEX_DAMAGED, read_index};
#[allow(unused_imports)]
pub(crate) use index_io::read_index_buffered;
pub(crate) use index_io::{
    put_uvarint, put_varint, uvarint as index_uvarint, varint as index_varint,
};

use crate::backend::tree::ScanTree;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Mutex, RwLock};

// ---------------------------------------------------------------------------------------
// Kinds and extensions

/// A broad file type, decided by the extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Kind {
    #[default]
    Other = 0,
    Image = 1,
    Video = 2,
    Audio = 3,
    Document = 4,
    Archive = 5,
}

const KIND_NAMES: [&str; 6] = ["other", "images", "videos", "audio", "documents", "archives"];

impl Kind {
    /// The name used in queries and type lists: "other", "images", "videos", "audio",
    /// "documents" or "archives".
    pub fn name(self) -> &'static str {
        KIND_NAMES[self as usize]
    }

}

impl std::fmt::Display for Kind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

#[inline]
fn kind_of_lower_ascii(e: &[u8]) -> Kind {
    // .ts is left out of videos: on most computers it is TypeScript.
    match e.len() {
        2 => match e {
            b"md" => Kind::Document,
            b"7z" | b"gz" | b"xz" => Kind::Archive,
            _ => Kind::Other,
        },
        3 => match e {
            b"jpg" | b"jpe" | b"png" | b"gif" | b"bmp" | b"tif" | b"svg" | b"ico" | b"psd"
            | b"jxl" | b"raw" | b"cr2" | b"cr3" | b"nef" | b"arw" | b"dng" | b"orf" | b"rw2"
            | b"raf" => Kind::Image,
            b"mp4" | b"m4v" | b"mkv" | b"mov" | b"avi" | b"wmv" | b"flv" | b"mpg" | b"mts"
            | b"3gp" | b"vob" | b"ogv" => Kind::Video,
            b"mp3" | b"wav" | b"aac" | b"m4a" | b"ogg" | b"oga" | b"wma" | b"aif" | b"mid"
            | b"ape" => Kind::Audio,
            b"pdf" | b"doc" | b"odt" | b"rtf" | b"txt" | b"xls" | b"ods" | b"csv" | b"ppt"
            | b"odp" | b"key" | b"tex" => Kind::Document,
            b"zip" | b"rar" | b"tar" | b"tgz" | b"bz2" | b"zst" | b"lz4" | b"iso" | b"dmg"
            | b"cab" => Kind::Archive,
            _ => Kind::Other,
        },
        4 => match e {
            b"jpeg" | b"jfif" | b"webp" | b"tiff" | b"heic" | b"heif" | b"avif" => Kind::Image,
            b"webm" | b"mpeg" | b"m2ts" | b"divx" => Kind::Video,
            b"flac" | b"opus" | b"aiff" | b"alac" | b"midi" => Kind::Audio,
            b"docx" | b"docm" | b"xlsx" | b"xlsm" | b"pptx" | b"epub" | b"mobi" | b"azw3" => {
                Kind::Document
            }
            b"lzma" => Kind::Archive,
            _ => Kind::Other,
        },
        5 => match e {
            b"pages" => Kind::Document,
            _ => Kind::Other,
        },
        7 => match e {
            b"numbers" => Kind::Document,
            _ => Kind::Other,
        },
        _ => Kind::Other,
    }
}

/// The extension of `name` without the dot, as the window's treemap colours it: a name
/// that starts with a dot or whose extension is longer than 11 characters has none.
pub fn ext_bytes(name: &[u8]) -> &[u8] {
    match name.iter().rposition(|&c| c == b'.') {
        Some(i) if i > 0 && name.len() - i <= 12 => &name[i + 1..],
        _ => b"",
    }
}

/// `name`'s extension in lower case, without the dot.
pub fn ext(name: &str) -> String {
    go_lower(&String::from_utf8_lossy(ext_bytes(name.as_bytes())))
}

/// The broad type of a file name.
pub fn kind_of(name: &[u8]) -> Kind {
    let e = ext_bytes(name);
    if e.is_empty() || e.len() > 11 {
        return Kind::Other;
    }
    if e.is_ascii() {
        if !matches!(e.len(), 2 | 3 | 4 | 5 | 7) {
            return Kind::Other;
        }
        let mut buf = [0u8; 12];
        let l = &mut buf[..e.len()];
        for (dst, &src) in l.iter_mut().zip(e) {
            *dst = src.to_ascii_lowercase();
        }
        return kind_of_lower_ascii(l);
    }
    let Ok(s) = std::str::from_utf8(e) else {
        return Kind::Other;
    };
    kind_of_lower_ascii(go_lower(s).as_bytes())
}

// ---------------------------------------------------------------------------------------
// The index

// Flags in IndexData::info.
const INFO_DIR: u8 = 1 << 0;
const INFO_WIDE: u8 = 1 << 1; // the name has bytes outside ASCII
const INFO_GONE: u8 = 1 << 2; // a removed entry or an unused slot
const KIND_SHIFT: u8 = 4;

// Bit-sliced prefilter layout: 48 bitmaps (6 bytes per entry total).
// 0..26 = 'a'..='z', 26..36 = '0'..='9', 36 = '.', 37 = '-', 38 = '_', 39 = ' ',
// 40 = non-ASCII name, 41 = active dir, 42 = active file, 43..48 = Kind 1..=5.
const NUM_SLICES: usize = 48;
const SLICE_DOT: usize = 36;
const SLICE_WIDE: usize = 40;
const SLICE_DIR: usize = 41;
const SLICE_FILE: usize = 42;
const SLICE_KIND_BASE: usize = 43; // Kind::Image (1) -> 43 .. Kind::Archive (5) -> 47
const BIT_INDEX_THRESHOLD: usize = 1024;

const CHAR_SLICE: [u8; 256] = {
    let mut t = [255u8; 256];
    let mut c = b'a';
    while c <= b'z' {
        t[c as usize] = c - b'a';
        t[(c - b'a' + b'A') as usize] = c - b'a';
        c += 1;
    }
    let mut d = b'0';
    while d <= b'9' {
        t[d as usize] = 26 + (d - b'0');
        d += 1;
    }
    t[b'.' as usize] = 36;
    t[b'-' as usize] = 37;
    t[b'_' as usize] = 38;
    t[b' ' as usize] = 39;
    t
};

/// Bit-sliced character, type, and kind prefilter over `IndexData`.
///
/// Only active entries (`parent >= 0 && info & INFO_GONE == 0`) have bits set, so ANDing
/// the rarest required slices skips >95-99% of entries at 64 entries per CPU word without
/// touching `names`, `start`, `nlen`, `parent`, or `info`.
#[derive(Debug)]
pub(crate) struct BitIndex {
    words: usize,
    slices: Vec<Vec<u64>>,
    counts: [u32; NUM_SLICES],
}

impl BitIndex {
    fn entry_slice_mask(name: &[u8], info: u8, lowered_buf: &mut Vec<u8>) -> u64 {
        let mut m = 0u64;
        if info & INFO_DIR != 0 {
            m |= 1u64 << SLICE_DIR;
        } else {
            m |= 1u64 << SLICE_FILE;
            let k = (info >> KIND_SHIFT) as usize;
            if (1..=5).contains(&k) {
                m |= 1u64 << (SLICE_KIND_BASE + k - 1);
            }
        }
        for &b in name {
            let s = CHAR_SLICE[b as usize];
            if s < 40 {
                m |= 1u64 << s;
            }
        }
        if info & INFO_WIDE != 0 {
            m |= 1u64 << SLICE_WIDE;
            // Include ASCII bytes produced by Unicode simple lower-casing (e.g. 'İ' -> 'i')
            // so wide queries never miss an entry.
            lowered_buf.clear();
            fuzzy::append_lower(lowered_buf, name);
            for &b in lowered_buf.iter() {
                let s = CHAR_SLICE[b as usize];
                if s < 40 {
                    m |= 1u64 << s;
                }
            }
        }
        m
    }

    fn build(x: &IndexData) -> Self {
        let n = x.info.len();
        let words = n.div_ceil(64);
        if words == 0 {
            return Self {
                words: 0,
                slices: vec![Vec::new(); NUM_SLICES],
                counts: [0u32; NUM_SLICES],
            };
        }
        let workers = if words < 512 { 1 } else { rayon::current_num_threads().max(1) };
        let chunk_words = words.div_ceil(workers).max(1);

        // Pre-allocate each bitmap once and split into disjoint mutable word ranges so
        // Rayon workers fill `slices` directly in-place (no 2x peak RAM or copy pass).
        let mut slices = vec![vec![0u64; words]; NUM_SLICES];
        let counts = if workers == 1 {
            let mut local_slices: Vec<&mut [u64]> =
                slices.iter_mut().map(Vec::as_mut_slice).collect();
            Self::build_range_into(x, 0, &mut local_slices)
        } else {
            let mut tails: Vec<&mut [u64]> = slices.iter_mut().map(Vec::as_mut_slice).collect();
            let mut chunks: Vec<(usize, Vec<&mut [u64]>)> = Vec::with_capacity(workers);
            for w in 0..workers {
                let start = (w * chunk_words).min(words);
                let end = (start + chunk_words).min(words);
                let len = end - start;
                if len == 0 {
                    break;
                }
                let mut worker_slices: Vec<&mut [u64]> = Vec::with_capacity(NUM_SLICES);
                for t in &mut tails {
                    let rest = std::mem::take(t);
                    let (head, tail) = rest.split_at_mut(len);
                    *t = tail;
                    worker_slices.push(head);
                }
                chunks.push((start, worker_slices));
            }
            let part_counts: Vec<[u32; NUM_SLICES]> = chunks
                .into_par_iter()
                .map(|(w_start, mut local_slices)| {
                    Self::build_range_into(x, w_start, &mut local_slices)
                })
                .collect();
            let mut total = [0u32; NUM_SLICES];
            for local in part_counts {
                for s in 0..NUM_SLICES {
                    total[s] = total[s].saturating_add(local[s]);
                }
            }
            total
        };
        Self { words, slices, counts }
    }

    fn build_range_into(
        x: &IndexData,
        w_start: usize,
        local_slices: &mut [&mut [u64]],
    ) -> [u32; NUM_SLICES] {
        let len = local_slices[0].len();
        let w_end = w_start + len;
        let mut counts = [0u32; NUM_SLICES];
        let mut lowered = Vec::new();
        let n = x.info.len();
        for (wi, w) in (w_start..w_end).enumerate() {
            let mut word = [0u64; NUM_SLICES];
            let base = w << 6;
            let limit = (n - base).min(64);
            for bit in 0..limit {
                let i = base + bit;
                let info = x.info[i];
                if x.parent[i] < 0 || info & INFO_GONE != 0 {
                    continue;
                }
                let bit_mask = 1u64 << bit;
                let mut sm = Self::entry_slice_mask(x.name(i), info, &mut lowered);
                while sm != 0 {
                    let s = sm.trailing_zeros() as usize;
                    sm &= sm - 1;
                    word[s] |= bit_mask;
                }
            }
            for s in 0..NUM_SLICES {
                let v = word[s];
                if v != 0 {
                    local_slices[s][wi] = v;
                    counts[s] = counts[s].saturating_add(v.count_ones());
                }
            }
        }
        counts
    }

    fn grow(&mut self, n: usize) {
        let new_words = n.div_ceil(64);
        if new_words > self.words {
            for s in &mut self.slices {
                s.resize(new_words, 0);
            }
            self.words = new_words;
        }
    }

    fn set_entry(&mut self, i: usize, name: &[u8], info: u8) {
        let w = i >> 6;
        let bit_mask = 1u64 << (i & 63);
        let mut lowered = Vec::new();
        let mut sm = Self::entry_slice_mask(name, info, &mut lowered);
        while sm != 0 {
            let s = sm.trailing_zeros() as usize;
            sm &= sm - 1;
            let slot = &mut self.slices[s][w];
            if *slot & bit_mask == 0 {
                *slot |= bit_mask;
                self.counts[s] = self.counts[s].saturating_add(1);
            }
        }
    }

    fn clear_entry(&mut self, i: usize, name: &[u8], info: u8) {
        let w = i >> 6;
        if w >= self.words {
            return;
        }
        let bit_mask = 1u64 << (i & 63);
        let mut lowered = Vec::new();
        let mut sm = Self::entry_slice_mask(name, info, &mut lowered);
        while sm != 0 {
            let s = sm.trailing_zeros() as usize;
            sm &= sm - 1;
            let slot = &mut self.slices[s][w];
            if *slot & bit_mask != 0 {
                *slot &= !bit_mask;
                self.counts[s] = self.counts[s].saturating_sub(1);
            }
        }
    }
}

/// The longest name kept, in bytes. File systems allow at most 255 characters.
const MAX_NAME: usize = (1 << 16) - 1;
const MAX_NAME_BYTES: usize = (1 << 32) - 1;

/// Totals of the files with one extension.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TypeStat {
    pub ext: String,
    pub kind: String,
    pub files: u64,
    pub size: i64,
}

#[derive(Debug, Default)]
pub(crate) struct IndexData {
    pub(crate) names: Vec<u8>,
    /// entry i's name is names[start[i]..start[i]+nlen[i]]
    pub(crate) start: Vec<u32>,
    pub(crate) nlen: Vec<u16>,
    /// folder id holding the entry, -1 for the root
    pub(crate) parent: Vec<i32>,
    /// folder id for folders, -1 for files; empty for a live index
    pub(crate) id: Vec<i32>,
    pub(crate) size: Vec<i64>,
    pub(crate) info: Vec<u8>,
    /// folder id -> entry, -1 if unknown; empty for a live index
    pub(crate) folder: Vec<i32>,
    /// entries not removed, for a live index
    pub(crate) used: usize,
    /// bytes of names no longer referred to
    pub(crate) unused: usize,
    /// Lazily constructed bit-sliced prefilter (not serialized).
    pub(crate) bits: Option<BitIndex>,
    /// Incremented on live structural mutations so read-side BitIndex builds detect races.
    pub(crate) revision: u64,
}

impl PartialEq for IndexData {
    fn eq(&self, other: &Self) -> bool {
        self.names == other.names
            && self.start == other.start
            && self.nlen == other.nlen
            && self.parent == other.parent
            && self.id == other.id
            && self.size == other.size
            && self.info == other.info
            && self.folder == other.folder
            && self.used == other.used
            && self.unused == other.unused
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LiveTypeEntry {
    pub(crate) kind: &'static str,
    pub(crate) files: i64,
    pub(crate) size: i64,
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct TypesState {
    pub(crate) types: Vec<TypeStat>,
    /// a live index recounts its types when they are next asked for
    pub(crate) stale: bool,
    /// Incremental extension totals for live indexes once initialized.
    pub(crate) live_counts: Option<HashMap<String, LiveTypeEntry>>,
    pub(crate) sorted_dirty: bool,
}

/// Every entry of a scan. Folders are known by the scan's folder ids, and each entry
/// records the id of the folder holding it.
///
/// An index made with [`Index::new_live`] instead addresses entries by slot numbers its
/// owner picks, such as the records of an NTFS master file table, and a folder's id is its
/// slot. Its entries can be changed (with [`Index::update`]) while it is searched.
#[derive(Debug)]
pub struct Index {
    pub(crate) data: RwLock<IndexData>,
    pub(crate) types: Mutex<TypesState>,
    pub(crate) types_tracked: AtomicBool,
    pub(crate) live: bool,
}

fn name_info(name: &[u8], dir: bool) -> u8 {
    let mut info = 0;
    if !name.is_ascii() {
        info |= INFO_WIDE;
    }
    if dir {
        info | INFO_DIR
    } else {
        info | (kind_of(name) as u8) << KIND_SHIFT
    }
}

/// Makes an [`Index`]. Add each entry once; the order does not matter.
pub struct Builder {
    x: IndexData,
    types: TypeCounter,
}

impl Builder {
    /// Starts an index. `entries` and `name_bytes` are hints for the totals.
    pub fn new(entries: usize, name_bytes: usize) -> Builder {
        Builder {
            x: IndexData {
                names: Vec::with_capacity(name_bytes),
                start: Vec::with_capacity(entries),
                nlen: Vec::with_capacity(entries),
                parent: Vec::with_capacity(entries),
                id: Vec::with_capacity(entries),
                size: Vec::with_capacity(entries),
                info: Vec::with_capacity(entries),
                ..Default::default()
            },
            types: TypeCounter::default(),
        }
    }

    /// Pre-reserves the folder lookup table for `folders` folder ids.
    pub(crate) fn reserve_folders(&mut self, folders: usize) {
        self.x.folder.reserve(folders);
    }

    /// Records one entry. `parent` is the id of the folder holding it, or -1 for the root.
    /// For a folder, `id` is its own folder id.
    pub fn add(&mut self, name: &str, parent: i64, size: i64, dir: bool, id: usize) {
        let x = &mut self.x;
        let nb = name.as_bytes();
        if nb.len() > MAX_NAME || x.names.len() + nb.len() > MAX_NAME_BYTES {
            return; // over 4 GB of names; the rest cannot be searched
        }
        let entry = x.start.len() as i32;
        x.start.push(x.names.len() as u32);
        x.nlen.push(nb.len() as u16);
        x.names.extend_from_slice(nb);
        x.parent.push(parent as i32);
        x.size.push(size);
        let mut info = if !nb.is_ascii() { INFO_WIDE } else { 0 };
        if dir {
            info |= INFO_DIR;
            x.info.push(info);
            x.id.push(id as i32);
            if x.folder.len() <= id {
                x.folder.resize(id + 1, -1);
            }
            x.folder[id] = entry;
        } else {
            let k = self.types.add(nb, size);
            info |= (k as u8) << KIND_SHIFT;
            x.info.push(info);
            x.id.push(-1);
        }
    }

    /// Returns the index.
    pub fn finish(self) -> Index {
        Index {
            data: RwLock::new(self.x),
            types: Mutex::new(TypesState {
                types: self.types.list(),
                stale: false,
                live_counts: None,
                sorted_dirty: false,
            }),
            types_tracked: AtomicBool::new(false),
            live: false,
        }
    }
}

/// Totals files by extension. Extensions differing only in case are one type.
#[derive(Default)]
struct TypeCounter {
    by_ext: HashMap<Vec<u8>, usize>,
    stats: Vec<TypeStat>,
    kinds: Vec<Kind>,
}

impl TypeCounter {
    fn add(&mut self, name: &[u8], size: i64) -> Kind {
        let e = ext_bytes(name);
        let at = match self.by_ext.get(e) {
            Some(&at) => at,
            None => {
                let lower = if e.is_ascii() {
                    let mut buf = [0u8; 12];
                    let l = &mut buf[..e.len()];
                    for (dst, &src) in l.iter_mut().zip(e) {
                        *dst = src.to_ascii_lowercase();
                    }
                    std::str::from_utf8(l).unwrap_or("").to_string()
                } else {
                    go_lower(&String::from_utf8_lossy(e))
                };
                let at = match self.by_ext.get(lower.as_bytes()) {
                    Some(&at) => at,
                    None => {
                        let k = kind_of_lower_ascii(lower.as_bytes());
                        self.stats.push(TypeStat {
                            ext: lower.clone(),
                            kind: k.name().to_string(),
                            files: 0,
                            size: 0,
                        });
                        self.kinds.push(k);
                        let at = self.stats.len() - 1;
                        self.by_ext.insert(lower.into_bytes(), at);
                        at
                    }
                };
                self.by_ext.insert(e.to_vec(), at);
                at
            }
        };
        let t = &mut self.stats[at];
        t.files += 1;
        t.size += size;
        self.kinds[at]
    }

    fn list(self) -> Vec<TypeStat> {
        let mut out = self.stats;
        sort_types(&mut out);
        out
    }
}

fn sort_types(t: &mut [TypeStat]) {
    t.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.ext.cmp(&b.ext)));
}

impl IndexData {
    #[inline]
    pub(crate) fn name(&self, i: usize) -> &[u8] {
        let s = self.start[i] as usize;
        &self.names[s..s + self.nlen[i] as usize]
    }

    /// The entry of folder id, or -1.
    fn entry_of(&self, id: i64, live: bool) -> i64 {
        if id < 0 {
            return -1;
        }
        let id = id as usize;
        if live {
            if id < self.info.len() && self.info[id] & (INFO_DIR | INFO_GONE) == INFO_DIR {
                return id as i64;
            }
            return -1;
        }
        self.folder.get(id).map_or(-1, |&e| e as i64)
    }

    /// The names of the folders from the root down to folder id, and whether they reach
    /// up to the root; in a live index a folder may have been removed while entries inside
    /// it are still to be.
    fn trail(&self, mut id: i64, live: bool) -> (Vec<String>, bool) {
        let mut names = Vec::new();
        let limit = self.info.len();
        loop {
            if id == -1 {
                names.reverse();
                return (names, true);
            }
            let e = self.entry_of(id, live);
            if e < 0 || names.len() > limit {
                names.reverse();
                return (names, false);
            }
            names.push(String::from_utf8_lossy(self.name(e as usize)).into_owned());
            id = self.parent[e as usize] as i64;
        }
    }
}

impl Index {
    /// An empty index whose entries are addressed by slot numbers.
    pub fn new_live() -> Index {
        Index {
            data: RwLock::new(IndexData::default()),
            types: Mutex::new(TypesState::default()),
            types_tracked: AtomicBool::new(false),
            live: true,
        }
    }

    /// Whether the index was made with [`Index::new_live`].
    pub fn is_live(&self) -> bool {
        self.live
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, IndexData> {
        self.data.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, IndexData> {
        self.data.write().unwrap_or_else(|e| e.into_inner())
    }

    /// The number of entries, or for a live index the number of slots in use.
    pub fn len(&self) -> usize {
        let x = self.read();
        if self.live { x.used } else { x.start.len() }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The names of the folders from the root down to folder id.
    pub fn trail(&self, id: i64) -> Vec<String> {
        self.read().trail(id, self.live).0
    }

    /// The extensions of the indexed files, largest total first; `limit` 0 means all.
    pub fn types(&self, limit: usize) -> Vec<TypeStat> {
        {
            let mut t = self.types.lock().unwrap_or_else(|e| e.into_inner());
            if !t.stale {
                if t.sorted_dirty {
                    if let Some(counts) = t.live_counts.as_mut() {
                        counts.retain(|_, v| v.files > 0);
                        let mut out: Vec<TypeStat> = counts
                            .iter()
                            .map(|(ext, v)| TypeStat {
                                ext: ext.clone(),
                                kind: v.kind.to_string(),
                                files: v.files as u64,
                                size: v.size,
                            })
                            .collect();
                        sort_types(&mut out);
                        t.types = out;
                    }
                    t.sorted_dirty = false;
                }
                let limit = if limit == 0 || limit > t.types.len() { t.types.len() } else { limit };
                return t.types[..limit].to_vec();
            }
        }
        // Cold path: lock `data` before `types` to keep a strict global lock hierarchy.
        let x = self.read();
        let mut t = self.types.lock().unwrap_or_else(|e| e.into_inner());
        if t.stale {
            let mut c = TypeCounter::default();
            for (i, &info) in x.info.iter().enumerate() {
                if info & (INFO_DIR | INFO_GONE) == 0 {
                    c.add(x.name(i), x.size[i]);
                }
            }
            let list = c.list();
            if self.live {
                let mut live_counts = HashMap::with_capacity(list.len());
                for ts in &list {
                    let kind = KIND_NAMES
                        .iter()
                        .copied()
                        .find(|&k| k == ts.kind)
                        .unwrap_or("other");
                    live_counts.insert(
                        ts.ext.clone(),
                        LiveTypeEntry {
                            kind,
                            files: ts.files as i64,
                            size: ts.size,
                        },
                    );
                }
                t.live_counts = Some(live_counts);
                self.types_tracked.store(true, AtomicOrdering::Release);
            }
            t.types = list;
            t.stale = false;
            t.sorted_dirty = false;
        }
        drop(x);
        let limit = if limit == 0 || limit > t.types.len() { t.types.len() } else { limit };
        t.types[..limit].to_vec()
    }

    /// Runs `f` with the index locked against searches. The index must be live.
    pub fn update<R>(&self, f: impl FnOnce(&mut Updater<'_>) -> R) -> R {
        assert!(self.live, "search: update on an index that is not live");
        let mut x = self.write();
        let track = self.types_tracked.load(AtomicOrdering::Acquire);
        let mut deltas = if track { Some(Vec::new()) } else { None };
        let mut any_file_change = false;
        let r = {
            let mut updater = Updater {
                x: &mut x,
                deltas: deltas.as_mut(),
                any_file_change: &mut any_file_change,
            };
            f(&mut updater)
        };
        x.compact();
        if track {
            if let Some(deltas) = deltas.filter(|d| !d.is_empty()) {
                let mut t = self.types.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(counts) = t.live_counts.as_mut() {
                    for d in deltas {
                        match counts.get_mut(&d.ext) {
                            Some(e) => {
                                e.files += d.files;
                                e.size += d.size;
                            }
                            None if d.files != 0 || d.size != 0 => {
                                counts.insert(
                                    d.ext,
                                    LiveTypeEntry {
                                        kind: d.kind,
                                        files: d.files,
                                        size: d.size,
                                    },
                                );
                            }
                            None => {}
                        }
                    }
                    t.sorted_dirty = true;
                } else {
                    t.stale = true;
                }
            }
        } else if any_file_change {
            self.types.lock().unwrap_or_else(|e| e.into_inner()).stale = true;
        }
        r
    }

    /// Runs `f` with the index locked against changes, to read entries.
    pub fn view<R>(&self, f: impl FnOnce(&IndexView<'_>) -> R) -> R {
        let x = self.read();
        f(&IndexView { x: &x, live: self.live })
    }
}

/// Read access to an index's entries by slot, from [`Index::view`].
pub struct IndexView<'a> {
    x: &'a IndexData,
    live: bool,
}

impl IndexView<'_> {
    /// What `slot` holds: name, parent slot, size and whether it is a folder.
    pub fn entry(&self, slot: i64) -> Option<(String, i64, i64, bool)> {
        entry_at(self.x, slot)
    }
    /// The names from the root down to `slot` itself, and whether they reach the root.
    pub fn path(&self, slot: i64) -> (Vec<String>, bool) {
        path_at(self.x, slot, self.live)
    }
    /// The number of slots, used or not.
    pub fn slots(&self) -> usize {
        self.x.info.len()
    }
}

fn entry_at(x: &IndexData, slot: i64) -> Option<(String, i64, i64, bool)> {
    if slot < 0 || slot as usize >= x.info.len() || x.info[slot as usize] & INFO_GONE != 0 {
        return None;
    }
    let s = slot as usize;
    Some((
        String::from_utf8_lossy(x.name(s)).into_owned(),
        x.parent[s] as i64,
        x.size[s],
        x.info[s] & INFO_DIR != 0,
    ))
}

fn path_at(x: &IndexData, slot: i64, live: bool) -> (Vec<String>, bool) {
    if slot < 0 || slot as usize >= x.info.len() || x.info[slot as usize] & INFO_GONE != 0 {
        return (Vec::new(), false);
    }
    let s = slot as usize;
    let (mut names, ok) = x.trail(x.parent[s] as i64, live);
    names.push(String::from_utf8_lossy(x.name(s)).into_owned());
    (names, ok)
}

struct TypeDelta {
    ext: String,
    kind: &'static str,
    files: i64,
    size: i64,
}

fn ext_and_kind(name: &[u8], info: u8) -> (String, &'static str) {
    let e = ext_bytes(name);
    let ext = if e.is_ascii() {
        let mut buf = [0u8; 12];
        let l = &mut buf[..e.len()];
        l.copy_from_slice(e);
        l.make_ascii_lowercase();
        std::str::from_utf8(l).unwrap_or("").to_string()
    } else {
        go_lower(&String::from_utf8_lossy(e))
    };
    let kind_idx = ((info >> KIND_SHIFT) as usize).min(KIND_NAMES.len() - 1);
    (ext, KIND_NAMES[kind_idx])
}

/// Changes a live index, from [`Index::update`], which holds the index's lock.
pub struct Updater<'a> {
    x: &'a mut IndexData,
    deltas: Option<&'a mut Vec<TypeDelta>>,
    any_file_change: &'a mut bool,
}

impl Updater<'_> {
    fn record_type_delta(&mut self, name: &[u8], info: u8, files: i64, size: i64) {
        *self.any_file_change = true;
        if let Some(deltas) = self.deltas.as_deref_mut() {
            let (ext, kind) = ext_and_kind(name, info);
            deltas.push(TypeDelta { ext, kind, files, size });
        }
    }

    /// Reserves capacity in the name buffer for at least `additional` more bytes.
    pub fn reserve_names(&mut self, additional: usize) {
        let target = additional.min(MAX_NAME_BYTES.saturating_sub(self.x.names.len()));
        self.x.names.reserve(target);
    }

    /// Makes room for slots below `n`.
    pub fn grow(&mut self, n: usize) {
        let x = &mut *self.x;
        if n <= x.info.len() {
            return;
        }
        x.revision = x.revision.wrapping_add(1);
        x.start.resize(n, 0);
        x.nlen.resize(n, 0);
        x.parent.resize(n, -1);
        x.size.resize(n, 0);
        x.info.resize(n, INFO_GONE);
        if let Some(bits) = x.bits.as_mut() {
            bits.grow(n);
        }
    }

    /// Puts an entry in `slot`, replacing what was there. `parent` is the slot of the
    /// folder holding it, or -1 for the root.
    pub fn set(&mut self, slot: i64, name: &str, parent: i64, size: i64, dir: bool) {
        let nb = name.as_bytes();
        if slot < 0 || slot > (1 << 31) - 2 || nb.len() > MAX_NAME {
            return;
        }
        let s = slot as usize;
        if s >= self.x.info.len() {
            let len = self.x.info.len();
            self.grow((s + 1).max(len + len / 4));
        }
        let new_info = name_info(nb, dir);
        let old_info = self.x.info[s];
        let old_parent = self.x.parent[s];
        let old_size = self.x.size[s];
        let was_gone = old_info & INFO_GONE != 0;
        let was_active = !was_gone && old_parent >= 0;
        let was_file = old_info & (INFO_DIR | INFO_GONE) == 0;

        if was_gone {
            self.x.used += 1;
        } else {
            let same_name = self.x.name(s) == nb;
            if same_name {
                if was_file && !dir {
                    let diff = size - old_size;
                    if diff != 0 {
                        self.record_type_delta(nb, new_info, 0, diff);
                    }
                } else {
                    if was_file {
                        self.record_type_delta(nb, old_info, -1, -old_size);
                    }
                    if !dir {
                        self.record_type_delta(nb, new_info, 1, size);
                    }
                }
                let x = &mut *self.x;
                let new_active = parent >= 0;
                if was_active != new_active || old_info != new_info {
                    x.revision = x.revision.wrapping_add(1);
                    if let Some(bits) = x.bits.as_mut() {
                        if was_active {
                            bits.clear_entry(s, nb, old_info);
                        }
                        if new_active {
                            bits.set_entry(s, nb, new_info);
                        }
                    }
                }
                x.parent[s] = parent as i32;
                x.size[s] = size;
                x.info[s] = new_info;
                return;
            }
            if was_file {
                let (ext, kind) = ext_and_kind(self.x.name(s), old_info);
                *self.any_file_change = true;
                if let Some(deltas) = self.deltas.as_deref_mut() {
                    deltas.push(TypeDelta { ext, kind, files: -1, size: -old_size });
                }
            }
            if was_active {
                let x = &mut *self.x;
                if let Some(mut bits) = x.bits.take() {
                    bits.clear_entry(s, x.name(s), old_info);
                    x.bits = Some(bits);
                }
            }
            self.x.unused += self.x.nlen[s] as usize;
        }
        let x = &mut *self.x;
        x.revision = x.revision.wrapping_add(1);
        if x.names.len() + nb.len() > MAX_NAME_BYTES {
            x.info[s] = INFO_GONE;
            x.start[s] = 0;
            x.nlen[s] = 0;
            x.used -= 1;
            return;
        }
        x.start[s] = x.names.len() as u32;
        x.nlen[s] = nb.len() as u16;
        x.names.extend_from_slice(nb);
        x.parent[s] = parent as i32;
        x.size[s] = size;
        x.info[s] = new_info;
        if parent >= 0 {
            if let Some(bits) = x.bits.as_mut() {
                bits.set_entry(s, nb, new_info);
            }
        }
        if !dir {
            self.record_type_delta(nb, new_info, 1, size);
        }
    }

    /// Changes the size of the entry in `slot`.
    pub fn set_size(&mut self, slot: i64, size: i64) {
        if slot >= 0 && (slot as usize) < self.x.info.len() {
            let s = slot as usize;
            let info = self.x.info[s];
            if info & INFO_GONE == 0 {
                let old_size = self.x.size[s];
                if old_size != size {
                    self.x.size[s] = size;
                    if info & INFO_DIR == 0 {
                        let (ext, kind) = ext_and_kind(self.x.name(s), info);
                        *self.any_file_change = true;
                        if let Some(deltas) = self.deltas.as_deref_mut() {
                            deltas.push(TypeDelta { ext, kind, files: 0, size: size - old_size });
                        }
                    }
                }
            }
        }
    }

    /// Empties `slot`.
    pub fn remove(&mut self, slot: i64) {
        if slot < 0 || slot as usize >= self.x.info.len() {
            return;
        }
        let s = slot as usize;
        let old_info = self.x.info[s];
        if old_info & INFO_GONE != 0 {
            return;
        }
        let old_size = self.x.size[s];
        let was_active = self.x.parent[s] >= 0;
        if old_info & INFO_DIR == 0 {
            let (ext, kind) = ext_and_kind(self.x.name(s), old_info);
            *self.any_file_change = true;
            if let Some(deltas) = self.deltas.as_deref_mut() {
                deltas.push(TypeDelta { ext, kind, files: -1, size: -old_size });
            }
        }
        let x = &mut *self.x;
        x.revision = x.revision.wrapping_add(1);
        if was_active {
            if let Some(mut bits) = x.bits.take() {
                bits.clear_entry(s, x.name(s), old_info);
                x.bits = Some(bits);
            }
        }
        x.unused += x.nlen[s] as usize;
        x.start[s] = 0;
        x.nlen[s] = 0;
        x.parent[s] = -1;
        x.size[s] = 0;
        x.info[s] = INFO_GONE;
        x.used -= 1;
    }

    /// What `slot` holds: name, parent slot, size and whether it is a folder.
    pub fn entry(&self, slot: i64) -> Option<(String, i64, i64, bool)> {
        entry_at(self.x, slot)
    }

    /// The names from the root down to `slot` itself, and whether they reach the root.
    pub fn path(&self, slot: i64) -> (Vec<String>, bool) {
        path_at(self.x, slot, true)
    }

    /// The number of slots, used or not.
    pub fn slots(&self) -> usize {
        self.x.info.len()
    }
}

impl IndexData {
    /// Drops names no longer referred to once they take more room than the rest.
    fn compact(&mut self) {
        if self.unused < 1 << 20 || self.unused < self.names.len() / 2 {
            return;
        }
        let mut names =
            Vec::with_capacity(self.names.len() - self.unused + self.names.len() / 8);
        for i in 0..self.info.len() {
            if self.info[i] & INFO_GONE == 0 {
                let s = self.start[i] as usize;
                self.start[i] = names.len() as u32;
                names.extend_from_slice(&self.names[s..s + self.nlen[i] as usize]);
            }
        }
        self.names = names;
        self.unused = 0;
    }
}

// ---------------------------------------------------------------------------------------
// Queries

fn is_false(b: &bool) -> bool {
    !*b
}
fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}
fn null_as_empty_vec<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(d)?.unwrap_or_default())
}

/// A search. `text` is matched against names; `kind` is "", "all", "files", "folders" or a
/// kind name such as "videos"; `exts` limits files to those extensions. Results come best
/// match first, or largest first when `sort` is "size" or there is no text.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Query {
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(default, deserialize_with = "null_as_empty_vec", skip_serializing_if = "Vec::is_empty")]
    pub exts: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sort: String,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub limit: usize,
    /// Also return the largest file types.
    #[serde(default, skip_serializing_if = "is_false")]
    pub types: bool,
    /// For the app: "" for the scan, "drives" for every drive.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub scope: String,
}

/// One result. `path` is the folder holding it. `matched` lists the matched characters of
/// `name`, counted in Unicode code points. `id` is the folder id for folders, 0 for files;
/// `parent` is the id of the folder holding it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Hit {
    pub name: String,
    pub path: String,
    pub size: i64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub dir: bool,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub id: usize,
    pub parent: usize,
    #[serde(rename = "match", default, deserialize_with = "null_as_empty_vec", skip_serializing_if = "Vec::is_empty")]
    pub matched: Vec<usize>,
}

/// The best `limit` hits, with the count and total size of every match.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct QueryResult {
    #[serde(default, deserialize_with = "null_as_empty_vec")]
    pub hits: Vec<Hit>,
    pub total: usize,
    #[serde(rename = "totalSize")]
    pub total_size: i64,
    /// "match" or "size".
    pub sort: String,
    /// An empty query lists only files.
    #[serde(default, skip_serializing_if = "is_false")]
    pub files: bool,
    #[serde(default, deserialize_with = "null_as_empty_vec", skip_serializing_if = "Vec::is_empty")]
    pub types: Vec<TypeStat>,
}

pub const DEFAULT_LIMIT: usize = 1000;
pub const MAX_LIMIT: usize = 5000;
/// How many extensions a query with `types` returns.
pub const TYPE_LIMIT: usize = 200;

/// The error a cancelled search returns.
pub const CANCELLED: &str = "The search was stopped.";

/// The kind filters the window offers, with their query names.
pub const KIND_FILTERS: [(&str, &str); 7] = [
    ("All", "all"),
    ("Folders", "folders"),
    ("Images", "images"),
    ("Videos", "videos"),
    ("Audio", "audio"),
    ("Documents", "documents"),
    ("Archives", "archives"),
];

struct Filter {
    dirs: bool,
    files: bool,
    kind: i32, // -1 for any, -2 for an unknown kind
    exts: Vec<Vec<u8>>,
}

impl Filter {
    fn new(q: &Query, has_text: bool) -> Filter {
        let mut f = Filter { dirs: true, files: true, kind: -1, exts: Vec::new() };
        match q.kind.as_str() {
            "" | "all" => {
                if !has_text {
                    f.dirs = false; // with nothing typed, list the largest files
                }
            }
            "files" => f.dirs = false,
            "folders" => f.files = false,
            other => {
                f.dirs = false;
                f.kind = -2; // an unknown kind matches nothing
                for (k, n) in KIND_NAMES.iter().enumerate() {
                    if *n == other && k != Kind::Other as usize {
                        f.kind = k as i32;
                    }
                }
            }
        }
        for e in &q.exts {
            let e = e.trim();
            let e = e.strip_prefix('.').unwrap_or(e);
            let e = go_lower(e);
            if !e.is_empty() {
                f.exts.push(e.into_bytes());
            }
        }
        if !f.exts.is_empty() {
            f.dirs = false;
        }
        f
    }

    #[inline]
    fn accept(&self, info: u8, name: &[u8]) -> bool {
        if info & INFO_DIR != 0 {
            return self.dirs;
        }
        if !self.files {
            return false;
        }
        if self.kind != -1 && (info >> KIND_SHIFT) as i32 != self.kind {
            return false;
        }
        if self.exts.is_empty() {
            return true;
        }
        let e = match name.iter().rposition(|&c| c == b'.') {
            Some(i) if i > 0 && name.len() - i <= 12 => &name[i + 1..],
            _ => return false,
        };
        self.exts
            .iter()
            .any(|want| want.len() == e.len() && e.iter().zip(want).all(|(&c, &w)| c.to_ascii_lowercase() == w))
    }
}

#[derive(Debug, Clone, Copy)]
struct Candidate {
    source: i32,
    entry: i32,
    score: i32,
    name_len: i32,
    size: i64,
}

/// Whether `a` ranks ahead of `b`.
#[inline]
fn before(a: &Candidate, b: &Candidate, by_size: bool) -> bool {
    if !by_size {
        if a.score != b.score {
            return a.score > b.score;
        }
        if a.name_len != b.name_len {
            return a.name_len < b.name_len;
        }
    }
    if a.size != b.size {
        return a.size > b.size;
    }
    if a.source != b.source {
        return a.source < b.source;
    }
    a.entry < b.entry
}

fn rank(a: &Candidate, b: &Candidate, by_size: bool) -> Ordering {
    if before(a, b, by_size) {
        Ordering::Less
    } else if before(b, a, by_size) {
        Ordering::Greater
    } else {
        Ordering::Equal
    }
}

/// Keeps the best candidates in a heap whose first element ranks last.
struct Top {
    items: Vec<Candidate>,
    limit: usize,
    by_size: bool,
}

impl Top {
    #[inline]
    fn worse(&self, i: usize, j: usize) -> bool {
        before(&self.items[j], &self.items[i], self.by_size)
    }

    #[inline]
    fn push(&mut self, c: Candidate) {
        if self.items.len() < self.limit {
            self.items.push(c);
            let mut i = self.items.len() - 1;
            while i > 0 {
                let p = (i - 1) / 2;
                if !self.worse(i, p) {
                    break;
                }
                self.items.swap(i, p);
                i = p;
            }
            return;
        }
        if !before(&c, &self.items[0], self.by_size) {
            return;
        }
        self.items[0] = c;
        let n = self.items.len();
        let mut i = 0;
        loop {
            let (l, r) = (2 * i + 1, 2 * i + 2);
            let mut m = i;
            if l < n && self.worse(l, m) {
                m = l;
            }
            if r < n && self.worse(r, m) {
                m = r;
            }
            if m == i {
                break;
            }
            self.items.swap(i, m);
            i = m;
        }
    }
}

/// One index of a search over several, such as one per drive. `join` turns a folder's
/// trail of names into the path shown for each hit.
pub struct Source<'a> {
    pub index: &'a Index,
    pub join: &'a dyn Fn(&[String]) -> String,
}

struct Plan {
    toks: Vec<Token>,
    f: Filter,
    limit: usize,
    by_size: bool,
    wide: bool,
}

impl Index {
    /// Runs `q`. `join` turns a folder's trail of names into the path shown for each hit.
    /// Setting `cancel` stops the search, which then returns [`CANCELLED`].
    pub fn search(
        &self,
        q: &Query,
        cancel: Option<&AtomicBool>,
        join: &dyn Fn(&[String]) -> String,
    ) -> Result<QueryResult, String> {
        search_all(q, &[Source { index: self, join }], cancel)
    }
}

/// Runs `q` over several indexes and merges the results.
pub fn search_all(
    q: &Query,
    sources: &[Source<'_>],
    cancel: Option<&AtomicBool>,
) -> Result<QueryResult, String> {
    let toks = parse_tokens(&q.text);
    let limit = if q.limit == 0 { DEFAULT_LIMIT } else { q.limit }.min(MAX_LIMIT);
    let by_size = q.sort == "size" || toks.is_empty();
    let f = Filter::new(q, !toks.is_empty());
    let wide = toks.iter().any(|t| t.wide);
    let p = Plan { toks, f, limit, by_size, wide };
    let mut res = QueryResult {
        sort: if by_size { "size" } else { "match" }.to_string(),
        files: p.toks.is_empty() && (q.kind.is_empty() || q.kind == "all") && p.f.exts.is_empty(),
        ..Default::default()
    };
    let mut all: Vec<(Candidate, Hit)> = Vec::new();
    for (s, src) in sources.iter().enumerate() {
        let (cands, hits, total, size) = src.index.collect(&p, s as i32, src.join, cancel)?;
        res.total += total;
        res.total_size += size;
        all.extend(cands.into_iter().zip(hits));
    }
    all.sort_by(|a, b| rank(&a.0, &b.0, p.by_size));
    all.truncate(p.limit);
    res.hits = all.into_iter().map(|(_, h)| h).collect();
    if q.types {
        res.types = if sources.len() == 1 {
            sources[0].index.types(TYPE_LIMIT)
        } else {
            merge_types(sources)
        };
    }
    Ok(res)
}

fn merge_types(sources: &[Source<'_>]) -> Vec<TypeStat> {
    let mut by_ext: HashMap<String, TypeStat> = HashMap::new();
    for s in sources {
        for t in s.index.types(0) {
            match by_ext.get_mut(&t.ext) {
                Some(m) => {
                    m.files += t.files;
                    m.size += t.size;
                }
                None => {
                    by_ext.insert(t.ext.clone(), t);
                }
            }
        }
    }
    let mut out: Vec<TypeStat> = by_ext.into_values().collect();
    sort_types(&mut out);
    out.truncate(TYPE_LIMIT);
    out
}

#[derive(Default)]
struct Part {
    items: Vec<Candidate>,
    total: usize,
    size: i64,
}

impl Index {
    /// Finds the best matches in one index and makes their hits while the index is
    /// locked, so a live index cannot change between the two.
    fn collect(
        &self,
        p: &Plan,
        source: i32,
        join: &dyn Fn(&[String]) -> String,
        cancel: Option<&AtomicBool>,
    ) -> Result<(Vec<Candidate>, Vec<Hit>, usize, i64), String> {
        let cancelled = || cancel.is_some_and(|c| c.load(AtomicOrdering::Relaxed));
        if cancelled() {
            return Err(CANCELLED.to_string());
        }
        if p.f.kind == -2 || (!p.f.dirs && !p.f.files) {
            return Ok((Vec::new(), Vec::new(), 0, 0));
        }
        // Only build/use BitIndex when the query filters names, extensions, or selective kinds.
        // Pure size / all / files / folders queries scan info/parent/size directly in parallel
        // without paying the BitIndex build cost or memory.
        let use_bits = !p.toks.is_empty() || !p.f.exts.is_empty() || (1..=5).contains(&p.f.kind);
        // Build the bit-sliced prefilter under the read lock so concurrent searches are never
        // blocked, then briefly take the write lock to install it if no live mutation raced.
        let x = {
            let x = self.read();
            if use_bits && x.bits.is_none() && x.info.len() >= BIT_INDEX_THRESHOLD {
                let snap_rev = x.revision;
                let bi = BitIndex::build(&x);
                drop(x);
                {
                    let mut xw = self.write();
                    if xw.bits.is_none() && xw.info.len() >= BIT_INDEX_THRESHOLD {
                        if xw.revision == snap_rev {
                            xw.bits = Some(bi);
                        } else {
                            xw.bits = Some(BitIndex::build(&xw));
                        }
                    }
                }
                self.read()
            } else {
                x
            }
        };
        if cancelled() {
            return Err(CANCELLED.to_string());
        }
        let n = x.info.len();

        let parts: Vec<Part> = if !use_bits {
            let want_mask = if p.f.dirs != p.f.files { INFO_DIR | INFO_GONE } else { INFO_GONE };
            let want_val = if p.f.dirs && !p.f.files { INFO_DIR } else { 0 };
            let workers = if n < (1 << 14) { 1 } else { rayon::current_num_threads().max(1) };
            let chunk = n.div_ceil(workers).max(1);
            let scan_direct = |w_idx: usize| -> Part {
                let start = (w_idx * chunk).min(n);
                let end = (start + chunk).min(n);
                let mut top = Top { items: Vec::new(), limit: p.limit, by_size: true };
                let mut part = Part::default();
                for i in start..end {
                    if (i - start) & ((1 << 14) - 1) == 0 && cancelled() {
                        break;
                    }
                    if (x.info[i] & want_mask) != want_val || x.parent[i] < 0 {
                        continue;
                    }
                    let size = x.size[i];
                    part.total += 1;
                    part.size += size;
                    if top.items.len() < p.limit || size >= top.items[0].size {
                        top.push(Candidate {
                            source,
                            entry: i as i32,
                            score: 0,
                            name_len: 0,
                            size,
                        });
                    }
                }
                part.items = top.items;
                part
            };
            if workers == 1 {
                vec![scan_direct(0)]
            } else {
                (0..workers).into_par_iter().map(scan_direct).collect()
            }
        } else if let Some(bits) = x.bits.as_ref() {
            // Collect required bit-slices and order rarest-first so ANDing zeroes out >95%
            // of 64-entry words immediately.
            let mut req_mask = 0u64;
            if p.f.dirs && !p.f.files {
                req_mask |= 1u64 << SLICE_DIR;
            } else if p.f.files && !p.f.dirs {
                if (1..=5).contains(&p.f.kind) {
                    req_mask |= 1u64 << (SLICE_KIND_BASE + (p.f.kind as usize) - 1);
                } else {
                    req_mask |= 1u64 << SLICE_FILE;
                }
            }
            if !p.f.exts.is_empty() {
                req_mask |= 1u64 << SLICE_DOT;
                // Any ASCII character common to every requested extension must appear in the name.
                let mut common = !0u64;
                for ext in &p.f.exts {
                    let mut em = 0u64;
                    for &b in ext {
                        let s = CHAR_SLICE[b as usize];
                        if s < 40 {
                            em |= 1u64 << s;
                        }
                    }
                    common &= em;
                }
                req_mask |= common;
            }
            for t in &p.toks {
                if t.wide {
                    req_mask |= 1u64 << SLICE_WIDE;
                }
                for &b in &t.b {
                    let s = CHAR_SLICE[b as usize];
                    if s < 40 {
                        req_mask |= 1u64 << s;
                    }
                }
            }
            let mut req: Vec<usize> = Vec::with_capacity(16);
            let mut m = req_mask;
            while m != 0 {
                let s = m.trailing_zeros() as usize;
                m &= m - 1;
                if bits.counts[s] == 0 {
                    return Ok((Vec::new(), Vec::new(), 0, 0));
                }
                req.push(s);
            }
            req.sort_unstable_by_key(|&s| bits.counts[s]);

            let words = bits.words;
            let workers = if words < 512 { 1 } else { rayon::current_num_threads().max(1) };
            let chunk = words.div_ceil(workers).max(1);
            let slices: Vec<&[u64]> = req.iter().map(|&s| bits.slices[s].as_slice()).collect();
            let dir_slice = bits.slices[SLICE_DIR].as_slice();
            let file_slice = bits.slices[SLICE_FILE].as_slice();
            let pure_size_scan = p.toks.is_empty() && p.f.exts.is_empty() && slices.len() == 1;

            let scan_bits = |w_idx: usize| -> Part {
                let mut top = Top { items: Vec::new(), limit: p.limit, by_size: p.by_size };
                let mut part = Part::default();
                let mut lowered: Vec<u8> = Vec::new();
                let w_start = w_idx * chunk;
                let w_end = words.min(w_start + chunk);
                if pure_size_scan {
                    let s0 = slices[0];
                    for w in w_start..w_end {
                        if w & 255 == 0 && cancelled() {
                            break;
                        }
                        let mut mask = s0[w];
                        let base = w << 6;
                        while mask != 0 {
                            let tz = mask.trailing_zeros() as usize;
                            mask &= mask - 1;
                            let i = base + tz;
                            let size = x.size[i];
                            part.total += 1;
                            part.size += size;
                            if top.items.len() < p.limit || size >= top.items[0].size {
                                top.push(Candidate {
                                    source,
                                    entry: i as i32,
                                    score: 0,
                                    name_len: 0,
                                    size,
                                });
                            }
                        }
                    }
                } else {
                    for w in w_start..w_end {
                        if w & 255 == 0 && cancelled() {
                            break;
                        }
                        let mut mask = if let Some((&s0, rest)) = slices.split_first() {
                            let mut mm = s0[w];
                            if mm == 0 {
                                continue;
                            }
                            for &sk in rest {
                                mm &= sk[w];
                                if mm == 0 {
                                    break;
                                }
                            }
                            mm
                        } else {
                            dir_slice[w] | file_slice[w]
                        };
                        if mask == 0 {
                            continue;
                        }
                        let base = w << 6;
                        while mask != 0 {
                            let tz = mask.trailing_zeros() as usize;
                            mask &= mask - 1;
                            let i = base + tz;
                            let info = x.info[i];
                            let name = x.name(i);
                            if !p.f.accept(info, name) {
                                continue;
                            }
                            let mut score = 0;
                            if !p.toks.is_empty() {
                                let s: &[u8] = if p.wide && info & INFO_WIDE != 0 {
                                    lowered.clear();
                                    fuzzy::append_lower(&mut lowered, name);
                                    &lowered
                                } else {
                                    name
                                };
                                match fuzzy::match_all(name, s, &p.toks, None) {
                                    Some(sc) => score = sc,
                                    None => continue,
                                }
                            }
                            part.total += 1;
                            part.size += x.size[i];
                            top.push(Candidate {
                                source,
                                entry: i as i32,
                                score,
                                name_len: name.len() as i32,
                                size: x.size[i],
                            });
                        }
                    }
                }
                part.items = top.items;
                part
            };
            if workers == 1 {
                vec![scan_bits(0)]
            } else {
                (0..workers).into_par_iter().map(scan_bits).collect()
            }
        } else {
            let mut top = Top { items: Vec::new(), limit: p.limit, by_size: p.by_size };
            let mut part = Part::default();
            let mut lowered: Vec<u8> = Vec::new();
            for i in 0..n {
                if i & ((1 << 14) - 1) == 0 && cancelled() {
                    break;
                }
                let info = x.info[i];
                if x.parent[i] < 0 || info & INFO_GONE != 0 {
                    continue; // the root itself, or an empty slot
                }
                let name = x.name(i);
                if !p.f.accept(info, name) {
                    continue;
                }
                let mut score = 0;
                if !p.toks.is_empty() {
                    let s: &[u8] = if p.wide && info & INFO_WIDE != 0 {
                        lowered.clear();
                        fuzzy::append_lower(&mut lowered, name);
                        &lowered
                    } else {
                        name
                    };
                    match fuzzy::match_all(name, s, &p.toks, None) {
                        Some(sc) => score = sc,
                        None => continue,
                    }
                }
                part.total += 1;
                part.size += x.size[i];
                top.push(Candidate {
                    source,
                    entry: i as i32,
                    score,
                    name_len: name.len() as i32,
                    size: x.size[i],
                });
            }
            part.items = top.items;
            vec![part]
        };
        if cancelled() {
            return Err(CANCELLED.to_string());
        }
        let mut total = 0;
        let mut size = 0i64;
        let mut all = Vec::new();
        for pt in parts {
            total += pt.total;
            size += pt.size;
            all.extend(pt.items);
        }
        all.sort_by(|a, b| rank(a, b, p.by_size));
        all.truncate(p.limit);
        let mut hits = Vec::with_capacity(all.len());
        let mut paths: HashMap<i32, String> = HashMap::new();
        for c in &all {
            let i = c.entry as usize;
            let name = x.name(i);
            let parent = x.parent[i];
            let mut h = Hit {
                name: String::from_utf8_lossy(name).into_owned(),
                size: x.size[i],
                parent: parent.max(0) as usize,
                ..Default::default()
            };
            if x.info[i] & INFO_DIR != 0 {
                h.dir = true;
                h.id = if self.live { i } else { x.id[i].max(0) as usize };
            }
            h.path = paths
                .entry(parent)
                .or_insert_with(|| join(&x.trail(parent as i64, self.live).0))
                .clone();
            if !p.toks.is_empty() {
                h.matched = match_positions(name, &p.toks);
            }
            hits.push(h);
        }
        Ok((all, hits, total, size))
    }
}

// ---------------------------------------------------------------------------------------
// The older API over an in-memory ScanTree, kept for the current UI.

/// The kind filter of [`search_tree`]. Maps to [`Query::kind`] with [`SearchKind::query_name`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchKind {
    #[default]
    All,
    Folders,
    Images,
    Videos,
    Audio,
    Documents,
    Archives,
}

impl SearchKind {
    /// The name of this filter in a [`Query`].
    pub fn query_name(self) -> &'static str {
        match self {
            SearchKind::All => "all",
            SearchKind::Folders => "folders",
            SearchKind::Images => "images",
            SearchKind::Videos => "videos",
            SearchKind::Audio => "audio",
            SearchKind::Documents => "documents",
            SearchKind::Archives => "archives",
        }
    }
}

/// The order of [`search_tree`] results. Maps to [`Query::sort`] ("" or "size").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchSort {
    #[default]
    BestMatch,
    Largest,
}

/// One result of [`search_tree`]; ids are [`ScanTree`] node ids.
#[derive(Debug, Clone)]
pub struct SearchHit {
    pub id: usize,
    pub parent_id: usize,
    pub name: String,
    pub full_path: String,
    pub size: u64,
    pub is_dir: bool,
    pub score: i32,
}

/// The result of [`search_tree`].
#[derive(Debug, Clone, Default)]
pub struct SearchResult {
    pub hits: Vec<SearchHit>,
    pub total_matched: usize,
    pub top_extensions: Vec<(String, u64)>,
}

/// Searches an in-memory [`ScanTree`] with the same matcher, filters and ranking as an
/// [`Index`]. `ext_filter` may hold several extensions separated by spaces or commas.
/// `limit` 0 means [`DEFAULT_LIMIT`]; it is capped at [`MAX_LIMIT`].
pub fn search_tree(
    tree: &ScanTree,
    query: &str,
    kind: SearchKind,
    ext_filter: &str,
    sort: SearchSort,
    limit: usize,
) -> SearchResult {
    let q = Query {
        text: query.to_string(),
        kind: kind.query_name().to_string(),
        exts: ext_filter
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        sort: if sort == SearchSort::Largest { "size".into() } else { String::new() },
        limit,
        ..Default::default()
    };
    let toks = parse_tokens(&q.text);
    let limit = if q.limit == 0 { DEFAULT_LIMIT } else { q.limit }.min(MAX_LIMIT);
    let by_size = q.sort == "size" || toks.is_empty();
    let f = Filter::new(&q, !toks.is_empty());
    let wide = toks.iter().any(|t| t.wide);
    let root = tree.root;

    let chunk_size = 1 << 14;
    let num_chunks = tree.len().div_ceil(chunk_size);
    let parts: Vec<Part> = (0..num_chunks)
        .into_par_iter()
        .map(|ci| {
            let start = ci * chunk_size;
            let end = (start + chunk_size).min(tree.len());
            let mut top = Top { items: Vec::new(), limit, by_size };
            let mut part = Part::default();
            let mut lowered = Vec::new();
            for i in start..end {
                if tree.deleted(i) || i == root {
                    continue;
                }
                let name = tree.name_bytes(i);
                let is_dir = tree.is_dir(i);
                let info = name_info(name, is_dir);
                if !f.accept(info, name) {
                    continue;
                }
                let mut score = 0;
                if !toks.is_empty() {
                    let s: &[u8] = if wide && info & INFO_WIDE != 0 {
                        lowered.clear();
                        fuzzy::append_lower(&mut lowered, name);
                        &lowered
                    } else {
                        name
                    };
                    match fuzzy::match_all(name, s, &toks, None) {
                        Some(sc) => score = sc,
                        None => continue,
                    }
                }
                part.total += 1;
                let size = tree.size(i).min(i64::MAX as u64) as i64;
                part.size += size;
                top.push(Candidate { source: 0, entry: i as i32, score, name_len: name.len() as i32, size });
            }
            part.items = top.items;
            part
        })
        .collect();
    let mut total_matched = 0;
    let mut all = Vec::new();
    for pt in parts {
        total_matched += pt.total;
        all.extend(pt.items);
    }
    all.sort_by(|a, b| rank(a, b, by_size));
    all.truncate(limit);

    let mut ext_totals: HashMap<String, u64> = HashMap::new();
    let hits = all
        .into_iter()
        .map(|c| {
            let id = c.entry as usize;
            let is_dir = tree.is_dir(id);
            let name = tree.name(id);
            let size = tree.size(id);
            if !is_dir {
                let e = ext(name);
                if !e.is_empty() {
                    *ext_totals.entry(e).or_insert(0) += size;
                }
            }
            SearchHit {
                id,
                parent_id: tree.parent(id).unwrap_or(root),
                name: name.to_string(),
                full_path: tree.path_of(id),
                size,
                is_dir,
                score: c.score,
            }
        })
        .collect();
    let mut top_extensions: Vec<(String, u64)> = ext_totals.into_iter().collect();
    top_extensions.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top_extensions.truncate(20);
    SearchResult { hits, total_matched, top_extensions }
}

#[cfg(test)]
mod tests;
