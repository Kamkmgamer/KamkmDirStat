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
    let len = tree.len();
    let mut ids = vec![u32::MAX; len];
    if len == 0 {
        return ids;
    }
    ids[tree.root] = 0;
    let mut next = 1u32;
    // Walk from the root so unreachable nodes and deleted subtrees are left out, then
    // number the folders in node order.
    let mut reach = vec![false; len];
    let mut stack = vec![tree.root];
    while let Some(i) = stack.pop() {
        reach[i] = true;
        for c in tree.children(i) {
            if tree.is_dir(c) && !tree.deleted(c) && !reach[c] {
                stack.push(c);
            }
        }
    }
    for i in 0..len {
        if i != tree.root && reach[i] && tree.is_dir(i) {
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
    if !tree.has_deleted()
        && let Some(slice) = tree.children_slice(node)
    {
        return slice.iter().map(|&c| c as usize).collect();
    }
    let mut kids: Vec<usize> = tree
        .children(node)
        .filter(|&c| !tree.deleted(c))
        .collect();
    let already_sorted = kids.windows(2).all(|w| {
        let (sa, sb) = (tree.size(w[0]), tree.size(w[1]));
        sa > sb || (sa == sb && tree.name(w[0]) <= tree.name(w[1]))
    });
    if !already_sorted {
        kids.sort_unstable_by(|&a, &b| {
            tree.size(b)
                .cmp(&tree.size(a))
                .then_with(|| tree.name(a).cmp(tree.name(b)))
        });
    }
    kids
}

/// Prefix-capped root folder record used by [`DiskTree::view`].
struct ViewRoot {
    dir: DiskDir,
    total_items: usize,
    remaining_size: i64,
}

impl DiskTree {
    /// Writes the folders of `tree` to a new cache file in `dir`. `ids` comes from
    /// [`scan_folder_ids`]. The tree should be finalized.
    pub fn write(tree: &ScanTree, ids: &[u32], dir: &Path) -> std::io::Result<DiskTree> {
        let order = folders_in_order(ids);
        Self::write_with_order(tree, ids, &order, dir)
    }

    /// Writes the folders of `tree` using a precomputed `order` from [`folders_in_order`].
    pub(crate) fn write_with_order(
        tree: &ScanTree,
        ids: &[u32],
        order: &[usize],
        dir: &Path,
    ) -> std::io::Result<DiskTree> {
        let path = dir.join(new_cache_name("scan"));
        let f = create_private(&path, true)?;
        let mut d = DiskTree {
            file: None,
            path,
            offsets: Vec::with_capacity(order.len() + 1),
            size: clamp_size(tree.size(tree.root)),
            files: tree.files(tree.root) as u64,
        };
        let fast_sorted = tree.is_finalized() && !tree.has_deleted();
        let res = (|| -> std::io::Result<()> {
            let mut w = BufWriter::with_capacity(1 << 20, &f);
            let mut off = 0u64;
            let mut buf = Vec::new();
            let mut scratch_kids: Vec<u32> = Vec::new();
            for &node in order {
                d.offsets.push(off);
                buf.clear();
                let parent = match tree.parent(node) {
                    Some(p) if node != tree.root => ids[p] as u64 + 1,
                    _ => 0,
                };
                put_uvarint(&mut buf, parent);
                put_entry(
                    &mut buf,
                    tree.name(node),
                    clamp_size(tree.size(node)),
                    tree.files(node) as u64,
                    true,
                    tree.incomplete(node),
                    ids[node],
                );
                let kids_slice: &[u32] = if fast_sorted {
                    tree.children_slice(node).unwrap_or(&[])
                } else {
                    scratch_kids.clear();
                    scratch_kids.extend(
                        tree.children(node)
                            .filter(|&c| !tree.deleted(c))
                            .map(|c| c as u32),
                    );
                    let already_sorted = scratch_kids.windows(2).all(|w| {
                        let (a, b) = (w[0] as usize, w[1] as usize);
                        let (sa, sb) = (tree.size(a), tree.size(b));
                        sa > sb || (sa == sb && tree.name(a) <= tree.name(b))
                    });
                    if !already_sorted {
                        scratch_kids.sort_unstable_by(|&a, &b| {
                            let (ai, bi) = (a as usize, b as usize);
                            tree.size(bi)
                                .cmp(&tree.size(ai))
                                .then_with(|| tree.name(ai).cmp(tree.name(bi)))
                        });
                    }
                    &scratch_kids
                };
                let children_sum: i64 = kids_slice
                    .iter()
                    .map(|&c| clamp_size(tree.size(c as usize)))
                    .sum();
                put_uvarint(&mut buf, kids_slice.len() as u64);
                put_varint(&mut buf, children_sum);
                for &c_u32 in kids_slice {
                    let c = c_u32 as usize;
                    put_entry(
                        &mut buf,
                        tree.name(c),
                        clamp_size(tree.size(c)),
                        tree.files(c) as u64,
                        tree.is_dir(c),
                        tree.incomplete(c),
                        ids[c],
                    );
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
        let off = self.offsets[id];
        let total_len = (self.offsets[id + 1] - off) as usize;
        if !with_kids {
            // Fast stack-buffered header read avoids reading megabyte child lists on
            // `trail()`, `ancestors()`, `path()`, `remove_folder()`, and `forget()`.
            const HEADER_STACK: usize = 512;
            let first_len = total_len.min(HEADER_STACK);
            let mut stack = [0u8; HEADER_STACK];
            read_exact_at(f, &mut stack[..first_len], off).map_err(|e| e.to_string())?;
            let mut r = RecordReader { b: &stack[..first_len] };
            let parsed = r.uvarint().and_then(|parent| Ok((parent as i64 - 1, r.entry()?)));
            if let Ok((parent, entry)) = parsed {
                return Ok(DiskDir { entry, parent, kids: Vec::new() });
            }
            if first_len == total_len {
                return Err(CACHE_DAMAGED.into());
            }
        }
        let mut b = vec![0u8; total_len];
        read_exact_at(f, &mut b, off).map_err(|e| e.to_string())?;
        let mut r = RecordReader { b: &b };
        let parent = r.uvarint()? as i64 - 1;
        let entry = r.entry()?;
        let mut dd = DiskDir { entry, parent, kids: Vec::new() };
        if with_kids {
            let count = r.uvarint()?;
            let _children_sum = r.varint()?;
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

    /// Scans folder `dir`'s raw record for a child named `name`, comparing raw bytes
    /// before allocating any `String`.
    pub fn find_child(&self, dir: usize, name: &str) -> Result<Option<DiskEntry>, String> {
        let Some(f) = &self.file else {
            return Err(FOLDER_GONE.into());
        };
        if dir + 1 >= self.offsets.len() {
            return Err(FOLDER_GONE.into());
        }
        let off = self.offsets[dir];
        let total_len = (self.offsets[dir + 1] - off) as usize;
        let mut b = vec![0u8; total_len];
        read_exact_at(f, &mut b, off).map_err(|e| e.to_string())?;
        let mut r = RecordReader { b: &b };
        let _parent = r.uvarint()?;
        r.skip_entry()?;
        let count = r.uvarint()?;
        let _children_sum = r.varint()?;
        if count > r.b.len() as u64 {
            return Err(CACHE_DAMAGED.into());
        }
        let target = name.as_bytes();
        for _ in 0..count {
            if let Some(e) = r.entry_if_named(target)? {
                return Ok(Some(e));
            }
        }
        Ok(None)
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

    /// Reads only the leading children of folder `id` whose size is at least `threshold`
    /// (up to `limit` items), plus the combined size of all remaining children. Because
    /// children are written largest-first, huge folders full of tiny files stop decoding at
    /// the first entry below `threshold` without reading or allocating the rest.
    pub fn read_map_children(
        &self,
        id: usize,
        threshold: i64,
        limit: usize,
    ) -> Result<(Vec<DiskEntry>, i64), String> {
        let Some(f) = &self.file else {
            return Err(FOLDER_GONE.into());
        };
        if id + 1 >= self.offsets.len() {
            return Err(FOLDER_GONE.into());
        }
        let off = self.offsets[id];
        let total_len = (self.offsets[id + 1] - off) as usize;
        let mut window = (64 << 10).min(total_len);
        let mut b = Vec::new();
        let mut read_so_far = 0usize;
        loop {
            b.resize(window, 0);
            if window > read_so_far {
                read_exact_at(f, &mut b[read_so_far..window], off + read_so_far as u64)
                    .map_err(|e| e.to_string())?;
                read_so_far = window;
            }
            let complete = read_so_far == total_len;
            if let Some(res) =
                Self::parse_map_children(&b[..read_so_far], total_len, threshold, limit, complete)?
            {
                return Ok(res);
            }
            if complete {
                return Err(CACHE_DAMAGED.into());
            }
            window = window.saturating_mul(4).min(total_len);
        }
    }

    fn parse_map_children(
        b: &[u8],
        total_len: usize,
        threshold: i64,
        limit: usize,
        complete: bool,
    ) -> Result<Option<(Vec<DiskEntry>, i64)>, String> {
        let mut r = RecordReader { b };
        let parent = match r.uvarint() {
            Ok(v) => v,
            Err(e) => return if complete { Err(e) } else { Ok(None) },
        };
        let _ = parent;
        let _folder = match r.entry() {
            Ok(e) => e,
            Err(e) => return if complete { Err(e) } else { Ok(None) },
        };
        let count = match r.uvarint() {
            Ok(c) => c,
            Err(e) => return if complete { Err(e) } else { Ok(None) },
        };
        let children_sum = match r.varint() {
            Ok(s) => s,
            Err(e) => return if complete { Err(e) } else { Ok(None) },
        };
        if count > total_len as u64 {
            return Err(CACHE_DAMAGED.into());
        }
        let mut kept = Vec::new();
        let mut kept_sum = 0i64;
        for _ in 0..count {
            if kept.len() >= limit {
                break;
            }
            match r.entry_if_at_least(threshold) {
                Ok(Some(e)) => {
                    kept_sum += e.size;
                    kept.push(e);
                }
                Ok(None) => break, // sorted largest-first: every remaining child is < threshold
                Err(e) => return if complete { Err(e) } else { Ok(None) },
            }
        }
        let other = (children_sum - kept_sum).max(0);
        Ok(Some((kept, other)))
    }

    /// Reads a prefix of folder `id`'s record in exponentially growing chunks, decoding
    /// only the first `entry_limit` children plus any further children with
    /// `size >= (folder.size / MAP_DETAIL).max(1)` up to `map_node_limit`.
    fn read_view_root(
        &self,
        id: usize,
        entry_limit: usize,
        map_node_limit: usize,
    ) -> Result<ViewRoot, String> {
        let Some(f) = &self.file else {
            return Err(FOLDER_GONE.into());
        };
        if id + 1 >= self.offsets.len() {
            return Err(FOLDER_GONE.into());
        }
        let off = self.offsets[id];
        let total_len = (self.offsets[id + 1] - off) as usize;
        let mut window = (64 << 10).min(total_len);
        let mut b = Vec::new();
        let mut read_so_far = 0usize;
        loop {
            b.resize(window, 0);
            if window > read_so_far {
                read_exact_at(f, &mut b[read_so_far..window], off + read_so_far as u64)
                    .map_err(|e| e.to_string())?;
                read_so_far = window;
            }
            let complete = read_so_far == total_len;
            if let Some(res) = Self::parse_view_root(
                &b[..read_so_far],
                total_len,
                entry_limit,
                map_node_limit,
                complete,
            )? {
                return Ok(res);
            }
            if complete {
                return Err(CACHE_DAMAGED.into());
            }
            window = window.saturating_mul(4).min(total_len);
        }
    }

    fn parse_view_root(
        b: &[u8],
        total_len: usize,
        entry_limit: usize,
        map_node_limit: usize,
        complete: bool,
    ) -> Result<Option<ViewRoot>, String> {
        let mut r = RecordReader { b };
        let parent = match r.uvarint() {
            Ok(v) => v as i64 - 1,
            Err(e) => return if complete { Err(e) } else { Ok(None) },
        };
        let entry = match r.entry() {
            Ok(e) => e,
            Err(e) => return if complete { Err(e) } else { Ok(None) },
        };
        let count = match r.uvarint() {
            Ok(c) => c,
            Err(e) => return if complete { Err(e) } else { Ok(None) },
        };
        let children_sum = match r.varint() {
            Ok(s) => s,
            Err(e) => return if complete { Err(e) } else { Ok(None) },
        };
        if count > total_len as u64 {
            return Err(CACHE_DAMAGED.into());
        }
        let total_items = count as usize;
        let threshold = (entry.size / dirview::MAP_DETAIL).max(1);
        let max_decode = total_items.min(entry_limit.max(map_node_limit));
        let mut kids = Vec::with_capacity(total_items.min(entry_limit));
        let mut decoded_sum = 0i64;
        for i in 0..max_decode {
            if i < entry_limit {
                match r.entry() {
                    Ok(e) => {
                        decoded_sum += e.size;
                        kids.push(e);
                    }
                    Err(e) => return if complete { Err(e) } else { Ok(None) },
                }
            } else {
                if kids.last().is_some_and(|e| e.size < threshold) {
                    break;
                }
                match r.entry_if_at_least(threshold) {
                    Ok(Some(e)) => {
                        decoded_sum += e.size;
                        kids.push(e);
                    }
                    Ok(None) => break, // sorted largest-first: every remaining child is < threshold
                    Err(e) => return if complete { Err(e) } else { Ok(None) },
                }
            }
        }
        let remaining_size = if kids.len() < total_items {
            (children_sum - decoded_sum).max(0)
        } else {
            0
        };
        Ok(Some(ViewRoot {
            dir: DiskDir { entry, parent, kids },
            total_items,
            remaining_size,
        }))
    }

    /// The view of folder id, as the scan found it.
    pub fn view(&self, id: usize) -> Result<View, String> {
        let vr = self.read_view_root(id, dirview::ENTRY_LIMIT, dirview::MAP_NODE_LIMIT)?;
        let trail = self.trail(id, &vr.dir)?;
        let DiskDir { entry, kids, .. } = vr.dir;
        dirview::build_with_prefix(
            &DiskSource(self),
            trail,
            &entry,
            kids,
            vr.total_items,
            vr.remaining_size,
        )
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
    fn map_children(
        &self,
        e: &DiskEntry,
        threshold: i64,
        limit: usize,
    ) -> Result<(Vec<DiskEntry>, i64), String> {
        self.0.read_map_children(e.id, threshold, limit)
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

    /// Decodes the next entry only if its size is at least `threshold`; returns `Ok(None)`
    /// immediately without allocating its name otherwise.
    fn entry_if_at_least(&mut self, threshold: i64) -> Result<Option<DiskEntry>, String> {
        let (&flags, rest) = self.b.split_first().ok_or(CACHE_DAMAGED)?;
        self.b = rest;
        let size = self.varint()?;
        if size < threshold {
            return Ok(None);
        }
        let mut e = DiskEntry {
            directory: flags & 1 != 0,
            incomplete: flags & 2 != 0,
            size,
            ..Default::default()
        };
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
        Ok(Some(e))
    }

    /// Skips one entry without allocating its name.
    fn skip_entry(&mut self) -> Result<(), String> {
        let (&flags, rest) = self.b.split_first().ok_or(CACHE_DAMAGED)?;
        self.b = rest;
        let _size = self.varint()?;
        let _files = self.uvarint()?;
        if flags & 1 != 0 {
            let _id = self.uvarint()?;
        }
        let l = self.uvarint()?;
        if (self.b.len() as u64) < l {
            return Err(CACHE_DAMAGED.into());
        }
        self.b = &self.b[l as usize..];
        Ok(())
    }

    /// Scans the next entry, comparing raw bytes against `target` and allocating a
    /// `String` only on a match.
    fn entry_if_named(&mut self, target: &[u8]) -> Result<Option<DiskEntry>, String> {
        let (&flags, rest) = self.b.split_first().ok_or(CACHE_DAMAGED)?;
        self.b = rest;
        let directory = flags & 1 != 0;
        let incomplete = flags & 2 != 0;
        let size = self.varint()?;
        let files = self.uvarint()?;
        let id = if directory { self.uvarint()? as usize } else { 0 };
        let l = self.uvarint()?;
        if (self.b.len() as u64) < l {
            return Err(CACHE_DAMAGED.into());
        }
        let (name_bytes, rest) = self.b.split_at(l as usize);
        self.b = rest;
        if name_bytes == target {
            Ok(Some(DiskEntry {
                name: String::from_utf8_lossy(name_bytes).into_owned(),
                size,
                files,
                directory,
                incomplete,
                id,
            }))
        } else {
            Ok(None)
        }
    }
}
