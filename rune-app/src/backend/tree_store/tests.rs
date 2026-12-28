//! Ports of `tree_disk_test.go`, `tree_search_test.go`, the view tests of `tree_test.go`
//! and the behaviour of `tree_edits.go`.

use super::*;
use crate::backend::dirview::{ENTRY_LIMIT, MAP_DETAIL, MAP_NODE_LIMIT, MapNode};
use std::sync::atomic::{AtomicU64, Ordering};

/// A folder under the system's temporary folder, deleted when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "kds-store-test-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn add(t: &mut ScanTree, parent: usize, name: &str, size: u64, dir: bool) -> usize {
    t.add_node_str(parent, name, "", size, dir, false)
}

fn all_views(t: &ScanTree) -> Vec<View> {
    let ids = scan_folder_ids(t);
    let folders = folders_in_order(&ids);
    folders.iter().map(|&n| scan_view(t, &ids, n).unwrap()).collect()
}

#[test]
fn moving_to_disk_keeps_views() {
    let cache = TempDir::new();
    let mut t = ScanTree::new_root("/data".into(), "/data".into(), false);
    let mut marked = 0;
    for i in 0..30u64 {
        let d = add(&mut t, 0, &format!("dir {i}"), 0, true);
        for j in 0..40u64 {
            let sub = add(&mut t, d, &format!("sub {j}"), 0, true);
            if i == 1 && j == 1 {
                marked = sub;
            }
            for k in 0..5u64 {
                add(&mut t, sub, &format!("file\n{k}"), (i + 1) * (j + 1) * (k + 1) * 1000, false);
            }
        }
        add(&mut t, d, "zero", 0, false);
    }
    t.set_incomplete(marked, true);
    t.finalize();
    let want = all_views(&t);
    assert!(want[0].incomplete, "incomplete reaches the root");

    let store = TreeStore::from_tree_in(&t, &cache.0).unwrap();
    drop(t);
    assert_eq!(store.folders(), want.len());
    for (id, w) in want.iter().enumerate() {
        assert_eq!(&store.view(id).unwrap(), w, "view {id} differs after moving to disk");
    }
    assert_eq!(store.view(want.len()).unwrap_err(), FOLDER_GONE);
    let (cache_file, index_file) = (store.cache_file().unwrap(), store.index_file().unwrap());
    assert!(cache_file.starts_with(&cache.0) && cache_file.extension().unwrap() == "scan");
    assert!(index_file.exists() && index_file.extension().unwrap() == "idx");
    store.close();
    assert!(!cache_file.exists(), "cache file not removed");
    assert!(!index_file.exists(), "index file not removed");
    assert!(store.view(0).is_err());
    assert_eq!(store.search(&Query::default(), None).unwrap_err(), NO_LONGER_AVAILABLE);
}

#[test]
fn dropping_the_store_removes_its_files() {
    let cache = TempDir::new();
    let mut t = ScanTree::new_root("/d".into(), "/d".into(), false);
    add(&mut t, 0, "a", 1, false);
    t.finalize();
    let store = TreeStore::from_tree_in(&t, &cache.0).unwrap();
    let files = [store.cache_file().unwrap(), store.index_file().unwrap()];
    drop(store);
    assert!(files.iter().all(|f| !f.exists()));
}

