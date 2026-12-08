//! The cache file a finished scan is kept in. Port of `tree_disk.go`.
//!
//! A finished scan of a full disk holds millions of nodes, which costs gigabytes of RAM.
//! Once the scan stops nothing changes any more, so the tree is written to a cache file
//! and dropped from memory. The window reads one folder at a time, so each view reads only
//! the few records it needs; the operating system's file cache keeps recent ones fast.
//!
//! The file holds one record per folder, in folder id order (the same format as Go):
//!
//! ```text
//! parent id + 1 (0 for the root), then the folder's own entry,
//! child count, then each child's entry (already sorted by size, largest first).
//! entry = flags (1 = folder, 2 = incomplete), size (zigzag varint), files (uvarint),
//!         folder id (uvarint, folders only), name (uvarint length + bytes).
//! ```

// The UI moves to this API in a later round; until then parts of it are only used by tests.
#![allow(dead_code)]

use crate::backend::dirview::{self, Crumb, View};
use crate::backend::search::{index_varint as varint, index_uvarint as uvarint, put_uvarint, put_varint};
use crate::backend::tree::ScanTree;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const CACHE_DAMAGED: &str = "The scan cache file is damaged.";
pub const FOLDER_GONE: &str = "That folder is not in the scan results.";
pub const ITEM_GONE: &str = "That item is not in the scan results.";

static SEQ: AtomicU64 = AtomicU64::new(0);

/// Where the operating system keeps per-user caches, as Go's `os.UserCacheDir`:
/// `%LocalAppData%` on Windows, `~/Library/Caches` on macOS, `$XDG_CACHE_HOME` or
/// `~/.cache` elsewhere.
pub fn user_cache_dir() -> Option<PathBuf> {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if cfg!(windows) {
        env("LOCALAPPDATA")
    } else if cfg!(target_os = "macos") {
        env("HOME").map(|h| h.join("Library").join("Caches"))
    } else {
        match env("XDG_CACHE_HOME") {
            Some(d) if d.is_absolute() => Some(d),
            Some(_) => None,
            None => env("HOME").map(|h| h.join(".cache")),
        }
    }
}

/// `<UserCacheDir>/KamkmDirStat/scans` (the temporary folder stands in when there is no
/// cache folder), created if needed, as Go's `diskCacheDir`.
pub fn scan_cache_dir() -> std::io::Result<PathBuf> {
    let base = user_cache_dir().unwrap_or_else(std::env::temp_dir);
    let dir = base.join("KamkmDirStat").join("scans");
    make_private_dir(&dir)?;
    Ok(dir)
}

pub(crate) fn make_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)
}

/// Deletes cache files left behind by an earlier run that did not exit cleanly. Files
/// another running window may still use are recent, so only `.scan` and `.idx` files older
/// than a week go.
pub fn remove_stale_scan_files(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let week = Duration::from_secs(7 * 24 * 3600);
    for e in entries.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !(name.ends_with(".scan") || name.ends_with(".idx")) {
            continue;
        }
        let Ok(meta) = e.metadata() else {
            continue;
        };
        let old = meta
            .modified()
            .ok()
            .and_then(|m| SystemTime::now().duration_since(m).ok())
            .is_some_and(|age| age > week);
        if old && meta.is_file() {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// A new cache file name: `<pid>-<unix nanoseconds>-<sequence>.<ext>`, as Go names them.
pub(crate) fn new_cache_name(ext: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "{}-{}-{}.{ext}",
        std::process::id(),
        nanos,
        SEQ.fetch_add(1, Ordering::Relaxed) + 1
    )
}

/// Creates a new file only this user can read (`O_EXCL`, mode 0600).
pub(crate) fn create_private(path: &Path, read: bool) -> std::io::Result<File> {
    let mut o = OpenOptions::new();
    o.read(read).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

/// Reads exactly `buf.len()` bytes at `off` without moving a shared cursor, so several
/// threads can read views at once.
fn read_exact_at(f: &File, buf: &mut [u8], off: u64) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        f.read_exact_at(buf, off)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let mut done = 0;
        while done < buf.len() {
            let n = f.seek_read(&mut buf[done..], off + done as u64)?;
            if n == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            done += n;
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = f.try_clone()?;
        f.seek(SeekFrom::Start(off))?;
        f.read_exact(buf)
    }
}

/// One entry of a folder record.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct DiskEntry {
    pub name: String,
    pub size: i64,
    pub files: u64,
    pub directory: bool,
    pub incomplete: bool,
    pub id: usize,
}

/// One folder record.
#[derive(Debug, Clone, Default)]
pub(crate) struct DiskDir {
    pub entry: DiskEntry,
    /// -1 for the root
    pub parent: i64,
    pub kids: Vec<DiskEntry>,
}

