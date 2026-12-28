//! In-memory arena tree for scanned files and folders, plus `DirView` / `MapNode` builder
//! matching `internal/dirview/dirview.go`.
//!
//! Scanners fill a `ScanTree` while they run. Once a scan has finished, it moves to a
//! [`crate::backend::tree_store::TreeStore`] (`TreeStore::from_tree`), which keeps it in a
//! cache file and offers views in Go's JSON shape (`crate::backend::dirview::View`),
//! search, and deletions; the `ScanTree` can then be dropped to free its memory.
//!
//! Internally `ScanTree` uses a packed Structure-of-Arrays (SoA) layout with a contiguous
//! UTF-8 name arena and an 8 B/node child representation (`Linked` during build, compressed
//! `Flat` CSR after [`ScanTree::finalize`]), keeping memory around ~45–55 B/node with zero
//! per-file heap allocations.

use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};

#[cfg_attr(not(test), allow(dead_code))] // superseded in the app by dirview over a TreeStore
pub const ENTRY_LIMIT: usize = 500;
#[cfg_attr(not(test), allow(dead_code))] // superseded in the app by dirview over a TreeStore
pub const MAP_NODE_LIMIT: usize = 12_000;
#[cfg_attr(not(test), allow(dead_code))] // superseded in the app by dirview over a TreeStore
pub const MAP_DETAIL: u64 = 4_000;

const NO_NODE: u32 = u32::MAX;

const FLAG_DIR: u8 = 1 << 0;
const FLAG_INCOMPLETE: u8 = 1 << 1;
const FLAG_DELETED: u8 = 1 << 2;

#[derive(Debug, Clone)]
enum Children {
    /// O(1) prepend during construction (8 B/node, zero per-directory Vec allocations).
    Linked { first: Vec<u32>, next: Vec<u32> },
    /// Compressed sparse row (CSR) after `finalize()` / `sort_children()` (8 B/node,
    /// contiguous sorted child slices per directory).
    Flat { offsets: Vec<u32>, items: Vec<u32> },
}

impl Default for Children {
    fn default() -> Self {
        Children::Linked {
            first: Vec::new(),
            next: Vec::new(),
        }
    }
}