#[test]
fn view_limits_entries_and_map() {
    let cache = TempDir::new();
    let mut t = ScanTree::new_root("/".into(), "".into(), false);
    let big = add(&mut t, 0, "big", 0, true);
    add(&mut t, big, "huge.img", 1 << 30, false);
    for i in 0..700 {
        add(&mut t, 0, &format!("small-{i:03}"), 1, false);
    }
    t.finalize();
    let store = TreeStore::from_tree_in(&t, &cache.0).unwrap();
    let big_id = scan_folder_ids(&t)[big] as usize;
    let v = store.view(0).unwrap();
    assert_eq!((v.entries.len(), v.more_count, v.items), (ENTRY_LIMIT, 701 - ENTRY_LIMIT, 701));
    assert_eq!((v.entries[0].name.as_str(), v.entries[0].directory, v.entries[0].id), ("big", true, big_id));
    let m = v.map.as_ref().unwrap();
    assert_eq!((m.c.len(), m.o, m.c[0].i, m.c[0].c.len()), (1, 700, big_id, 1));
    let sub = store.view(big_id).unwrap();
    assert_eq!(sub.trail.len(), 2);
    assert_eq!((sub.trail[0].id, sub.trail[1].name.as_str()), (0, "big"));
    assert!(store.view(99).is_err());
}

#[test]
fn map_node_budget() {
    // 4000 chains of three folders and one file: every entry is exactly at the detail
    // threshold, so only the node budget stops the map from growing to 16000 nodes.
    let cache = TempDir::new();
    let mut t = ScanTree::new_root("/".into(), "".into(), false);
    for i in 0..MAP_DETAIL {
        let a = add(&mut t, 0, &format!("a{i:04}"), 0, true);
        let b = add(&mut t, a, "b", 0, true);
        let c = add(&mut t, b, "c", 0, true);
        add(&mut t, c, "file", 1000, false);
    }
    t.finalize();
    let store = TreeStore::from_tree_in(&t, &cache.0).unwrap();
    let v = store.view(0).unwrap();
    fn walk(m: &MapNode, nodes: &mut usize, other: &mut i64) {
        *other += m.o;
        for c in &m.c {
            *nodes += 1;
            walk(c, nodes, other);
        }
    }
    let (mut nodes, mut other) = (0, 0);
    walk(v.map.as_ref().unwrap(), &mut nodes, &mut other);
    assert_eq!((nodes, other), (MAP_NODE_LIMIT, MAP_DETAIL * 1000));
}

/// A local scan of a folder: Videos/Holiday 2024.mp4, Videos/clip.mkv, Docs/report.pdf,
/// setup.exe, with each file's size the length of its relative path.
fn local_tree(root: &Path) -> ScanTree {
    let root_s = root.to_string_lossy().to_string();
    let mut t = ScanTree::new_root(root_s.clone(), root_s, true);
    let videos = t.add_node(0, "Videos".into(), String::new(), 0, true, false);
    let docs = t.add_node(0, "Docs".into(), String::new(), 0, true, false);
    for (parent, name, rel) in [
        (videos, "Holiday 2024.mp4", "Videos/Holiday 2024.mp4"),
        (videos, "clip.mkv", "Videos/clip.mkv"),
        (docs, "report.pdf", "Docs/report.pdf"),
        (0, "setup.exe", "setup.exe"),
    ] {
        t.add_node(parent, name.into(), String::new(), rel.len() as u64, false, false);
    }
    t.finalize();
    t
}

fn hit_names(r: &QueryResult) -> Vec<String> {
    r.hits.iter().map(|h| h.name.clone()).collect()
}

fn text(t: &str) -> Query {
    Query { text: t.into(), ..Default::default() }
}