/// A finished scan in its cache file. Only the offsets of the records stay in memory:
/// 8 bytes per folder.
#[derive(Debug)]
pub(crate) struct DiskTree {
    file: Option<File>,
    pub path: PathBuf,
    /// `offsets[id] .. offsets[id + 1]` is folder id's record
    offsets: Vec<u64>,
    pub size: i64,
    pub files: u64,
}

/// Assigns the store's folder ids to the folders of a scan: the root is 0 and the other
/// folders follow in node order. Files and deleted nodes get `u32::MAX`.
pub fn scan_folder_ids(tree: &ScanTree) -> Vec<u32> {
    let mut ids = vec![u32::MAX; tree.nodes.len()];
    if tree.nodes.is_empty() {
        return ids;
    }
    ids[tree.root] = 0;
    let mut next = 1u32;
    // Walk from the root so unreachable nodes and deleted subtrees are left out, then
    // number the folders in node order.
    let mut reach = vec![false; tree.nodes.len()];
    let mut stack = vec![tree.root];
    while let Some(i) = stack.pop() {
        reach[i] = true;
        for &c in &tree.nodes[i].children {
            let n = &tree.nodes[c];
            if n.is_dir && !n.deleted && !reach[c] {
                stack.push(c);
            }
        }
    }
    for (i, n) in tree.nodes.iter().enumerate() {
        if i != tree.root && reach[i] && n.is_dir {
            ids[i] = next;
            next += 1;
        }
    }
    ids
}

fn put_entry(b: &mut Vec<u8>, name: &str, size: i64, files: u64, dir: bool, incomplete: bool, id: u32) {
    let mut flags = 0u8;
    if dir {
        flags |= 1;
    }
    if incomplete {
        flags |= 2;
    }
    b.push(flags);
    put_varint(b, size);
    put_uvarint(b, files);
    if dir {
        put_uvarint(b, id as u64);
    }
    put_uvarint(b, name.len() as u64);
    b.extend_from_slice(name.as_bytes());
}

pub(crate) fn clamp_size(s: u64) -> i64 {
    s.min(i64::MAX as u64) as i64
}

/// The folder nodes of `tree` in folder id order, from `scan_folder_ids`' result.
pub(crate) fn folders_in_order(ids: &[u32]) -> Vec<usize> {
    let count = ids.iter().filter(|&&v| v != u32::MAX).count();
    let mut order = vec![0usize; count];
    for (node, &id) in ids.iter().enumerate() {
        if id != u32::MAX {
            order[id as usize] = node;
        }
    }
    order
}

/// A folder's live children, largest first then by name (as `ScanTree::finalize` sorts).
pub(crate) fn sorted_kids(tree: &ScanTree, node: usize) -> Vec<usize> {
    let mut kids: Vec<usize> = tree.nodes[node]
        .children
        .iter()
        .copied()
        .filter(|&c| !tree.nodes[c].deleted)
        .collect();
    kids.sort_by(|&a, &b| {
        tree.nodes[b]
            .size
            .cmp(&tree.nodes[a].size)
            .then_with(|| tree.nodes[a].name.cmp(&tree.nodes[b].name))
    });
    kids
}

impl DiskTree {
    /// Writes the folders of `tree` to a new cache file in `dir`. `ids` comes from
    /// [`scan_folder_ids`]. The tree should be finalized.
    pub fn write(tree: &ScanTree, ids: &[u32], dir: &Path) -> std::io::Result<DiskTree> {
        let path = dir.join(new_cache_name("scan"));
        let f = create_private(&path, true)?;
        let order = folders_in_order(ids);
        let root = &tree.nodes[tree.root];
        let mut d = DiskTree {
            file: None,
            path,
            offsets: Vec::with_capacity(order.len() + 1),
            size: clamp_size(root.size),
            files: root.files as u64,
        };
        let res = (|| -> std::io::Result<()> {
            let mut w = BufWriter::with_capacity(1 << 20, &f);
            let mut off = 0u64;
            let mut buf = Vec::new();
            for &node in &order {
                d.offsets.push(off);
                buf.clear();
                let n = &tree.nodes[node];
                let parent = match n.parent {
                    Some(p) if node != tree.root => ids[p] as u64 + 1,
                    _ => 0,
                };
                put_uvarint(&mut buf, parent);
                put_entry(&mut buf, &n.name, clamp_size(n.size), n.files as u64, true, n.incomplete, ids[node]);
                let kids = sorted_kids(tree, node);
                put_uvarint(&mut buf, kids.len() as u64);
                for c in kids {
                    let k = &tree.nodes[c];
                    put_entry(&mut buf, &k.name, clamp_size(k.size), k.files as u64, k.is_dir, k.incomplete, ids[c]);
                }
                w.write_all(&buf)?;
                off += buf.len() as u64;
            }
            d.offsets.push(off);
            w.flush()
        })();
        d.file = Some(f);
        if let Err(e) = res {
            d.close();
            return Err(e);
        }
        Ok(d)
    }

