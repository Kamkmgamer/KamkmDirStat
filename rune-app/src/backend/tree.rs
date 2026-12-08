//! In-memory arena tree for scanned files and folders, plus `DirView` / `MapNode` builder
//! matching `internal/dirview/dirview.go`.
//!
//! Scanners fill a `ScanTree` while they run. Once a scan has finished, it moves to a
//! [`crate::backend::tree_store::TreeStore`] (`TreeStore::from_tree`), which keeps it in a
//! cache file and offers views in Go's JSON shape (`crate::backend::dirview::View`),
//! search, and deletions; the `ScanTree` can then be dropped to free its memory.

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

#[cfg_attr(not(test), allow(dead_code))] // superseded in the app by dirview over a TreeStore
pub const ENTRY_LIMIT: usize = 500;
#[cfg_attr(not(test), allow(dead_code))] // superseded in the app by dirview over a TreeStore
pub const MAP_NODE_LIMIT: usize = 12_000;
#[cfg_attr(not(test), allow(dead_code))] // superseded in the app by dirview over a TreeStore
pub const MAP_DETAIL: u64 = 4_000;

#[derive(Debug, Clone)]
pub struct Node {
    pub id: usize,
    pub parent: Option<usize>,
    pub name: String,
    /// Folders only (empty for files and for a root that is not a real folder): files are
    /// most of a scan, so their paths are worked out when needed ([`ScanTree::path_of`]).
    pub full_path: String,
    pub size: u64,
    pub files: usize,
    pub is_dir: bool,
    pub incomplete: bool,
    pub deleted: bool,
    pub children: Vec<usize>,
}