// A local tree is searchable after it moves to its cache file and after the idle index
// leaves memory; items resolve to real paths throughout.
#[test]
fn search_and_items() {
    let cache = TempDir::new();
    let root = TempDir::new();
    let t = local_tree(&root.0);
    let store = TreeStore::from_tree_in(&t, &cache.0).unwrap();
    drop(t);
    let check = |stage: &str| {
        let r = store.search(&text("holiday"), None).unwrap();
        assert_eq!(r.hits.len(), 1, "{stage}: {r:?}");
        assert_eq!(r.hits[0].path, root.0.join("Videos").to_string_lossy(), "{stage}");
        let h = &r.hits[0];
        let it = store.item(h.parent, &h.name).unwrap();
        assert_eq!(it.path, root.0.join("Videos").join("Holiday 2024.mp4").to_string_lossy(), "{stage}");
        assert!(!it.dir);
        assert_eq!(it.size, "Videos/Holiday 2024.mp4".len() as i64);
        let r = store.search(&Query { kind: "videos".into(), ..Default::default() }, None).unwrap();
        assert_eq!(hit_names(&r), vec!["Holiday 2024.mp4", "clip.mkv"], "{stage}");
        let r = store.search(&Query { text: "docs".into(), kind: "folders".into(), ..Default::default() }, None).unwrap();
        assert_eq!(r.hits.len(), 1);
        assert!(r.hits[0].dir);
        let it = store.item(r.hits[0].id, "").unwrap();
        assert_eq!(it.path, root.0.join("Docs").to_string_lossy());
        assert!(it.dir);
        assert_eq!(store.path(r.hits[0].id).unwrap(), it.path);
        assert!(store.item(0, "missing.txt").is_err(), "{stage}: unknown names must not resolve");
        assert!(store.item(0, "..").is_err(), "{stage}: .. must not resolve");
        assert!(store.item(0, "a/b").is_err());
    };
    check("on disk");
    assert!(store.index_in_memory());

    store.set_index_idle(Duration::from_millis(50));
    let deadline = Instant::now() + Duration::from_secs(5);
    while store.index_in_memory() {
        assert!(Instant::now() < deadline, "idle index stayed in memory");
        std::thread::sleep(Duration::from_millis(10));
    }
    check("read back");
    assert!(store.index_in_memory());

    // A damaged index file is rebuilt from the cache file.
    store.set_index_idle(Duration::from_millis(20));
    while store.index_in_memory() {
        std::thread::sleep(Duration::from_millis(5));
    }
    let file = store.index_file().unwrap();
    fs::write(&file, b"garbage").unwrap();
    check("rebuilt");

    let file = store.index_file().unwrap();
    store.close();
    assert!(!file.exists(), "index file kept");
    assert!(store.search(&text("a"), None).is_err(), "closed tree searched");
}

#[test]
fn types_list_the_largest_extensions() {
    let cache = TempDir::new();
    let mut t = ScanTree::new_root("/d".into(), "/d".into(), false);
    add(&mut t, 0, "a.MP4", 500, false);
    add(&mut t, 0, "b.mp4", 500, false);
    add(&mut t, 0, "c.txt", 10, false);
    add(&mut t, 0, "Makefile", 3, false);
    t.finalize();
    let store = TreeStore::from_tree_in(&t, &cache.0).unwrap();
    let ty = store.types(crate::backend::search::TYPE_LIMIT).unwrap();
    let got: Vec<(&str, &str, u64, i64)> = ty.iter().map(|t| (t.ext.as_str(), t.kind.as_str(), t.files, t.size)).collect();
    assert_eq!(got, vec![("mp4", "videos", 2, 1000), ("txt", "documents", 1, 10), ("", "other", 1, 3)]);
}

/// /data: big (photos: a.jpg 3000, b.jpg 1000; notes.txt 500), c.bin 200
fn edit_tree() -> (ScanTree, usize, usize) {
    let mut t = ScanTree::new_root("/data".into(), "/data".into(), false);
    let big = add(&mut t, 0, "big", 0, true);
    let photos = add(&mut t, big, "photos", 0, true);
    add(&mut t, photos, "a.jpg", 3000, false);
    add(&mut t, photos, "b.jpg", 1000, false);
    add(&mut t, big, "notes.txt", 500, false);
    add(&mut t, 0, "c.bin", 200, false);
    t.finalize();
    (t, big, photos)
}

