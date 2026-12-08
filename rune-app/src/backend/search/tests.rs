//! Ports of `internal/search/search_test.go` and `live_test.go`.

use super::*;
use std::sync::atomic::AtomicBool;

/// sample builds:
///
///   /data (0)
///     Videos (1): Holiday 2024.mp4, holiday-notes.txt, clip.MKV
///     Photos (2): IMG_0001.JPG, Hollow Knight.png
///     src (3): HolidayPlanner.go, main.go
///     report.pdf
///     holiday (4)
fn sample() -> Index {
    let mut b = Builder::new(0, 0);
    b.add("/data", -1, 0, true, 0);
    b.add("Videos", 0, 3_300, true, 1);
    b.add("Holiday 2024.mp4", 1, 3_000, false, 0);
    b.add("holiday-notes.txt", 1, 100, false, 0);
    b.add("clip.MKV", 1, 200, false, 0);
    b.add("Photos", 0, 700, true, 2);
    b.add("IMG_0001.JPG", 2, 500, false, 0);
    b.add("Hollow Knight.png", 2, 200, false, 0);
    b.add("src", 0, 90, true, 3);
    b.add("HolidayPlanner.go", 3, 60, false, 0);
    b.add("main.go", 3, 30, false, 0);
    b.add("report.pdf", 0, 400, false, 0);
    b.add("holiday", 0, 0, true, 4);
    b.finish()
}

/// Go's path.Join for the tests: join with '/' and clean.
fn posix_join(n: &[String]) -> String {
    crate::backend::tree_store::posix_join(n)
}

fn run(x: &Index, q: Query) -> QueryResult {
    x.search(&q, None, &posix_join).unwrap()
}

fn names(r: &QueryResult) -> Vec<String> {
    r.hits.iter().map(|h| h.name.clone()).collect()
}

fn q(text: &str) -> Query {
    Query { text: text.into(), ..Default::default() }
}

#[test]
fn fuzzy_ranking() {
    let x = sample();
    let r = run(&x, q("holiday"));
    let got = names(&r);
    // Whole-word matches come before scattered ones such as "Hollow Knight".
    assert!(got.len() >= 4 && got[0] == "holiday", "best match first: {got:?}");
    for n in &got {
        assert!(n != "main.go" && n != "report.pdf", "{n} should not match holiday: {got:?}");
    }
    assert_eq!(r.total, got.len());
    // Letters in order, with gaps, still match; word starts score higher than middles.
    let got = names(&run(&x, q("hp")));
    assert_eq!(got.first().map(String::as_str), Some("HolidayPlanner.go"), "camel case initials: {got:?}");
    // Every word must match.
    assert_eq!(names(&run(&x, q("holiday txt"))), vec!["holiday-notes.txt"]);
    assert!(names(&run(&x, q("zzz"))).is_empty());
}

#[test]
fn paths_and_matches() {
    let x = sample();
    let r = run(&x, q("img"));
    assert_eq!(r.hits.len(), 1, "{:?}", names(&r));
    let h = &r.hits[0];
    assert_eq!((h.path.as_str(), h.parent, h.dir, h.size), ("/data/Photos", 2, false, 500));
    assert_eq!(h.matched, vec![0, 1, 2]);
    let r = run(&x, Query { text: "videos".into(), kind: "folders".into(), ..Default::default() });
    assert_eq!(r.hits.len(), 1);
    assert!(r.hits[0].dir);
    assert_eq!(r.hits[0].id, 1);
    assert_eq!(r.hits[0].path, "/data");
}

#[test]
fn filters() {
    let x = sample();
    let kind = |k: &str| Query { kind: k.into(), ..Default::default() };
    let exts = |e: &[&str]| Query { exts: e.iter().map(|s| s.to_string()).collect(), ..Default::default() };
    let cases: Vec<(Query, Vec<&str>)> = vec![
        // With nothing typed, the largest files are listed, not folders.
        (
            Query::default(),
            vec![
                "Holiday 2024.mp4",
                "IMG_0001.JPG",
                "report.pdf",
                "clip.MKV",
                "Hollow Knight.png",
                "holiday-notes.txt",
                "HolidayPlanner.go",
                "main.go",
            ],
        ),
        (kind("videos"), vec!["Holiday 2024.mp4", "clip.MKV"]),
        (kind("images"), vec!["IMG_0001.JPG", "Hollow Knight.png"]),
        (kind("documents"), vec!["report.pdf", "holiday-notes.txt"]),
        (kind("folders"), vec!["Videos", "Photos", "src", "holiday"]),
        (exts(&[".GO"]), vec!["HolidayPlanner.go", "main.go"]),
        (exts(&["mkv", "pdf"]), vec!["report.pdf", "clip.MKV"]),
        (
            Query { text: "holi".into(), kind: "videos".into(), ..Default::default() },
            vec!["Holiday 2024.mp4"],
        ),
        (
            Query { text: "holi".into(), sort: "size".into(), ..Default::default() },
            vec!["Holiday 2024.mp4", "Hollow Knight.png", "holiday-notes.txt", "HolidayPlanner.go", "holiday"],
        ),
        (kind("nonsense"), vec![]),
    ];
    for (query, want) in cases {
        assert_eq!(names(&run(&x, query.clone())), want, "{query:?}");
    }
    let r = run(&x, Query { kind: "videos".into(), limit: 1, ..Default::default() });
    assert_eq!((r.hits.len(), r.total, r.total_size), (1, 2, 3_200));
    // An empty query with no filter lists only files, and says so.
    assert!(run(&x, Query::default()).files);
    assert!(!run(&x, kind("videos")).files);
}