#[derive(Debug, Clone, Default)]
pub struct ScanTree {
    pub nodes: Vec<Node>,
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
        let root_node = Node {
            id: 0,
            parent: None,
            name,
            full_path,
            size: 0,
            files: 0,
            is_dir: true,
            incomplete: false,
            deleted: false,
            children: Vec::new(),
        };
        Self {
            nodes: vec![root_node],
            root: 0,
            source_note: String::new(),
            is_local,
            separator,
        }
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
        let id = self.nodes.len();
        self.nodes.push(Node {
            id,
            parent: Some(parent),
            name,
            // A file's path is its folder's path and its name; storing it for every file
            // would hold the folder paths again and again.
            full_path: if is_dir { full_path } else { String::new() },
            size,
            files: if is_dir { 0 } else { 1 },
            is_dir,
            incomplete,
            deleted: false,
            children: Vec::new(),
        });
        self.nodes[parent].children.push(id);
        id
    }

    /// The full path of node `id`: a folder's stored path, or a file's folder path joined with
    /// its name. Empty for a root that is not a real folder (several scanned drives).
    pub fn path_of(&self, id: usize) -> String {
        let n = &self.nodes[id];
        if !n.full_path.is_empty() || n.is_dir {
            return n.full_path.clone();
        }
        match n.parent {
            Some(p) => crate::backend::ntfs::join_path(&self.nodes[p].full_path, self.separator, &n.name),
            None => String::new(),
        }
    }

    /// Recomputes folder sizes, file counts, and sorts every folder's children largest-first.
    pub fn finalize(&mut self) {
        // Post-order traversal using an explicit stack to avoid recursion overflow on deep trees.
        let mut order = Vec::with_capacity(self.nodes.len());
        let mut stack = vec![self.root];
        while let Some(id) = stack.pop() {
            order.push(id);
            for &c in &self.nodes[id].children {
                if self.nodes[c].is_dir {
                    stack.push(c);
                }
            }
        }
        for &id in order.iter().rev() {
            if !self.nodes[id].is_dir {
                continue;
            }
            let mut total_size = 0u64;
            let mut total_files = 0usize;
            let mut inc = self.nodes[id].incomplete;
            let mut kids = std::mem::take(&mut self.nodes[id].children);
            for &c in &kids {
                if self.nodes[c].deleted {
                    continue;
                }
                total_size = total_size.saturating_add(self.nodes[c].size);
                total_files = total_files.saturating_add(self.nodes[c].files);
                if self.nodes[c].incomplete {
                    inc = true;
                }
            }
            kids.sort_by(|&a, &b| {
                self.nodes[b]
                    .size
                    .cmp(&self.nodes[a].size)
                    .then_with(|| self.nodes[a].name.cmp(&self.nodes[b].name))
            });
            self.nodes[id].children = kids;
            self.nodes[id].size = total_size;
            self.nodes[id].files = total_files;
            self.nodes[id].incomplete = inc;
        }
    }

    /// Soft-deletes a node and subtracts its size/file count from all ancestors immediately.
    pub fn mark_deleted(&mut self, id: usize) {
        if id == self.root || id >= self.nodes.len() || self.nodes[id].deleted {
            return;
        }
        let delta_size = self.nodes[id].size;
        let delta_files = self.nodes[id].files;
        // Mark whole subtree deleted.
        let mut stack = vec![id];
        while let Some(cur) = stack.pop() {
            self.nodes[cur].deleted = true;
            for &c in &self.nodes[cur].children {
                if !self.nodes[c].deleted {
                    stack.push(c);
                }
            }
        }
        let mut cur = self.nodes[id].parent;
        while let Some(p) = cur {
            self.nodes[p].size = self.nodes[p].size.saturating_sub(delta_size);
            self.nodes[p].files = self.nodes[p].files.saturating_sub(delta_files);
            cur = self.nodes[p].parent;
        }
    }

    #[cfg_attr(not(test), allow(dead_code))] // superseded in the app by dirview over a TreeStore
    pub fn trail(&self, id: usize) -> Vec<Crumb> {
        let mut out = Vec::new();
        let mut cur = Some(id);
        while let Some(i) = cur {
            if let Some(n) = self.nodes.get(i) {
                out.push(Crumb {
                    id: n.id,
                    name: n.name.clone(),
                });
                cur = n.parent;
            } else {
                break;
            }
        }
        out.reverse();
        out
    }

    #[cfg_attr(not(test), allow(dead_code))] // superseded in the app by dirview over a TreeStore
    pub fn build_view(&self, folder_id: usize) -> DirView {
        let folder = &self.nodes[folder_id.min(self.nodes.len().saturating_sub(1))];
        let active_kids: Vec<usize> = folder
            .children
            .iter()
            .copied()
            .filter(|&c| !self.nodes[c].deleted)
            .collect();

        let mut entries = Vec::with_capacity(active_kids.len().min(ENTRY_LIMIT));
        let mut more_count = 0usize;
        let mut more_size = 0u64;
        for (i, &cid) in active_kids.iter().enumerate() {
            let c = &self.nodes[cid];
            if i >= ENTRY_LIMIT {
                more_count += 1;
                more_size = more_size.saturating_add(c.size);
                continue;
            }
            entries.push(ViewEntry {
                id: c.id,
                name: c.name.clone(),
                full_path: self.path_of(cid),
                size: c.size,
                is_dir: c.is_dir,
                files: c.files,
                incomplete: c.incomplete,
            });
        }

        let map = self.build_map_node(folder.id);
        DirView {
            id: folder.id,
            trail: self.trail(folder.id),
            size: folder.size,
            files: folder.files,
            items: active_kids.len(),
            incomplete: folder.incomplete,
            entries,
            more_count,
            more_size,
            map,
        }
    }

    fn build_map_node(&self, folder_id: usize) -> MapNode {
        let root_node = &self.nodes[folder_id];
        let threshold = (root_node.size / MAP_DETAIL).max(1);

        // Breadth-first allocation of map nodes so shallow levels get detail first.
        #[derive(Clone)]
        struct Pending {
            node_id: usize,
            map_idx: usize,
        }

        let mut flat: Vec<MapNode> = vec![MapNode {
            name: root_node.name.clone(),
            size: root_node.size,
            is_dir: true,
            id: root_node.id,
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
            for &cid in &self.nodes[item.node_id].children {
                let c = &self.nodes[cid];
                if c.deleted {
                    continue;
                }
                if c.size < threshold || budget == 0 {
                    flat[item.map_idx].other_size =
                        flat[item.map_idx].other_size.saturating_add(c.size);
                    continue;
                }
                budget -= 1;
                let idx = flat.len();
                flat.push(MapNode {
                    name: c.name.clone(),
                    size: c.size,
                    is_dir: c.is_dir,
                    id: c.id,
                    children: Vec::new(),
                    other_size: 0,
                });
                parent_links.push(Vec::new());
                parent_links[item.map_idx].push(idx);
                if c.is_dir {
                    queue.push_back(Pending {
                        node_id: cid,
                        map_idx: idx,
                    });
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
        let v2 = t.build_view(0);
        assert_eq!(v2.size, 10_000);
        assert_eq!(v2.files, 1);
    }
}