#[test]
fn deleted_items_leave_views_map_and_search() {
    let cache = TempDir::new();
    let (t, big, photos) = edit_tree();
    let ids = scan_folder_ids(&t);
    let (big, photos) = (ids[big] as usize, ids[photos] as usize);
    let store = TreeStore::from_tree_in(&t, &cache.0).unwrap();
    assert_eq!(store.ancestors(photos), vec![photos, big, 0]);
    assert_eq!(store.totals(), (4700, 4));

    let gone = store.remove(photos, "a.jpg").unwrap();
    assert_eq!((gone.path.as_str(), gone.size, gone.files), ("/data/big/photos/a.jpg", 3000, 1));
    assert!(store.remove(photos, "a.jpg").is_err(), "removed twice");
    assert!(store.is_forgotten(photos, "a.jpg"));

    // The folders above it shrink at once.
    let v = store.view(0).unwrap();
    assert_eq!((v.size, v.files), (1700, 3));
    assert_eq!(v.entries[0].name, "big");
    assert_eq!((v.entries[0].size, v.entries[0].files), (1500, 2));
    let p = store.view(photos).unwrap();
    assert_eq!((p.size, p.files, p.items), (1000, 1, 1));
    assert_eq!(p.entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), vec!["b.jpg"]);
    // The map leaves it out and shrinks the folders holding it.
    let m = v.map.as_ref().unwrap();
    assert_eq!(m.s, 1700);
    let bigm = m.c.iter().find(|c| c.n == "big").unwrap();
    assert_eq!(bigm.s, 1500);
    let photosm = bigm.c.iter().find(|c| c.n == "photos").unwrap();
    assert_eq!((photosm.s, photosm.c.len()), (1000, 1));
    assert_eq!(store.totals(), (1700, 3));
    // Search leaves it out.
    let r = store.search(&Query { kind: "images".into(), ..Default::default() }, None).unwrap();
    assert_eq!(hit_names(&r), vec!["b.jpg"]);
    assert_eq!((r.total, r.total_size), (1, 1000));

    // A whole folder, by id: what is inside it leaves search too.
    let gone = store.remove_folder(big).unwrap();
    assert_eq!((gone.name.as_str(), gone.dir, gone.size), ("big", true, 4500));
    let v = store.view(0).unwrap();
    assert_eq!(v.entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), vec!["c.bin"]);
    assert_eq!(v.items, 1);
    assert!(store.search(&text("jpg"), None).unwrap().hits.is_empty());
    assert!(store.search(&text("notes"), None).unwrap().hits.is_empty());
    assert_eq!(hit_names(&store.search(&text("bin"), None).unwrap()), vec!["c.bin"]);
    assert!(store.remove_folder(0).is_err(), "the root cannot be removed");
}

#[test]
fn emptied_folders_keep_the_folder() {
    let cache = TempDir::new();
    let (t, _, photos) = edit_tree();
    let photos = scan_folder_ids(&t)[photos] as usize;
    let store = TreeStore::from_tree_in(&t, &cache.0).unwrap();
    store.forget_contents(photos, 4000, 2).unwrap();
    let p = store.view(photos).unwrap();
    assert!(p.entries.is_empty());
    assert_eq!((p.size, p.files, p.items), (0, 0, 0));
    assert!(p.map.as_ref().unwrap().c.is_empty());
    let v = store.view(0).unwrap();
    assert_eq!(v.size, 700);
    assert!(store.is_forgotten(photos, "anything"));
    // The emptied folder itself is still found; what was in it is not.
    let r = store.search(&Query { text: "photos".into(), ..Default::default() }, None).unwrap();
    assert_eq!(hit_names(&r), vec!["photos"]);
    assert!(store.search(&text("jpg"), None).unwrap().hits.is_empty());
}

