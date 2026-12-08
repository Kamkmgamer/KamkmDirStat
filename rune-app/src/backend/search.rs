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
pub(crate) use index_io::{
    put_uvarint, put_varint, uvarint as index_uvarint, varint as index_varint,
};

use crate::backend::tree::ScanTree;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Mutex, OnceLock, RwLock};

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

fn kinds() -> &'static HashMap<&'static str, Kind> {
    static KINDS: OnceLock<HashMap<&'static str, Kind>> = OnceLock::new();
    KINDS.get_or_init(|| {
        // .ts is left out of videos: on most computers it is TypeScript.
        let lists: [(Kind, &str); 5] = [
            (
                Kind::Image,
                "jpg jpeg jpe jfif png gif bmp webp tif tiff heic heif avif svg ico psd jxl raw cr2 cr3 nef arw dng orf rw2 raf",
            ),
            (
                Kind::Video,
                "mp4 m4v mkv mov avi wmv flv webm mpg mpeg m2ts mts 3gp vob ogv divx",
            ),
            (
                Kind::Audio,
                "mp3 wav flac aac m4a ogg oga opus wma aif aiff alac mid midi ape",
            ),
            (
                Kind::Document,
                "pdf doc docx docm odt rtf txt md xls xlsx xlsm ods csv ppt pptx odp epub mobi azw3 pages numbers key tex",
            ),
            (
                Kind::Archive,
                "zip rar 7z tar gz tgz bz2 xz zst lz4 lzma iso dmg cab",
            ),
        ];
        let mut m = HashMap::new();
        for (k, list) in lists {
            for e in list.split_whitespace() {
                m.insert(e, k);
            }
        }
        m
    })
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
    if e.is_empty() {
        return Kind::Other;
    }
    let Ok(e) = std::str::from_utf8(e) else {
        return Kind::Other;
    };
    if let Some(&k) = kinds().get(e) {
        return k;
    }
    if e.is_ascii() {
        let mut buf = [0u8; 12];
        let l = &mut buf[..e.len()];
        l.copy_from_slice(e.as_bytes());
        l.make_ascii_lowercase();
        return std::str::from_utf8(l)
            .ok()
            .and_then(|l| kinds().get(l).copied())
            .unwrap_or(Kind::Other);
    }
    kinds().get(go_lower(e).as_str()).copied().unwrap_or(Kind::Other)
}

// ---------------------------------------------------------------------------------------
// The index

// Flags in IndexData::info.
const INFO_DIR: u8 = 1 << 0;
const INFO_WIDE: u8 = 1 << 1; // the name has bytes outside ASCII
const INFO_GONE: u8 = 1 << 2; // a removed entry or an unused slot
const KIND_SHIFT: u8 = 4;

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

#[derive(Debug, Default, PartialEq)]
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
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct TypesState {
    pub(crate) types: Vec<TypeStat>,
    /// a live index recounts its types when they are next asked for
    pub(crate) stale: bool,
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
        x.info.push(name_info(nb, dir));
        if dir {
            x.id.push(id as i32);
            if x.folder.len() <= id {
                x.folder.resize(id + 1, -1);
            }
            x.folder[id] = entry;
        } else {
            x.id.push(-1);
            self.types.add(nb, size);
        }
    }

    /// Returns the index.
    pub fn finish(self) -> Index {
        Index {
            data: RwLock::new(self.x),
            types: Mutex::new(TypesState {
                types: self.types.list(),
                stale: false,
            }),
            live: false,
        }
    }
}

/// Totals files by extension. Extensions differing only in case are one type.
#[derive(Default)]
struct TypeCounter {
    by_ext: HashMap<Vec<u8>, usize>,
    stats: Vec<TypeStat>,
}