    /// Closes and deletes the cache file.
    pub fn close(&mut self) {
        if let Some(f) = self.file.take() {
            drop(f); // Windows cannot delete a file that is still open
            let _ = fs::remove_file(&self.path);
        }
    }

    /// The number of folders.
    pub fn folders(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    /// Reads folder id's record, with its children when `with_kids`.
    pub fn read(&self, id: usize, with_kids: bool) -> Result<DiskDir, String> {
        let Some(f) = &self.file else {
            return Err(FOLDER_GONE.into());
        };
        if id + 1 >= self.offsets.len() {
            return Err(FOLDER_GONE.into());
        }
        let mut b = vec![0u8; (self.offsets[id + 1] - self.offsets[id]) as usize];
        read_exact_at(f, &mut b, self.offsets[id]).map_err(|e| e.to_string())?;
        let mut r = RecordReader { b: &b };
        let parent = r.uvarint()? as i64 - 1;
        let entry = r.entry()?;
        let mut dd = DiskDir { entry, parent, kids: Vec::new() };
        if with_kids {
            let count = r.uvarint()?;
            if count > r.b.len() as u64 {
                return Err(CACHE_DAMAGED.into());
            }
            dd.kids.reserve(count as usize);
            for _ in 0..count {
                dd.kids.push(r.entry()?);
            }
        }
        Ok(dd)
    }

    /// Folder id, whose record is `n`, and its ancestors, from the scan root down.
    pub fn trail(&self, id: usize, n: &DiskDir) -> Result<Vec<Crumb>, String> {
        let mut trail = vec![Crumb { id, name: n.entry.name.clone() }];
        let mut p = n.parent;
        while p >= 0 {
            if trail.len() > self.offsets.len() {
                return Err(CACHE_DAMAGED.into());
            }
            let pd = self.read(p as usize, false)?;
            trail.push(Crumb { id: p as usize, name: pd.entry.name });
            p = pd.parent;
        }
        trail.reverse();
        Ok(trail)
    }

    /// Folder id and the folders above it, nearest first.
    pub fn ancestors(&self, mut id: i64) -> Vec<usize> {
        let mut ids = Vec::new();
        while id >= 0 && ids.len() <= self.offsets.len() {
            ids.push(id as usize);
            match self.read(id as usize, false) {
                Ok(n) => id = n.parent,
                Err(_) => break,
            }
        }
        ids
    }

    /// The view of folder id, as the scan found it.
    pub fn view(&self, id: usize) -> Result<View, String> {
        let n = self.read(id, true)?;
        let trail = self.trail(id, &n)?;
        let DiskDir { entry, kids, .. } = n;
        dirview::build(&DiskSource(self), trail, &entry, kids)
    }
}

impl Drop for DiskTree {
    fn drop(&mut self) {
        self.close();
    }
}

/// Reads folders from the cache file as a view needs them.
struct DiskSource<'a>(&'a DiskTree);

impl dirview::Source for DiskSource<'_> {
    type Node = DiskEntry;
    fn item<'a>(&'a self, e: &'a DiskEntry) -> dirview::Item<'a> {
        dirview::Item {
            name: &e.name,
            size: e.size,
            files: e.files,
            directory: e.directory,
            id: e.id,
            incomplete: e.incomplete,
        }
    }
    fn children(&self, e: &DiskEntry) -> Result<Vec<DiskEntry>, String> {
        Ok(self.0.read(e.id, true)?.kids)
    }
}

struct RecordReader<'a> {
    b: &'a [u8],
}

impl RecordReader<'_> {
    fn uvarint(&mut self) -> Result<u64, String> {
        let (v, n) = uvarint(self.b).ok_or(CACHE_DAMAGED)?;
        self.b = &self.b[n..];
        Ok(v)
    }

    fn varint(&mut self) -> Result<i64, String> {
        let (v, n) = varint(self.b).ok_or(CACHE_DAMAGED)?;
        self.b = &self.b[n..];
        Ok(v)
    }

    fn entry(&mut self) -> Result<DiskEntry, String> {
        let (&flags, rest) = self.b.split_first().ok_or(CACHE_DAMAGED)?;
        self.b = rest;
        let mut e = DiskEntry { directory: flags & 1 != 0, incomplete: flags & 2 != 0, ..Default::default() };
        e.size = self.varint()?;
        e.files = self.uvarint()?;
        if e.directory {
            e.id = self.uvarint()? as usize;
        }
        let l = self.uvarint()?;
        if (self.b.len() as u64) < l {
            return Err(CACHE_DAMAGED.into());
        }
        let (name, rest) = self.b.split_at(l as usize);
        e.name = String::from_utf8_lossy(name).into_owned();
        self.b = rest;
        Ok(e)
    }
}
