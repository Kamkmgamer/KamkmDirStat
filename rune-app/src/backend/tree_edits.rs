//! What was deleted from a finished scan. Port of `tree_edits.go`.
//!
//! A finished scan lives in a cache file that is never rewritten. Files and folders
//! deleted from the app afterwards are recorded here instead, and every view, map and
//! search of the scan leaves them out and shrinks the folders that held them.

// The UI moves to this API in a later round; until then parts of it are only used by tests.
#![allow(dead_code)]

use crate::backend::dirview::{MapNode, View};
use crate::backend::search::QueryResult;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SizeFiles {
    pub size: i64,
    pub files: u64,
}

#[derive(Debug, Default)]
pub(crate) struct TreeEdits {
    /// folder id to the names deleted from it
    gone: HashMap<usize, HashSet<String>>,
    /// folders whose whole contents were deleted
    emptied: HashSet<usize>,
    /// folder id to what was deleted beneath it
    shrink: HashMap<usize, SizeFiles>,
    /// deleted paths, for search results
    paths: Vec<String>,
    /// emptied folders, for search results
    contents: Vec<String>,
}

impl TreeEdits {
    fn shrink_all(&mut self, ids: &[usize], size: i64, files: u64) {
        for &id in ids {
            let s = self.shrink.entry(id).or_default();
            s.size += size;
            s.files += files;
        }
    }

    /// Records that `name`, in folder `dir`, was deleted. `ids` is `dir` and the folders
    /// above it. Returns false when it was already recorded.
    pub fn forget(&mut self, dir: usize, ids: &[usize], name: &str, path: &str, size: i64, files: u64) -> bool {
        if !self.gone.entry(dir).or_default().insert(name.to_string()) {
            return false;
        }
        self.shrink_all(ids, size, files);
        self.paths.push(path.to_string());
        true
    }

    /// Records that what was inside folder `id` was deleted, freeing `size` bytes. `ids` is
    /// `id` and the folders above it.
    pub fn forget_contents(&mut self, id: usize, ids: &[usize], path: &str, size: i64, files: u64) {
        self.emptied.insert(id);
        self.shrink_all(ids, size, files);
        self.contents.push(path.to_string());
    }

    pub fn is_forgotten(&self, dir: usize, name: &str) -> bool {
        self.dropped(dir, name)
    }

    pub fn is_empty(&self) -> bool {
        self.gone.is_empty() && self.emptied.is_empty()
    }

    fn dropped(&self, dir: usize, name: &str) -> bool {
        self.emptied.contains(&dir) || self.gone.get(&dir).is_some_and(|g| g.contains(name))
    }

    /// What was deleted beneath folder `id`.
    pub fn shrink_of(&self, id: usize) -> SizeFiles {
        self.shrink.get(&id).copied().unwrap_or_default()
    }

    /// Removes deleted entries from a folder view and its map.
    pub fn apply(&self, v: &mut View) {
        if self.is_empty() {
            return;
        }
        let s = self.shrink_of(v.id);
        v.size = (v.size - s.size).max(0);
        v.files = v.files.saturating_sub(s.files);
        let id = v.id;
        let mut items = v.items;
        v.entries.retain_mut(|en| {
            if self.dropped(id, &en.name) {
                items = items.saturating_sub(1);
                return false;
            }
            if en.directory {
                let s = self.shrink_of(en.id);
                en.size = (en.size - s.size).max(0);
                en.files = en.files.saturating_sub(s.files);
            }
            true
        });
        v.items = items;
        v.entries.sort_by(|a, b| b.size.cmp(&a.size)); // stable
        if self.emptied.contains(&v.id) {
            v.more_count = 0;
            v.more_size = 0;
        }
        if let Some(m) = v.map.as_mut() {
            m.s = v.size;
            self.apply_map(m);
        }
    }

    fn apply_map(&self, m: &mut MapNode) {
        if !m.d {
            return;
        }
        if self.emptied.contains(&m.i) {
            m.c.clear();
            m.o = 0;
            return;
        }
        let id = m.i;
        m.c.retain_mut(|c| {
            if self.dropped(id, &c.n) {
                return false;
            }
            if c.d {
                c.s = (c.s - self.shrink_of(c.i).size).max(0);
                self.apply_map(c);
            }
            c.s > 0
        });
    }

    /// Leaves deleted items out of search results. `join` makes a hit's full path from the
    /// folder holding it and its name; `same` and `inside` compare paths as the scanned
    /// system does.
    pub fn filter_hits(
        &self,
        r: &mut QueryResult,
        join: impl Fn(&str, &str) -> String,
        same: impl Fn(&str, &str) -> bool,
        inside: impl Fn(&str, &str) -> bool,
    ) {
        if self.is_empty() {
            return;
        }
        let gone = |p: &str| {
            self.paths.iter().any(|d| same(p, d) || inside(p, d)) || self.contents.iter().any(|d| inside(p, d))
        };
        let mut total = r.total as i64;
        let mut size = r.total_size;
        r.hits.retain(|h| {
            // A hit's path is the folder holding it.
            if gone(&join(&h.path, &h.name)) {
                total -= 1;
                size -= h.size;
                return false;
            }
            true
        });
        r.total = total.max(0) as usize;
        r.total_size = size.max(0);
    }
}
