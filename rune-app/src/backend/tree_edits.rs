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
    /// Whether this edit set belongs to a local scan (affects path case/separator rules).
    local: bool,
    /// folder id to the names deleted from it
    gone: HashMap<usize, HashSet<String>>,
    /// folders whose whole contents were deleted
    emptied: HashSet<usize>,
    /// folder id to what was deleted beneath it
    shrink: HashMap<usize, SizeFiles>,
    /// normalized deleted paths for O(1) exact lookup during search filtering
    exact_paths: HashSet<String>,
    /// normalized deleted folders and emptied folders for O(depth) ancestor lookup
    inside_dirs: HashSet<String>,
}

fn is_sep(c: char, local: bool) -> bool {
    c == '/' || (local && cfg!(windows) && c == '\\')
}

fn trim_sep(p: &str, local: bool) -> &str {
    let t = p.trim_end_matches(|c| is_sep(c, local));
    if t.is_empty() || (t.len() == 2 && t.ends_with(':')) {
        &p[..p.len().min(t.len() + 1)]
    } else {
        t
    }
}

fn norm_key(p: &str, local: bool, fold_case: bool) -> String {
    let t = trim_sep(p, local);
    let mut s = if fold_case {
        crate::backend::search::go_lower(t)
    } else {
        t.to_string()
    };
    if local && cfg!(windows) && s.contains('/') {
        s = s.replace('/', "\\");
    }
    s
}

impl TreeEdits {
    pub fn new(local: bool) -> Self {
        Self { local, ..Default::default() }
    }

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
        let fold_exact = self.local && !cfg!(target_os = "linux");
        let fold_inside = self.local && cfg!(windows);
        self.exact_paths.insert(norm_key(path, self.local, fold_exact));
        self.inside_dirs.insert(norm_key(path, self.local, fold_inside));
        true
    }

    /// Records that what was inside folder `id` was deleted, freeing `size` bytes. `ids` is
    /// `id` and the folders above it.
    pub fn forget_contents(&mut self, id: usize, ids: &[usize], path: &str, size: i64, files: u64) {
        self.emptied.insert(id);
        self.shrink_all(ids, size, files);
        let fold_inside = self.local && cfg!(windows);
        self.inside_dirs.insert(norm_key(path, self.local, fold_inside));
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

    fn has_deleted_ancestor(&self, norm_p: &str) -> bool {
        if self.inside_dirs.is_empty() {
            return false;
        }
        let local = self.local;
        let bytes = norm_p.as_bytes();
        // Root prefixes: "/" on POSIX or "x:\\" on Windows.
        if !local || !cfg!(windows) {
            if norm_p.starts_with('/') && norm_p.len() > 1 && self.inside_dirs.contains("/") {
                return true;
            }
        } else if bytes.len() > 3 && bytes[1] == b':' && bytes[2] == b'\\' {
            if self.inside_dirs.contains(&norm_p[..3]) {
                return true;
            }
        }
        let sep = if local && cfg!(windows) { b'\\' } else { b'/' };
        for (i, &b) in bytes.iter().enumerate() {
            if b == sep && i > 0 {
                let prefix = trim_sep(&norm_p[..i], local);
                if prefix.len() < norm_p.len() && self.inside_dirs.contains(prefix) {
                    return true;
                }
            }
        }
        false
    }

    /// Leaves deleted items out of search results in O(hits * path_depth) time.
    pub fn filter_hits(&self, r: &mut QueryResult, join: impl Fn(&str, &str) -> String) {
        if self.is_empty() {
            return;
        }
        let fold_exact = self.local && !cfg!(target_os = "linux");
        let fold_inside = self.local && cfg!(windows);
        let mut total = r.total as i64;
        let mut size = r.total_size;
        r.hits.retain(|h| {
            let full = join(&h.path, &h.name);
            let exact = norm_key(&full, self.local, fold_exact);
            if self.exact_paths.contains(&exact) {
                total -= 1;
                size -= h.size;
                return false;
            }
            let gone_inside = if fold_exact == fold_inside {
                self.has_deleted_ancestor(&exact)
            } else {
                let inside = norm_key(&full, self.local, fold_inside);
                self.has_deleted_ancestor(&inside)
            };
            if gone_inside {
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