#[test]
fn several_threads_read_at_once() {
    let cache = TempDir::new();
    let (t, _, photos) = edit_tree();
    let photos = scan_folder_ids(&t)[photos] as usize;
    let store = Arc::new(TreeStore::from_tree_in(&t, &cache.0).unwrap());
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let s = store.clone();
            std::thread::spawn(move || {
                for _ in 0..50 {
                    assert_eq!(s.view(if i % 2 == 0 { 0 } else { photos }).unwrap().trail[0].name, "/data");
                    assert!(!s.search(&text("jpg"), None).unwrap().hits.is_empty());
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
}

#[test]
fn stale_files_are_removed() {
    let dir = TempDir::new();
    let old = SystemTime::now() - Duration::from_secs(8 * 24 * 3600);
    for name in ["1-1-1.scan", "1-1-2.idx", "keep.txt", "2-2-2.scan"] {
        fs::write(dir.0.join(name), b"x").unwrap();
    }
    for name in ["1-1-1.scan", "1-1-2.idx", "keep.txt"] {
        File::options().write(true).open(dir.0.join(name)).unwrap().set_modified(old).unwrap();
    }
    remove_stale_scan_files(&dir.0);
    let mut left: Vec<String> = fs::read_dir(&dir.0).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    left.sort();
    assert_eq!(left, vec!["2-2-2.scan", "keep.txt"]);
}
use std::time::SystemTime;

#[test]
fn join_path_rules() {
    let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(join_path(&s(&["/srv", "a", "b.txt"]), false), "/srv/a/b.txt");
    assert_eq!(join_path(&s(&["/", "etc"]), false), "/etc");
    assert_eq!(posix_join(&s(&["a", "..", "..", "b"])), "../b");
    if cfg!(windows) {
        assert_eq!(join_path(&s(&["This PC", "D:\\", "Games", "x.iso"]), true), "D:\\Games\\x.iso");
        assert_eq!(join_path(&s(&["This PC", "C:\\"]), true), "C:\\");
        assert!(same_path("C:\\Users\\A", "c:\\users\\a\\", true));
        assert!(is_inside("C:\\Users\\a\\b.txt", "c:\\users", true));
        assert!(is_inside("C:\\x", "C:\\", true));
    } else {
        assert_eq!(join_path(&s(&["/home", "a"]), true), "/home/a");
    }
    assert!(is_inside("/a/b/c", "/a/b", false));
    assert!(!is_inside("/a/bc", "/a/b", false));
    assert!(!is_inside("/a/b", "/a/b", false));
    assert!(is_inside("/x", "/", false));
}

#[test]
fn folder_ids_follow_node_order() {
    let (mut t, big, photos) = edit_tree();
    let ids = scan_folder_ids(&t);
    assert_eq!((ids[0], ids[big], ids[photos]), (0, 1, 2));
    assert!(ids.iter().filter(|&&v| v == u32::MAX).count() == 4);
    t.mark_deleted(photos);
    let ids = scan_folder_ids(&t);
    assert_eq!((ids[big], ids[photos]), (1, u32::MAX));
}

#[test]
fn directory_own_size_is_not_counted_as_map_other() {
    // On Unix filesystems, directories carry their own block size (e.g. 4096 bytes),
    // so folder.size == own_size + sum(children). MapNode.o must only sum skipped children.
    let cache = TempDir::new();
    let mut t = ScanTree::new_root("/srv".into(), "/srv".into(), false);
    let sub = add(&mut t, 0, "big", 4096, true);
    let nested = add(&mut t, sub, "nested", 4096, true);
    add(&mut t, nested, "more.bin", 73_728, false);
    add(&mut t, sub, "large.bin", 503_808, false);
    add(&mut t, 0, "small.txt", 4096, false);
    t.finalize();

    let mem_views = all_views(&t);
    let store = TreeStore::from_tree_in(&t, &cache.0).unwrap();
    for (id, mem) in mem_views.iter().enumerate() {
        let disk = store.view(id).unwrap();
        assert_eq!(&disk, mem, "disk view {id} differs from mem view");
        let map = mem.map.as_ref().unwrap();
        assert_eq!(map.o, 0, "view {id} root map.o should be 0 when all children fit");
        for child in &map.c {
            assert_eq!(child.o, 0, "view {id} child {} map.o should be 0", child.n);
        }
    }
}