impl TypeCounter {
    fn add(&mut self, name: &[u8], size: i64) {
        let e = ext_bytes(name);
        let at = match self.by_ext.get(e) {
            Some(&at) => at,
            None => {
                let lower = go_lower(&String::from_utf8_lossy(e));
                let at = match self.by_ext.get(lower.as_bytes()) {
                    Some(&at) => at,
                    None => {
                        self.stats.push(TypeStat {
                            ext: lower.clone(),
                            kind: kind_of(name).name().to_string(),
                            files: 0,
                            size: 0,
                        });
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
        let mut t = self.types.lock().unwrap_or_else(|e| e.into_inner());
        if t.stale {
            let mut c = TypeCounter::default();
            let x = self.read();
            for (i, &info) in x.info.iter().enumerate() {
                if info & (INFO_DIR | INFO_GONE) == 0 {
                    c.add(x.name(i), x.size[i]);
                }
            }
            drop(x);
            t.types = c.list();
            t.stale = false;
        }
        let limit = if limit == 0 || limit > t.types.len() { t.types.len() } else { limit };
        t.types[..limit].to_vec()
    }

    /// Runs `f` with the index locked against searches. The index must be live.
    pub fn update<R>(&self, f: impl FnOnce(&mut Updater<'_>) -> R) -> R {
        assert!(self.live, "search: update on an index that is not live");
        let r = {
            let mut x = self.write();
            let r = f(&mut Updater { x: &mut x });
            x.compact();
            r
        };
        self.types.lock().unwrap_or_else(|e| e.into_inner()).stale = true;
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

/// Changes a live index, from [`Index::update`], which holds the index's lock.
pub struct Updater<'a> {
    x: &'a mut IndexData,
}

impl Updater<'_> {
    /// Makes room for slots below `n`.
    pub fn grow(&mut self, n: usize) {
        let x = &mut *self.x;
        if n <= x.info.len() {
            return;
        }
        x.start.resize(n, 0);
        x.nlen.resize(n, 0);
        x.parent.resize(n, -1);
        x.size.resize(n, 0);
        x.info.resize(n, INFO_GONE);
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
        let x = &mut *self.x;
        if x.info[s] & INFO_GONE != 0 {
            x.used += 1;
        } else {
            if x.name(s) == nb {
                x.parent[s] = parent as i32;
                x.size[s] = size;
                x.info[s] = name_info(nb, dir);
                return;
            }
            x.unused += x.nlen[s] as usize;
        }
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
        x.info[s] = name_info(nb, dir);
    }

    /// Changes the size of the entry in `slot`.
    pub fn set_size(&mut self, slot: i64, size: i64) {
        let x = &mut *self.x;
        if slot >= 0 && (slot as usize) < x.info.len() && x.info[slot as usize] & INFO_GONE == 0 {
            x.size[slot as usize] = size;
        }
    }

    /// Empties `slot`.
    pub fn remove(&mut self, slot: i64) {
        let x = &mut *self.x;
        if slot < 0 || slot as usize >= x.info.len() || x.info[slot as usize] & INFO_GONE != 0 {
            return;
        }
        let s = slot as usize;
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

/// A search. `text` is matched against names; `kind` is "", "all", "files", "folders" or a
/// kind name such as "videos"; `exts` limits files to those extensions. Results come best
/// match first, or largest first when `sort` is "size" or there is no text.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Query {
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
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
    #[serde(rename = "match", default, skip_serializing_if = "Vec::is_empty")]
    pub matched: Vec<usize>,
}

/// The best `limit` hits, with the count and total size of every match.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct QueryResult {
    pub hits: Vec<Hit>,
    pub total: usize,
    #[serde(rename = "totalSize")]
    pub total_size: i64,
    /// "match" or "size".
    pub sort: String,
    /// An empty query lists only files.
    #[serde(default, skip_serializing_if = "is_false")]
    pub files: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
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
        let x = self.read();
        let n = x.info.len();
        let cancelled = || cancel.is_some_and(|c| c.load(AtomicOrdering::Relaxed));
        let workers = if n < 1 << 15 { 1 } else { rayon::current_num_threads().max(1) };
        let chunk = n.div_ceil(workers).max(1);
        let scan = |w: usize| -> Part {
            let mut top = Top { items: Vec::new(), limit: p.limit, by_size: p.by_size };
            let mut part = Part::default();
            let mut lowered: Vec<u8> = Vec::new();
            let end = n.min((w + 1) * chunk);
            for i in w * chunk..end {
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
            part
        };
        let parts: Vec<Part> = if workers == 1 {
            vec![scan(0)]
        } else {
            (0..workers).into_par_iter().map(scan).collect()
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

    let parts: Vec<Part> = tree
        .nodes
        .par_chunks(1 << 14)
        .enumerate()
        .map(|(ci, chunk)| {
            let mut top = Top { items: Vec::new(), limit, by_size };
            let mut part = Part::default();
            let mut lowered = Vec::new();
            for (k, node) in chunk.iter().enumerate() {
                let i = ci * (1 << 14) + k;
                if node.deleted || i == root {
                    continue;
                }
                let name = node.name.as_bytes();
                let info = name_info(name, node.is_dir);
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
                let size = node.size.min(i64::MAX as u64) as i64;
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
            let node = &tree.nodes[c.entry as usize];
            if !node.is_dir {
                let e = ext(&node.name);
                if !e.is_empty() {
                    *ext_totals.entry(e).or_insert(0) += node.size;
                }
            }
            SearchHit {
                id: node.id,
                parent_id: node.parent.unwrap_or(root),
                name: node.name.clone(),
                full_path: tree.path_of(c.entry as usize),
                size: node.size,
                is_dir: node.is_dir,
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
