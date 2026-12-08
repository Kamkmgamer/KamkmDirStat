//! The results of a finished scan, as the Storage view reads them.
//!
//! [`ScanResults`] hides where a scan is kept. Every variant answers the same questions:
//! the view of a folder, its trail and path, an entry by folder and name, a search, the
//! largest file types, the totals, and removing what was deleted. The folder list, the map,
//! the breadcrumb, search, menus and deletes only go through these methods, so another kind
//! of results (a scan kept on an SSH server and searched there, say) is added as a new
//! variant without touching the view code.
//!
//! All methods take `&self` and are safe to call from worker threads; the UI keeps the
//! results in an `Arc` and hands clones to the threads that load views and search.

use crate::backend::dirview::View;
use crate::backend::remote::RemoteTree;
use crate::backend::search::{Query, QueryResult, TypeStat};
use crate::backend::tree::ScanTree;
use crate::backend::tree_store::{StoreItem, TreeStore};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// The results of one scan. See the module documentation.
pub enum ScanResults {
    /// A scan whose tree was moved to a cache file on this computer ([`TreeStore`]): every
    /// local scan, and demo data.
    Stored(TreeStore),
    /// A scan of an SSH server ([`RemoteTree`]): a report kept on the server and asked for
    /// folder by folder, or a streamed scan held here (in memory while it runs, then in a
    /// cache file). Its files are never deleted from here.
    Remote(Arc<RemoteTree>),
}

impl ScanResults {
    /// Moves a finished scan into a [`TreeStore`] in the app's scan cache folder. Drop the
    /// tree afterwards to free its memory.
    pub fn store(tree: &ScanTree) -> Result<ScanResults, String> {
        TreeStore::from_tree(tree).map(ScanResults::Stored)
    }

    /// As [`ScanResults::store`], with the cache files in `dir` (demo data and tests).
    pub fn store_in(tree: &ScanTree, dir: &Path) -> Result<ScanResults, String> {
        TreeStore::from_tree_in(tree, dir).map(ScanResults::Stored)
    }

    /// One folder: its largest entries and the treemap of what is beneath it.
    pub fn view(&self, id: usize) -> Result<View, String> {
        match self {
            ScanResults::Stored(t) => t.view(id),
            ScanResults::Remote(t) => t.view(id),
        }
    }


    /// The path of folder `id` on the scanned machine.
    pub fn path(&self, id: usize) -> Result<String, String> {
        match self {
            ScanResults::Stored(t) => t.path(id),
            ScanResults::Remote(t) => t.path(id),
        }
    }

    /// Folder `dir` itself (empty `name`) or the entry `name` in it.
    pub fn item(&self, dir: usize, name: &str) -> Result<StoreItem, String> {
        match self {
            ScanResults::Stored(t) => t.item(dir, name),
            ScanResults::Remote(t) => t.item(dir, name),
        }
    }

    /// Searches every entry. Setting `cancel` stops the search.
    pub fn search(&self, q: &Query, cancel: Option<&AtomicBool>) -> Result<QueryResult, String> {
        match self {
            ScanResults::Stored(t) => t.search(q, cancel),
            ScanResults::Remote(t) => t.search(q, cancel),
        }
    }

    /// The extensions of the scan's files, largest total first, at most `limit`.
    pub fn types(&self, limit: usize) -> Result<Vec<TypeStat>, String> {
        match self {
            ScanResults::Stored(t) => t.types(limit),
            ScanResults::Remote(t) => t.types(limit),
        }
    }

    /// Takes the entry `name` of folder `dir` out of the results after it was deleted.
    pub fn remove(&self, dir: usize, name: &str) -> Result<StoreItem, String> {
        match self {
            ScanResults::Stored(t) => t.remove(dir, name),
            // Deleting is never allowed on servers.
            ScanResults::Remote(t) => t.remove(dir, name),
        }
    }


    /// Whether the scan is of this computer, whose files can be opened and deleted.
    pub fn is_local(&self) -> bool {
        match self {
            ScanResults::Stored(t) => t.is_local(),
            ScanResults::Remote(_) => false,
        }
    }

    /// The character that ends folder names in the map's labels.
    pub fn separator(&self) -> char {
        if self.is_local() && cfg!(windows) { '\\' } else { '/' }
    }

    /// Frees the results: cache files are deleted and later calls fail.
    pub fn close(&self) {
        match self {
            ScanResults::Stored(t) => t.close(),
            ScanResults::Remote(t) => t.close(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_results_answer_views_paths_and_searches() {
        let sep = std::path::MAIN_SEPARATOR;
        let root = if cfg!(windows) { "C:\\".to_string() } else { "/".to_string() };
        let mut t = ScanTree::new_root(root.clone(), root.clone(), true);
        let d = t.add_node(0, "docs".into(), format!("{root}docs"), 0, true, false);
        t.add_node(d, "a.txt".into(), format!("{root}docs{sep}a.txt"), 10, false, false);
        t.add_node(0, "b.mp4".into(), format!("{root}b.mp4"), 30, false, false);
        t.finalize();
        let dir = std::env::temp_dir().join(format!("kds-results-test-{}", std::process::id()));
        let r = ScanResults::store_in(&t, &dir).unwrap();
        assert!(r.is_local());
        { let v = r.view(0).unwrap(); assert_eq!((v.size as u64, v.files as u64), (40, 2)); }
        let v = r.view(0).unwrap();
        assert_eq!(v.entries[0].name, "b.mp4");
        let docs = v.entries.iter().find(|e| e.directory).unwrap().id;
        assert_eq!(r.path(docs).unwrap(), format!("{root}docs"));
        assert_eq!(r.item(docs, "a.txt").unwrap().path, format!("{root}docs{sep}a.txt"));
        let hits = r.search(&Query { text: "atx".into(), ..Default::default() }, None).unwrap();
        assert_eq!(hits.hits[0].name, "a.txt");
        r.remove(docs, "a.txt").unwrap();
        { let v = r.view(0).unwrap(); assert_eq!((v.size as u64, v.files as u64), (30, 1)); }
        r.close();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn remote_results_answer_views_and_refuse_deletes() {
        let tree = RemoteTree::new("/srv");
        tree.with_live(|l| {
            let d = l.add_child(0, "data".into(), true, 0);
            l.add_child(d, "a.mp4".into(), false, 100);
            l.add_child(0, "b.txt".into(), false, 40);
        });
        let r = ScanResults::Remote(tree.clone());
        assert!(!r.is_local());
        assert_eq!(r.separator(), '/');
        let v = r.view(0).unwrap();
        assert_eq!((v.size, v.files as u64), (140, 2));
        let data = v.entries.iter().find(|e| e.directory).unwrap().id;
        assert_eq!(r.path(data).unwrap(), "/srv/data");
        assert_eq!(r.item(data, "a.mp4").unwrap().path, "/srv/data/a.mp4");
        assert_eq!(r.remove(data, "a.mp4").unwrap_err(), crate::backend::remote::DELETE_NOT_ALLOWED);
        assert_eq!(r.search(&Query::default(), None).unwrap_err(), "Search is available when the scan finishes.");
        r.close();
        assert!(r.view(0).is_err());
    }
}