#[test]
fn limits() {
    let x = big(20_000);
    assert_eq!(run(&x, Query::default()).hits.len(), DEFAULT_LIMIT);
    assert_eq!(run(&x, Query { limit: 100_000, ..Default::default() }).hits.len(), MAX_LIMIT);
}

#[test]
fn types() {
    let ty = sample().types(3);
    assert_eq!(ty.len(), 3);
    assert_eq!((ty[0].ext.as_str(), ty[0].kind.as_str(), ty[0].files, ty[0].size), ("mp4", "videos", 1, 3000));
    let mut b = Builder::new(0, 0);
    b.add("/", -1, 0, true, 0);
    b.add("a.JPG", 0, 1, false, 0);
    b.add("b.jpg", 0, 2, false, 0);
    let ty = b.finish().types(0);
    assert_eq!(ty.len(), 1, "extensions differing in case are one type: {ty:?}");
    assert_eq!((ty[0].ext.as_str(), ty[0].files, ty[0].size), ("jpg", 2, 3));
    // A query with types returns the facet list, largest first.
    let r = run(&sample(), Query { types: true, ..Default::default() });
    assert_eq!(r.types[0].ext, "mp4");
    assert!(r.types.windows(2).all(|w| w[0].size >= w[1].size));
}

#[test]
fn kind_lists_match_go() {
    for (name, k) in [
        ("a.jpe", Kind::Image),
        ("a.JXL", Kind::Image),
        ("a.raf", Kind::Image),
        ("a.divx", Kind::Video),
        ("a.ts", Kind::Other),
        ("a.ape", Kind::Audio),
        ("a.tex", Kind::Document),
        ("a.json", Kind::Other),
        ("a.lzma", Kind::Archive),
        (".zip", Kind::Other),
        ("a.verylongextension", Kind::Other),
    ] {
        assert_eq!(kind_of(name.as_bytes()), k, "{name}");
    }
    assert_eq!(ext("Photo.JPEG"), "jpeg");
    assert_eq!(ext(".bashrc"), "");
}

#[test]
fn unicode() {
    let mut b = Builder::new(0, 0);
    b.add("/", -1, 0, true, 0);
    b.add("Ölbild ÄRGER.png", 0, 10, false, 0);
    b.add("données.txt", 0, 5, false, 0);
    let x = b.finish();
    let r = run(&x, q("är"));
    assert_eq!(names(&r), vec!["Ölbild ÄRGER.png"]);
    assert_eq!(r.hits[0].matched, vec![7, 8]);
    let r = run(&x, q("donn"));
    assert_eq!(r.hits.len(), 1);
    assert_eq!(r.hits[0].matched, vec![0, 1, 2, 3]);
    let r = run(&x, q("ées"));
    assert_eq!(r.hits.len(), 1);
    assert_eq!(r.hits[0].matched, vec![4, 5, 6]);
}

#[test]
fn save_and_read() {
    let x = sample();
    let mut buf = Vec::new();
    x.save(&mut buf).unwrap();
    let y = read_index(&buf[..]).unwrap();
    assert_eq!(*x.data.read().unwrap(), *y.data.read().unwrap());
    assert_eq!(*x.types.lock().unwrap(), *y.types.lock().unwrap());
    assert_eq!(x.live, y.live);
    for cut in (0..buf.len()).step_by(7) {
        assert!(read_index(&buf[..cut]).is_err(), "truncated at {cut}: no error");
    }
}

#[test]
fn cancel() {
    let stop = AtomicBool::new(true);
    let r = big(1 << 16).search(&q("a"), Some(&stop), &|_| String::new());
    assert_eq!(r.unwrap_err(), CANCELLED);
}