/// Iterator over a node's direct child indices (works for both `Linked` and `Flat` layouts).
pub enum ChildIter<'a> {
    Linked { next: &'a [u32], cur: u32 },
    Flat(std::slice::Iter<'a, u32>),
}

impl Iterator for ChildIter<'_> {
    type Item = usize;

    #[inline]
    fn next(&mut self) -> Option<usize> {
        match self {
            ChildIter::Linked { next, cur } => {
                if *cur == NO_NODE {
                    None
                } else {
                    let id = *cur as usize;
                    *cur = next[id];
                    Some(id)
                }
            }
            ChildIter::Flat(it) => it.next().map(|&id| id as usize),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ScanTree {
    names: String,
    name_start: Vec<u32>,
    name_len: Vec<u16>,
    /// Overflow store for rare names > u16::MAX bytes or when `names` exceeds 4 GiB.
    long_names: HashMap<u32, String>,
    parent: Vec<u32>,
    size: Vec<u64>,
    files: Vec<u32>,
    flags: Vec<u8>,
    children: Children,
    /// Explicit full paths stored only for the root (when non-empty) and any directory whose
    /// path cannot be reconstructed from `(parent_path, separator, name)` (for example drive
    /// roots `"C:\\"`, `"D:\\"` beneath an empty virtual `"This PC"` root).
    custom_paths: HashMap<u32, String>,
    has_deleted: bool,
    pub root: usize,
    pub source_note: String,
    pub is_local: bool,
    pub separator: char,
}

#[cfg_attr(not(test), allow(dead_code))] // superseded in the app by dirview over a TreeStore
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Crumb {
    pub id: usize,
    pub name: String,
}

#[cfg_attr(not(test), allow(dead_code))] // superseded in the app by dirview over a TreeStore
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewEntry {
    pub id: usize,
    pub name: String,
    pub full_path: String,
    pub size: u64,
    pub is_dir: bool,
    pub files: usize,
    pub incomplete: bool,
}

#[cfg_attr(not(test), allow(dead_code))] // superseded in the app by dirview over a TreeStore
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MapNode {
    pub name: String,
    pub size: u64,
    pub is_dir: bool,
    pub id: usize,
    pub children: Vec<MapNode>,
    pub other_size: u64,
}

#[cfg_attr(not(test), allow(dead_code))] // superseded in the app by dirview over a TreeStore
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirView {
    pub id: usize,
    pub trail: Vec<Crumb>,
    pub size: u64,
    pub files: usize,
    pub items: usize,
    pub incomplete: bool,
    pub entries: Vec<ViewEntry>,
    pub more_count: usize,
    pub more_size: u64,
    pub map: MapNode,
}

impl ScanTree {
    pub fn new_root(name: String, full_path: String, is_local: bool) -> Self {
        let separator = if is_local && cfg!(windows) { '\\' } else { '/' };
        let mut tree = Self {
            names: String::new(),
            name_start: Vec::new(),
            name_len: Vec::new(),
            long_names: HashMap::new(),
            parent: Vec::new(),
            size: Vec::new(),
            files: Vec::new(),
            flags: Vec::new(),
            children: Children::Linked {
                first: Vec::new(),
                next: Vec::new(),
            },
            custom_paths: HashMap::new(),
            has_deleted: false,
            root: 0,
            source_note: String::new(),
            is_local,
            separator,
        };
        tree.push_name(0, &name);
        tree.parent.push(NO_NODE);
        tree.size.push(0);
        tree.files.push(0);
        tree.flags.push(FLAG_DIR);
        if let Children::Linked { first, next } = &mut tree.children {
            first.push(NO_NODE);
            next.push(NO_NODE);
        }
        if !full_path.is_empty() {
            tree.custom_paths.insert(0, full_path);
        }
        tree
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.parent.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.parent.is_empty()
    }

    /// Pre-reserves capacity for `additional` nodes and `name_bytes` of filename UTF-8 data.
    pub fn reserve(&mut self, additional: usize, name_bytes: usize) {
        self.names.reserve(name_bytes);
        self.name_start.reserve(additional);
        self.name_len.reserve(additional);
        self.parent.reserve(additional);
        self.size.reserve(additional);
        self.files.reserve(additional);
        self.flags.reserve(additional);
        if let Children::Linked { first, next } = &mut self.children {
            first.reserve(additional);
            next.reserve(additional);
        }
    }

    #[inline]
    fn push_name(&mut self, id: usize, name: &str) {
        let len = name.len();
        let start = self.names.len();
        if len <= u16::MAX as usize && start.saturating_add(len) < NO_NODE as usize {
            self.names.push_str(name);
            self.name_start.push(start as u32);
            self.name_len.push(len as u16);
        } else {
            self.name_start.push(NO_NODE);
            self.name_len.push(0);
            self.long_names.insert(id as u32, name.to_string());
        }
    }

    #[inline]
    pub fn name(&self, id: usize) -> &str {
        let start = self.name_start[id];
        if start == NO_NODE {
            return self
                .long_names
                .get(&(id as u32))
                .map(String::as_str)
                .unwrap_or("");
        }
        let s = start as usize;
        let e = s + self.name_len[id] as usize;
        &self.names[s..e]
    }

    #[inline]
    pub fn name_bytes(&self, id: usize) -> &[u8] {
        self.name(id).as_bytes()
    }

    #[inline]
    pub fn parent(&self, id: usize) -> Option<usize> {
        let p = self.parent[id];
        if p == NO_NODE { None } else { Some(p as usize) }
    }

    #[inline]
    pub fn size(&self, id: usize) -> u64 {
        self.size[id]
    }

    #[inline]
    #[allow(dead_code)]
    pub fn set_size(&mut self, id: usize, size: u64) {
        self.size[id] = size;
    }

    #[inline]
    pub fn add_size(&mut self, id: usize, delta: u64) {
        self.size[id] = self.size[id].saturating_add(delta);
    }

    #[inline]
    pub fn add_size_files(&mut self, id: usize, size_delta: u64, files_delta: usize) {
        self.size[id] = self.size[id].saturating_add(size_delta);
        self.files[id] = self.files[id].saturating_add(files_delta.min(u32::MAX as usize) as u32);
    }

    #[inline]
    pub fn files(&self, id: usize) -> usize {
        self.files[id] as usize
    }

    #[inline]
    #[allow(dead_code)]
    pub fn set_files(&mut self, id: usize, files: usize) {
        self.files[id] = files.min(u32::MAX as usize) as u32;
    }

    #[inline]
    pub fn is_dir(&self, id: usize) -> bool {
        self.flags[id] & FLAG_DIR != 0
    }

    #[inline]
    pub fn incomplete(&self, id: usize) -> bool {
        self.flags[id] & FLAG_INCOMPLETE != 0
    }

    #[inline]
    pub fn set_incomplete(&mut self, id: usize, v: bool) {
        if v {
            self.flags[id] |= FLAG_INCOMPLETE;
        } else {
            self.flags[id] &= !FLAG_INCOMPLETE;
        }
    }

    #[inline]
    pub fn deleted(&self, id: usize) -> bool {
        self.flags[id] & FLAG_DELETED != 0
    }

    #[inline]
    pub fn has_deleted(&self) -> bool {
        self.has_deleted
    }

    #[inline]
    pub fn is_finalized(&self) -> bool {
        matches!(self.children, Children::Flat { .. })
    }

    /// Returns the sorted child slice in O(1) once the tree has been finalized/sorted.
    #[inline]
    pub fn children_slice(&self, id: usize) -> Option<&[u32]> {
        match &self.children {
            Children::Flat { offsets, items } => {
                let start = *offsets.get(id)? as usize;
                let end = *offsets.get(id + 1)? as usize;
                Some(&items[start..end])
            }
            Children::Linked { .. } => None,
        }
    }

    /// Iterates direct children of `id` regardless of whether the tree is finalized.
    #[inline]
    pub fn children(&self, id: usize) -> ChildIter<'_> {
        match &self.children {
            Children::Linked { first, next } => ChildIter::Linked {
                next,
                cur: first[id],
            },
            Children::Flat { offsets, items } => {
                let start = offsets[id] as usize;
                let end = offsets[id + 1] as usize;
                ChildIter::Flat(items[start..end].iter())
            }
        }
    }

    #[inline]
    #[allow(dead_code)]
    pub fn child_count(&self, id: usize) -> usize {
        match &self.children {
            Children::Flat { offsets, .. } => (offsets[id + 1] - offsets[id]) as usize,
            Children::Linked { first, next } => {
                let mut count = 0;
                let mut cur = first[id];
                while cur != NO_NODE {
                    count += 1;
                    cur = next[cur as usize];
                }
                count
            }
        }
    }

    /// Total UTF-8 bytes stored across all node names in O(1) (common case).
    #[inline]
    pub fn total_name_bytes(&self) -> usize {
        if self.long_names.is_empty() {
            self.names.len()
        } else {
            self.names.len() + self.long_names.values().map(String::len).sum::<usize>()
        }
    }

    /// Stores an explicit full path override for node `id` (e.g., setting a remote root's path).
    pub fn set_custom_path(&mut self, id: usize, path: String) {
        if path.is_empty() {
            self.custom_paths.remove(&(id as u32));
        } else {
            self.custom_paths.insert(id as u32, path);
        }
    }

    fn ensure_linked(&mut self) {
        if matches!(self.children, Children::Linked { .. }) {
            return;
        }
        let n = self.parent.len();
        let mut first = vec![NO_NODE; n];
        let mut next = vec![NO_NODE; n];
        for id in (0..n).rev() {
            let p = self.parent[id];
            if p != NO_NODE {
                next[id] = first[p as usize];
                first[p as usize] = id as u32;
            }
        }
        self.children = Children::Linked { first, next };
    }

    /// Returns true if `full_path` equals the path reconstructed by walking up from `parent`
    /// to an explicit non-empty `custom_paths` ancestor and joining with `self.separator`.
    fn matches_inherited_path(&self, parent: usize, name: &str, full_path: &str) -> bool {
        let Some(mut rem) = full_path.strip_suffix(name) else {
            return false;
        };
        let sep = self.separator;
        let mut cur = parent;
        loop {
            if let Some(base) = self.custom_paths.get(&(cur as u32)) {
                if base.is_empty() {
                    return false;
                }
                if base.ends_with(sep) {
                    return rem == base;
                }
                return rem.strip_suffix(sep) == Some(base.as_str());
            }
            let p = self.parent[cur];
            if p == NO_NODE {
                return false;
            }
            let Some(r) = rem.strip_suffix(sep) else {
                return false;
            };
            let Some(r) = r.strip_suffix(self.name(cur)) else {
                return false;
            };
            rem = r;
            cur = p as usize;
        }
    }

    /// Adds a node without requiring owned `String`s (zero heap allocation in the common case).
    pub fn add_node_str(
        &mut self,
        parent: usize,
        name: &str,
        full_path: &str,
        size: u64,
        is_dir: bool,
        incomplete: bool,
    ) -> usize {
        self.ensure_linked();
        let id = self.parent.len();
        debug_assert!(parent < id, "parent must be added before child");
        self.push_name(id, name);
        self.parent.push(parent as u32);
        self.size.push(size);
        self.files.push(if is_dir { 0 } else { 1 });
        let mut f = 0u8;
        if is_dir {
            f |= FLAG_DIR;
        }
        if incomplete {
            f |= FLAG_INCOMPLETE;
        }
        self.flags.push(f);
        if let Children::Linked { first, next } = &mut self.children {
            first.push(NO_NODE);
            let prev = first[parent];
            next.push(prev);
            first[parent] = id as u32;
        }
        // Only store an explicit path when it is a directory with a non-empty path that differs
        // from `(parent_path, separator, name)` (for instance drive roots under "This PC").
        if is_dir && !full_path.is_empty() && !self.matches_inherited_path(parent, name, full_path)
        {
            self.custom_paths.insert(id as u32, full_path.to_string());
        }
        id
    }

    pub fn add_node(
        &mut self,
        parent: usize,
        name: String,
        full_path: String,
        size: u64,
        is_dir: bool,
        incomplete: bool,
    ) -> usize {
        self.add_node_str(parent, &name, &full_path, size, is_dir, incomplete)
    }

    /// The full path of node `id`: its explicit path if stored, or reconstructed by walking
    /// ancestors up to the nearest explicit path and joining with `self.separator`. Empty for
    /// a virtual root that is not a real folder (several scanned drives).
    pub fn path_of(&self, id: usize) -> String {
        if let Some(p) = self.custom_paths.get(&(id as u32)) {
            return p.clone();
        }
        if id == self.root {
            return String::new();
        }
        let mut parts: Vec<usize> = Vec::new();
        let mut cur = id;
        let base: &str = loop {
            if let Some(p) = self.custom_paths.get(&(cur as u32)) {
                break p.as_str();
            }
            let p = self.parent[cur];
            if p == NO_NODE {
                return if self.is_dir(id) {
                    String::new()
                } else {
                    self.name(id).to_string()
                };
            }
            parts.push(cur);
            cur = p as usize;
        };
        if base.is_empty() {
            return if self.is_dir(id) {
                String::new()
            } else {
                self.name(id).to_string()
            };
        }
        let sep = self.separator;
        let sep_len = sep.len_utf8();
        let mut cap = base.len();
        let mut ends_sep = base.ends_with(sep);
        for &pid in parts.iter().rev() {
            let seg = self.name(pid);
            if !ends_sep {
                cap += sep_len;
            }
            cap += seg.len();
            ends_sep = seg.ends_with(sep);
        }
        let mut out = String::with_capacity(cap);
        out.push_str(base);
        for &pid in parts.iter().rev() {
            let seg = self.name(pid);
            if !out.is_empty() && !out.ends_with(sep) {
                out.push(sep);
            }
            out.push_str(seg);
        }
        out
    }

    /// Compacts children into a flat CSR layout and sorts every directory's children
    /// largest-first (then by name) in parallel with Rayon, without changing sizes or counts.
    pub fn sort_children(&mut self) {
        let n = self.parent.len();
        let (offsets, mut items) = match std::mem::replace(
            &mut self.children,
            Children::Flat {
                offsets: Vec::new(),
                items: Vec::new(),
            },
        ) {
            Children::Flat { offsets, items } if offsets.len() == n + 1 => (offsets, items),
            // Drop Linked arrays BEFORE allocating Flat arrays to avoid holding both in RAM.
            other => {
                drop(other);
                let mut offsets = vec![0u32; n + 1];
                let mut total_items = 0usize;
                for &p in &self.parent {
                    if p != NO_NODE {
                        // parent < id < n => p <= n - 2 => p + 2 <= n
                        offsets[p as usize + 2] += 1;
                        total_items += 1;
                    }
                }
                for i in 1..=n {
                    offsets[i] += offsets[i - 1];
                }
                let mut items = vec![0u32; total_items];
                for (id, &p) in self.parent.iter().enumerate() {
                    if p != NO_NODE {
                        let slot = &mut offsets[p as usize + 1];
                        items[*slot as usize] = id as u32;
                        *slot += 1;
                    }
                }
                (offsets, items)
            }
        };

        // Partition `items` into disjoint `&mut [u32]` slices for every directory with >1 child.
        let item_count = items.len();
        let mut slices: Vec<&mut [u32]> = Vec::new();
        let mut rest = items.as_mut_slice();
        let mut prev = 0usize;
        for i in 0..n {
            let start = offsets[i] as usize;
            let end = offsets[i + 1] as usize;
            let count = end - start;
            if count > 1 {
                let skip = start - prev;
                let (_, after_skip) = rest.split_at_mut(skip);
                let (slice, after) = after_skip.split_at_mut(count);
                slices.push(slice);
                rest = after;
                prev = end;
            }
        }

        let cmp = |&a: &u32, &b: &u32| {
            let (ai, bi) = (a as usize, b as usize);
            self.size[bi]
                .cmp(&self.size[ai])
                .then_with(|| self.name(ai).cmp(self.name(bi)))
        };
        if item_count >= 4096 {
            slices.into_par_iter().for_each(|s| {
                if s.len() >= 16_384 {
                    s.par_sort_unstable_by(cmp);
                } else {
                    s.sort_unstable_by(cmp);
                }
            });
        } else {
            for s in slices {
                s.sort_unstable_by(cmp);
            }
        }

        self.children = Children::Flat { offsets, items };
    }

    /// Recomputes folder sizes, file counts, and incomplete flags bottom-up, then compacts
    /// and sorts every folder's children largest-first in parallel.
    pub fn finalize(&mut self) {
        let n = self.parent.len();
        for id in 0..n {
            if self.flags[id] & FLAG_DIR != 0 {
                self.size[id] = 0;
                self.files[id] = 0;
            }
        }
        // Parent is always added before child (`parent < id`), so reverse index order is a
        // valid bottom-up post-order traversal.
        for id in (0..n).rev() {
            let f = self.flags[id];
            if f & FLAG_DELETED != 0 {
                continue;
            }
            let p = self.parent[id];
            if p != NO_NODE {
                let pi = p as usize;
                self.size[pi] = self.size[pi].saturating_add(self.size[id]);
                self.files[pi] = self.files[pi].saturating_add(self.files[id]);
                if f & FLAG_INCOMPLETE != 0 {
                    self.flags[pi] |= FLAG_INCOMPLETE;
                }
            }
        }
        self.sort_children();
    }

    /// Soft-deletes a node and subtracts its size/file count from all ancestors immediately.
    pub fn mark_deleted(&mut self, id: usize) {
        if id == self.root || id >= self.parent.len() || self.deleted(id) {
            return;
        }
        self.has_deleted = true;
        let delta_size = self.size[id];
        let delta_files = self.files[id];
        // Mark whole subtree deleted.
        let mut stack = vec![id];
        while let Some(cur) = stack.pop() {
            self.flags[cur] |= FLAG_DELETED;
            match &self.children {
                Children::Linked { first, next } => {
                    let mut c = first[cur];
                    while c != NO_NODE {
                        let ci = c as usize;
                        if self.flags[ci] & FLAG_DELETED == 0 {
                            stack.push(ci);
                        }
                        c = next[ci];
                    }
                }
                Children::Flat { offsets, items } => {
                    let start = offsets[cur] as usize;
                    let end = offsets[cur + 1] as usize;
                    for &c in &items[start..end] {
                        let ci = c as usize;
                        if self.flags[ci] & FLAG_DELETED == 0 {
                            stack.push(ci);
                        }
                    }
                }
            }
        }
        let mut cur = self.parent[id];
        while cur != NO_NODE {
            let p = cur as usize;
            self.size[p] = self.size[p].saturating_sub(delta_size);
            self.files[p] = self.files[p].saturating_sub(delta_files);
            cur = self.parent[p];
        }
    }

    #[cfg_attr(not(test), allow(dead_code))] // superseded in the app by dirview over a TreeStore
    pub fn trail(&self, id: usize) -> Vec<Crumb> {
        let mut out = Vec::new();
        let mut cur = Some(id);
        while let Some(i) = cur {
            if i < self.len() {
                out.push(Crumb {
                    id: i,
                    name: self.name(i).to_string(),
                });
                cur = self.parent(i);
            } else {
                break;
            }
        }
        out.reverse();
        out
    }

    #[cfg_attr(not(test), allow(dead_code))] // superseded in the app by dirview over a TreeStore
    pub fn build_view(&self, folder_id: usize) -> DirView {
        let fid = folder_id.min(self.len().saturating_sub(1));
        let active_kids: Vec<usize> = self
            .children(fid)
            .filter(|&c| !self.deleted(c))
            .collect();

        let mut entries = Vec::with_capacity(active_kids.len().min(ENTRY_LIMIT));
        let mut more_count = 0usize;
        let mut more_size = 0u64;
        for (i, &cid) in active_kids.iter().enumerate() {
            if i >= ENTRY_LIMIT {
                more_count += 1;
                more_size = more_size.saturating_add(self.size(cid));
                continue;
            }
            entries.push(ViewEntry {
                id: cid,
                name: self.name(cid).to_string(),
                full_path: self.path_of(cid),
                size: self.size(cid),
                is_dir: self.is_dir(cid),
                files: self.files(cid),
                incomplete: self.incomplete(cid),
            });
        }

        let map = self.build_map_node(fid);
        DirView {
            id: fid,
            trail: self.trail(fid),
            size: self.size(fid),
            files: self.files(fid),
            items: active_kids.len(),
            incomplete: self.incomplete(fid),
            entries,
            more_count,
            more_size,
            map,
        }
    }

    fn build_map_node(&self, folder_id: usize) -> MapNode {
        let root_size = self.size(folder_id);
        let threshold = (root_size / MAP_DETAIL).max(1);

        // Breadth-first allocation of map nodes so shallow levels get detail first.
        #[derive(Clone)]
        struct Pending {
            node_id: usize,
            map_idx: usize,
        }

        let mut flat: Vec<MapNode> = vec![MapNode {
            name: self.name(folder_id).to_string(),
            size: root_size,
            is_dir: true,
            id: folder_id,
            children: Vec::new(),
            other_size: 0,
        }];
        let mut parent_links: Vec<Vec<usize>> = vec![Vec::new()];
        let mut queue = VecDeque::new();
        queue.push_back(Pending {
            node_id: folder_id,
            map_idx: 0,
        });
        let mut budget = MAP_NODE_LIMIT;

        while let Some(item) = queue.pop_front() {
            if budget == 0 {
                flat[item.map_idx].other_size = flat[item.map_idx]
                    .other_size
                    .saturating_add(self.size(item.node_id));
                continue;
            }
            for cid in self.children(item.node_id) {
                if self.deleted(cid) {
                    continue;
                }
                let c_size = self.size(cid);
                if c_size < threshold || budget == 0 {
                    flat[item.map_idx].other_size =
                        flat[item.map_idx].other_size.saturating_add(c_size);
                    continue;
                }
                budget -= 1;
                let idx = flat.len();
                let c_is_dir = self.is_dir(cid);
                flat.push(MapNode {
                    name: self.name(cid).to_string(),
                    size: c_size,
                    is_dir: c_is_dir,
                    id: cid,
                    children: Vec::new(),
                    other_size: 0,
                });
                parent_links.push(Vec::new());
                parent_links[item.map_idx].push(idx);
                if c_is_dir {
                    if budget > 0 {
                        queue.push_back(Pending {
                            node_id: cid,
                            map_idx: idx,
                        });
                    } else {
                        flat[idx].other_size = c_size;
                    }
                }
            }
        }

        // Assemble bottom-up.
        let mut slots: Vec<Option<MapNode>> = flat.into_iter().map(Some).collect();
        for i in (0..slots.len()).rev() {
            let mut children = Vec::with_capacity(parent_links[i].len());
            for &ci in &parent_links[i] {
                if let Some(child) = slots[ci].take() {
                    children.push(child);
                }
            }
            if let Some(node) = slots[i].as_mut() {
                node.children = children;
            }
        }
        slots[0].take().unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_and_deletes_from_tree() {
        let mut t = ScanTree::new_root("C:\\".into(), "C:\\".into(), true);
        let d1 = t.add_node(0, "Users".into(), "C:\\Users".into(), 0, true, false);
        let f1 = t.add_node(d1, "video.mp4".into(), "C:\\Users\\video.mp4".into(), 500_000, false, false);
        let _f2 = t.add_node(d1, "notes.txt".into(), "C:\\Users\\notes.txt".into(), 10_000, false, false);
        t.finalize();

        let v = t.build_view(0);
        assert_eq!(v.size, 510_000);
        assert_eq!(v.files, 2);
        assert_eq!(v.entries.len(), 1);
        assert_eq!(v.entries[0].name, "Users");

        t.mark_deleted(f1);
        assert!(t.has_deleted());
        let v2 = t.build_view(0);
        assert_eq!(v2.size, 10_000);
        assert_eq!(v2.files, 1);
    }

    #[test]
    fn soa_finalize_parallel_sort_rollup_and_paths() {
        // Virtual multi-drive root ("This PC") with empty path and custom drive roots.
        let mut t = ScanTree::new_root("This PC".into(), String::new(), true);
        t.separator = '\\';
        let c = t.add_node_str(0, "C:\\", "C:\\", 0, true, false);
        let d = t.add_node_str(0, "D:\\", "D:\\", 0, true, false);
        let users = t.add_node_str(c, "Users", "", 0, true, false);
        let deep = t.add_node_str(users, "alice", "C:\\Users\\alice", 0, true, true);
        let f_big = t.add_node_str(deep, "big.bin", "", 5000, false, false);
        let f_a = t.add_node_str(deep, "a.txt", "", 100, false, false);
        let f_b = t.add_node_str(deep, "b.txt", "", 100, false, false);
        let games = t.add_node_str(d, "Games", "", 0, true, false);
        let mut expected_games = 0u64;
        // Add >4096 nodes so the parallel Rayon path in `sort_children` is exercised.
        for i in 0..4500u64 {
            let sz = (i * 37) % 1000;
            expected_games += sz;
            t.add_node_str(games, &format!("file_{i:04}.dat"), "", sz, false, false);
        }
        t.finalize();
        assert!(t.is_finalized());
        assert!(!t.has_deleted());

        // Check rollup (size, files, incomplete).
        assert_eq!(t.size(deep), 5200);
        assert_eq!(t.files(deep), 3);
        assert!(t.incomplete(deep));
        assert!(t.incomplete(users));
        assert!(t.incomplete(c));
        assert!(t.incomplete(0));
        assert!(!t.incomplete(d));
        assert_eq!(t.size(d), expected_games);
        assert_eq!(t.files(d), 4500);
        assert_eq!(t.size(0), 5200 + expected_games);
        assert_eq!(t.files(0), 4503);

        // Check parallel sorted order (size desc, then name asc).
        let deep_kids = t.children_slice(deep).unwrap();
        assert_eq!(deep_kids, &[f_big as u32, f_a as u32, f_b as u32]);
        let game_kids = t.children_slice(games).unwrap();
        assert_eq!(game_kids.len(), 4500);
        for w in game_kids.windows(2) {
            let (a, b) = (w[0] as usize, w[1] as usize);
            assert!(
                t.size(a) > t.size(b) || (t.size(a) == t.size(b) && t.name(a) <= t.name(b)),
                "unsorted pair: ({}, {}) vs ({}, {})",
                t.name(a),
                t.size(a),
                t.name(b),
                t.size(b)
            );
        }

        // Check path_of across virtual root, drive roots, inherited dirs, and files.
        assert_eq!(t.path_of(0), "");
        assert_eq!(t.path_of(c), "C:\\");
        assert_eq!(t.path_of(d), "D:\\");
        assert_eq!(t.path_of(users), "C:\\Users");
        assert_eq!(t.path_of(deep), "C:\\Users\\alice");
        assert_eq!(t.path_of(f_big), "C:\\Users\\alice\\big.bin");
        assert_eq!(t.path_of(games), "D:\\Games");
        assert_eq!(t.custom_paths.len(), 2, "only C:\\ and D:\\ should be in custom_paths");

        // Check trail and build_view parity.
        let trail = t.trail(deep);
        let names: Vec<&str> = trail.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["This PC", "C:\\", "Users", "alice"]);
        let view = t.build_view(deep);
        assert_eq!(view.entries.len(), 3);
        assert_eq!(view.entries[0].full_path, "C:\\Users\\alice\\big.bin");
        assert_eq!(view.entries[1].name, "a.txt");
        assert_eq!(view.entries[2].name, "b.txt");

        // Check adding a node AFTER finalize seamlessly switches back to Linked, then re-finalizes.
        let extra = t.add_node_str(deep, "extra.bin", "", 9999, false, false);
        assert!(!t.is_finalized());
        t.finalize();
        assert!(t.is_finalized());
        assert_eq!(t.children_slice(deep).unwrap()[0], extra as u32);
        assert_eq!(t.size(deep), 5200 + 9999);
        assert_eq!(t.files(deep), 4);

        // Check mark_deleted updates ancestors and build_view.
        t.mark_deleted(deep);
        assert_eq!(t.size(c), 0);
        assert_eq!(t.files(c), 0);
        assert!(t.deleted(f_big));
        assert!(t.deleted(extra));
        assert_eq!(t.build_view(users).items, 0);
    }
}