fn big(n: usize) -> Index {
    let words = ["report", "holiday", "invoice", "node_modules", "package", "index", "photo", "backup", "Screenshot", "readme"];
    let exts = [".js", ".ts", ".json", ".png", ".mp4", ".pdf", ".dll", ".txt", "", ".go"];
    let mut b = Builder::new(n, n * 24);
    b.add("C:\\", -1, 0, true, 0);
    let mut dirs = 1usize;
    for i in 1..n {
        let parent = (i * 7919) % dirs;
        if i % 10 == 0 {
            b.add(&format!("{}-{}", words[i % words.len()], i), parent as i64, 0, true, dirs);
            dirs += 1;
            continue;
        }
        b.add(
            &format!("{} {} {}{}", words[i % words.len()], words[(i / 7) % words.len()], i, exts[(i / 3) % exts.len()]),
            parent as i64,
            i as i64,
            false,
            0,
        );
    }
    b.finish()
}

/// Search of a million entries must stay well under 100 ms. Run in release:
/// `cargo test --release search_speed -- --ignored --nocapture`.
#[test]
#[ignore]
fn search_speed() {
    let x = big(1_000_000);
    for query in [
        q("hol"),
        q("screenshot photo 99"),
        q("zzzq"),
        Query { kind: "videos".into(), ..Default::default() },
        Query::default(),
        Query { text: "rep".into(), types: true, ..Default::default() },
    ] {
        let _ = run(&x, query.clone());
        let t = std::time::Instant::now();
        let runs = 10;
        for _ in 0..runs {
            run(&x, query.clone());
        }
        let avg = t.elapsed() / runs;
        println!("{query:?}: {avg:?}");
        assert!(avg < std::time::Duration::from_millis(100), "{query:?} took {avg:?}");
    }
}

// --- live index ---

/// A drive as an NTFS index holds it, with record numbers as slots:
///
///   C:\ (5): Users (40): Ann (41): song.mp3, Holiday.mp4
///            notes.txt (60)
fn live_sample() -> Index {
    let x = Index::new_live();
    x.update(|u| {
        u.set(5, "C:\\", -1, 0, true);
        u.set(40, "Users", 5, 0, true);
        u.set(41, "Ann", 40, 0, true);
        u.set(50, "song.mp3", 41, 300, false);
        u.set(51, "Holiday.mp4", 41, 900, false);
        u.set(60, "notes.txt", 5, 10, false);
    });
    x
}

fn win_join(names: &[String]) -> String {
    if names.is_empty() {
        return String::new();
    }
    format!("{}\\{}", names[0].trim_end_matches('\\'), names[1..].join("\\"))
}

fn live_run(x: &Index, q: Query) -> QueryResult {
    x.search(&q, None, &win_join).unwrap()
}

#[test]
fn live_index_changes() {
    let x = live_sample();
    assert_eq!(x.len(), 6);
    let r = live_run(&x, q("holiday"));
    assert_eq!(r.hits.len(), 1);
    assert_eq!((r.hits[0].path.as_str(), r.hits[0].parent), ("C:\\Users\\Ann", 41));
    let r = live_run(&x, Query { text: "ann".into(), kind: "folders".into(), ..Default::default() });
    assert_eq!(r.hits.len(), 1);
    assert_eq!((r.hits[0].id, r.hits[0].path.as_str()), (41, "C:\\Users"));
    // A rename, a move, a size change and a delete.
    x.update(|u| {
        u.set(51, "Beach.mp4", 5, 900, false);
        u.set_size(50, 1234);
        u.remove(60);
        let (p, ok) = u.path(50);
        assert!(ok);
        assert_eq!(p.join("|"), "C:\\|Users|Ann|song.mp3");
    });
    assert!(live_run(&x, q("holiday")).hits.is_empty());
    let r = live_run(&x, q("beach"));
    assert_eq!(r.hits.len(), 1);
    assert_eq!(r.hits[0].path, "C:\\");
    let r = live_run(&x, Query::default());
    assert_eq!(names(&r), vec!["song.mp3", "Beach.mp4"]);
    assert_eq!(r.hits[0].size, 1234);
    let ty = x.types(0);
    assert_eq!(ty.len(), 2, "types are recounted: {ty:?}");
    assert_eq!((ty[0].ext.as_str(), ty[0].size), ("mp3", 1234));
    assert_eq!(x.len(), 5);
    // A removed folder leaves what is inside it without a full path, which must not panic.
    x.update(|u| u.remove(40));
    assert!(x.search(&q("song"), None, &win_join).is_ok());
}

#[test]
fn live_index_compacts_and_saves() {
    let x = live_sample();
    let long = "x".repeat(60000);
    for i in 0..40u8 {
        x.update(|u| u.set(70, &format!("{long}{}", (b'a' + i % 26) as char), 5, i as i64, false));
    }
    assert!(x.data.read().unwrap().names.len() <= 4 << 20);
    let mut buf = Vec::new();
    x.save(&mut buf).unwrap();
    let y = read_index(&buf[..]).unwrap();
    assert!(y.is_live());
    assert_eq!(y.len(), x.len());
    for query in [
        q("song"),
        Query { kind: "videos".into(), ..Default::default() },
        Query::default(),
        Query { text: "users".into(), kind: "folders".into(), ..Default::default() },
    ] {
        assert_eq!(live_run(&x, query.clone()), live_run(&y, query.clone()), "{query:?}");
    }
    // Changes go on after reading back.
    y.update(|u| u.set(80, "new.pdf", 41, 5, false));
    let r = live_run(&y, q("new"));
    assert_eq!(r.hits.len(), 1);
    assert_eq!(r.hits[0].path, "C:\\Users\\Ann");
    for cut in (0..buf.len()).step_by(101) {
        assert!(read_index(&buf[..cut]).is_err(), "truncated at {cut}: no error");
    }
}

#[test]
fn search_all_merges_drives() {
    let c = live_sample();
    let d = Index::new_live();
    d.update(|u| {
        u.set(5, "D:\\", -1, 0, true);
        u.set(20, "Holiday 2.mp4", 5, 5000, false);
        u.set(21, "doc.txt", 5, 1, false);
    });
    let scan = sample();
    let sources = [
        Source { index: &c, join: &win_join },
        Source { index: &d, join: &win_join },
        Source { index: &scan, join: &posix_join },
    ];
    let r = search_all(&Query { kind: "videos".into(), types: true, ..Default::default() }, &sources, None).unwrap();
    assert_eq!(names(&r), vec!["Holiday 2.mp4", "Holiday 2024.mp4", "Holiday.mp4", "clip.MKV"]);
    assert_eq!((r.total, r.total_size, r.hits[0].path.as_str()), (4, 5000 + 3000 + 900 + 200, "D:\\"));
    assert_eq!((r.types[0].ext.as_str(), r.types[0].files, r.types[0].size), ("mp4", 3, 8900));
    let r = search_all(&Query { text: "holiday".into(), limit: 2, ..Default::default() }, &sources, None).unwrap();
    assert!(r.hits.len() == 2 && r.total >= 5, "{r:?}");
}

#[test]
fn json_shapes_match_go() {
    let r = run(&sample(), q("img"));
    let j = serde_json::to_string(&r).unwrap();
    assert_eq!(
        j,
        r#"{"hits":[{"name":"IMG_0001.JPG","path":"/data/Photos","size":500,"parent":2,"match":[0,1,2]}],"total":1,"totalSize":500,"sort":"match"}"#
    );
    let back: Query = serde_json::from_str(r#"{"text":"a","kind":"videos","exts":["mp4"],"limit":5,"types":true}"#).unwrap();
    assert_eq!((back.kind.as_str(), back.limit, back.types), ("videos", 5, true));
    assert_eq!(serde_json::to_string(&Query { text: "x".into(), ..Default::default() }).unwrap(), r#"{"text":"x"}"#);
}

#[test]
fn legacy_search_tree_uses_go_rules() {
    let mut t = ScanTree::new_root("/data".into(), "/data".into(), false);
    let v = t.add_node(0, "Videos".into(), "/data/Videos".into(), 0, true, false);
    t.add_node(v, "Holiday 2024.mp4".into(), "/data/Videos/Holiday 2024.mp4".into(), 3000, false, false);
    t.add_node(v, "clip.ts".into(), "/data/Videos/clip.ts".into(), 200, false, false);
    t.add_node(0, "holiday".into(), "/data/holiday".into(), 0, true, false);
    t.finalize();
    let r = search_tree(&t, "holiday", SearchKind::All, "", SearchSort::BestMatch, 0);
    assert_eq!(r.hits[0].name, "holiday");
    assert_eq!(r.total_matched, 2);
    // .ts is not a video, and an empty query lists files only.
    let r = search_tree(&t, "", SearchKind::Videos, "", SearchSort::BestMatch, 0);
    assert_eq!(r.hits.iter().map(|h| h.name.as_str()).collect::<Vec<_>>(), vec!["Holiday 2024.mp4"]);
    let r = search_tree(&t, "", SearchKind::All, "", SearchSort::BestMatch, 0);
    assert!(r.hits.iter().all(|h| !h.is_dir));
    let r = search_tree(&t, "", SearchKind::All, "mp4, ts", SearchSort::BestMatch, 0);
    assert_eq!(r.total_matched, 2);
}
