//! Ported from `index_windows_test.go`, `service_windows_test.go` and
//! `real_windows_test.go`. Nothing here installs a service or opens a raw volume, except the
//! opt-in tests at the end.

use super::indexer::*;
use super::pipe::*;
use super::service::*;
use super::usn::*;
use super::{DriveState, IndexServiceReply, IndexServiceRequest, Status};
use crate::backend::fslist::TempDir;
use crate::backend::ntfs;
use crate::backend::search::{Index, Query, QueryResult};
use std::collections::HashMap;
use std::io::{self, Cursor, Read, Write};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn drive_search(idx: &Index, q: &Query) -> QueryResult {
    idx.search(q, None, &join_drive_path).unwrap()
}

fn hit_paths(r: &QueryResult) -> Vec<String> {
    let mut out: Vec<String> = r.hits.iter().map(|h| join_drive_path(&[h.path.clone(), h.name.clone()])).collect();
    out.sort();
    out
}

fn q(text: &str, kind: &str) -> Query {
    Query { text: text.into(), kind: kind.into(), ..Default::default() }
}

// ---------------------------------------------------------------------------------------
// index_windows_test.go

/// The table's entries become slots by record number; system files, links, orphans and
/// anything not beneath the root are left out.
#[test]
fn mft_to_index_keeps_what_is_beneath_the_root() {
    let mut m = ntfs::Index { entries: vec![ntfs::Entry::default(); 32], names: Vec::new(), damaged: 0 };
    let mut set = |r: usize, name: &str, parent: u32, pseq: u16, flags: u8, size: i64| {
        m.entries[r] = ntfs::Entry {
            parent,
            parent_seq: pseq,
            seq: r as u16,
            flags: ntfs::USED | ntfs::NAMED | flags,
            size,
            links: 0,
            ..Default::default()
        };
        m.set_name(r, name);
    };
    set(5, ".", 5, 5, ntfs::DIR, 0);
    set(11, "$Extend", 5, 5, ntfs::DIR, 0);
    set(16, "Users", 5, 5, ntfs::DIR, 0);
    set(17, "a.txt", 16, 16, 0, 10);
    set(18, "orphan.txt", 16, 99, 0, 10); // its folder's record was reused
    set(19, "Junction", 16, 16, ntfs::DIR | ntfs::LINK, 0);
    set(20, "inside-link.txt", 19, 19, 0, 10);
    set(21, "$UsnJrnl", 11, 11, 0, 10);
    set(22, "Deep", 16, 16, ntfs::DIR, 0);
    set(23, "movie.mp4", 22, 22, 0, 500);
    let idx = mft_to_index(&m, r"C:\");
    let r = drive_search(&idx, &Query::default());
    assert_eq!(hit_paths(&r), [r"C:\Users\Deep\movie.mp4", r"C:\Users\a.txt"]);
    let r = drive_search(&idx, &q("e", "folders"));
    assert_eq!(hit_paths(&r), [r"C:\Users", r"C:\Users\Deep"]);
}

const USN_CLOSE: u32 = 0x8000_0000;

fn usn_bytes(reference: u64, parent: u64, reason: u32, attrs: u32, name: &str) -> Vec<u8> {
    let units: Vec<u16> = name.encode_utf16().collect();
    let mut b = vec![0u8; 60 + 2 * units.len()];
    let len = b.len() as u32;
    b[0..4].copy_from_slice(&len.to_le_bytes());
    b[4..6].copy_from_slice(&2u16.to_le_bytes());
    b[8..16].copy_from_slice(&(reference | 7 << 48).to_le_bytes());
    b[16..24].copy_from_slice(&(parent | 3 << 48).to_le_bytes());
    b[40..44].copy_from_slice(&reason.to_le_bytes());
    b[52..56].copy_from_slice(&attrs.to_le_bytes());
    b[56..58].copy_from_slice(&((2 * units.len()) as u16).to_le_bytes());
    b[58..60].copy_from_slice(&60u16.to_le_bytes());
    for (i, u) in units.iter().enumerate() {
        b[60 + 2 * i..62 + 2 * i].copy_from_slice(&u.to_le_bytes());
    }
    b
}

/// Journal records create, rename, move and delete entries, and mark files whose size must
/// be read again.
#[test]
fn apply_usn_records_changes_the_index() {
    const ARCHIVE: u32 = 0x20;
    let mut raw = Vec::new();
    let mut add = |r: u64, p: u64, reason: u32, attrs: u32, name: &str| raw.extend(usn_bytes(r, p, reason, attrs, name));
    add(40, 5, USN_FILE_CREATE, FILE_ATTRIBUTE_DIRECTORY, "Projects");
    add(41, 40, USN_FILE_CREATE | USN_DATA_EXTEND, ARCHIVE, "draft.docx");
    add(42, 40, USN_FILE_CREATE, 0, "temp.tmp");
    add(41, 40, USN_RENAME_OLD_NAME, 0, "draft.docx");
    add(41, 5, USN_RENAME_NEW_NAME, 0, "final.docx"); // renamed and moved up
    add(42, 40, USN_FILE_DELETE | USN_CLOSE, 0, "temp.tmp");
    add(43, 999, USN_FILE_CREATE, 0, "elsewhere.txt"); // in a folder the index does not hold
    add(3, 5, USN_FILE_CREATE, 0, "$System");
    add(44, 40, USN_FILE_CREATE, FILE_ATTRIBUTE_REPARSE_POINT, "link");
    let records = parse_usn_records(&raw);
    assert_eq!(records.len(), 9, "parsed {records:?}");
    assert_eq!((records[4].name.as_str(), records[4].reference, records[4].parent), ("final.docx", 41, 5));

    let idx = Index::new_live();
    idx.update(|u| {
        u.set(5, r"C:\", -1, 0, true);
        u.set(30, "old.txt", 5, 7, false);
    });
    let mut need = HashMap::new();
    assert!(apply_usn_records(&idx, &records, &mut need), "no change reported");
    assert_eq!(
        hit_paths(&drive_search(&idx, &Query::default())),
        [r"C:\Projects\link", r"C:\final.docx", r"C:\old.txt"]
    );
    assert_eq!(need, HashMap::from([(41, false), (44, true)]));
    // Writing to a listed file asks for its size; its name stays.
    let mut need = HashMap::new();
    apply_usn_records(&idx, &parse_usn_records(&usn_bytes(30, 5, USN_DATA_OVERWRITE | USN_CLOSE, 0, "old.txt")), &mut need);
    assert_eq!(need, HashMap::from([(30, false)]));
}

/// Version 3 records (128-bit file ids) are read too, and damaged ones are skipped.
#[test]
fn parse_usn_v3_and_damaged_records() {
    let name: Vec<u16> = "big.iso".encode_utf16().collect();
    let mut b = vec![0u8; 76 + 2 * name.len()];
    let len = b.len() as u32;
    b[0..4].copy_from_slice(&len.to_le_bytes());
    b[4..6].copy_from_slice(&3u16.to_le_bytes());
    b[8..16].copy_from_slice(&(77u64 | 9 << 48).to_le_bytes());
    b[24..32].copy_from_slice(&(5u64 | 5 << 48).to_le_bytes());
    b[56..60].copy_from_slice(&USN_FILE_CREATE.to_le_bytes());
    b[68..72].copy_from_slice(&0x20u32.to_le_bytes());
    b[72..74].copy_from_slice(&((2 * name.len()) as u16).to_le_bytes());
    b[74..76].copy_from_slice(&76u16.to_le_bytes());
    for (i, u) in name.iter().enumerate() {
        b[76 + 2 * i..78 + 2 * i].copy_from_slice(&u.to_le_bytes());
    }
    let mut bad = usn_bytes(50, 5, USN_FILE_CREATE, 0, "x");
    bad[58..60].copy_from_slice(&200u16.to_le_bytes()); // the name lies outside the record
    let mut raw = b.clone();
    raw.extend(&bad);
    raw.extend(usn_bytes(51, 5, USN_FILE_CREATE, 0, "ok.txt"));
    raw.extend([1, 2, 3]); // a truncated tail
    let recs = parse_usn_records(&raw);
    assert_eq!(recs.len(), 2, "{recs:?}");
    assert_eq!(
        recs[0],
        UsnRecord { reference: 77, parent: 5, reason: USN_FILE_CREATE, attrs: 0x20, name: "big.iso".into() }
    );
    assert_eq!(recs[1].name, "ok.txt");
}

/// The journal id and next USN decide whether a saved live index carries on from the
/// journal or the file table is read again.
#[test]
fn journal_resume_bookkeeping() {
    let live = |journal, next| StoreState {
        idx: Some(Arc::new(Index::new_live())),
        mode: "live".into(),
        journal,
        next,
        ..Default::default()
    };
    let jd = UsnJournalData { id: 7, lowest_valid_usn: 1000, next_usn: 5000, ..Default::default() };
    assert!(can_resume(&live(7, 1000), &jd));
    assert!(can_resume(&live(7, 5000), &jd));
    assert!(!can_resume(&live(7, 999), &jd), "changes since then are gone from the journal");
    assert!(!can_resume(&live(7, 5001), &jd), "ahead of the journal");
    assert!(!can_resume(&live(8, 2000), &jd), "the journal was made again");
    let mut snap = live(7, 2000);
    snap.mode = "snapshot".into();
    assert!(!can_resume(&snap, &jd));
    let mut none = live(7, 2000);
    none.idx = None;
    assert!(!can_resume(&none, &jd));
}

fn test_indexer(dir: &TempDir) -> Arc<DriveIndexer> {
    Arc::new(DriveIndexer::new(false, Some(dir.0.clone())))
}

/// A folder walk finds everything, and the saved index comes back on the next run.
#[test]
fn drive_walk_save_and_load() {
    let root_dir = TempDir::new("driveindex-walk");
    let root = root_dir.0.to_string_lossy().into_owned();
    for p in [r"Music\song.mp3", r"Music\Live\set.flac", r"Docs\cv.pdf", "top.txt"] {
        let full = root_dir.0.join(p);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(&full, p).unwrap();
    }
    let save_dir = TempDir::new("driveindex-save");
    let ix = test_indexer(&save_dir);
    let new_store = |root: &str| DriveStore::new(Arc::clone(&ix.cfg), root, "", "test");
    let s = new_store(&root);
    s.walk().unwrap();
    let idx = s.st.lock().unwrap().idx.clone().unwrap();
    let want: Vec<String> = [r"Docs\cv.pdf", r"Music\Live\set.flac", r"Music\song.mp3", "top.txt"]
        .iter()
        .map(|p| format!(r"{root}\{p}"))
        .collect();
    assert_eq!(hit_paths(&drive_search(&idx, &Query::default())), want);
    let st = s.status();
    assert!(st.state == "ready" && st.mode == "snapshot" && st.entries == 8 && st.built != 0, "status {st:?}");
    assert!(save_dir.0.join("test.idx").exists());

    let again = new_store(&root);
    again.load();
    {
        let a = again.st.lock().unwrap();
        assert!(a.idx.is_some() && a.mode == "snapshot" && a.built == s.st.lock().unwrap().built, "not loaded");
        assert_eq!(hit_paths(&drive_search(a.idx.as_ref().unwrap(), &q("set", ""))), [format!(r"{root}\Music\Live\set.flac")]);
    }
    assert_eq!(again.status().state, "ready");

    // The same drive under another letter keeps its index, with the new root.
    let moved = new_store(r"Z:\");
    moved.load();
    let idx = moved.st.lock().unwrap().idx.clone().unwrap();
    assert_eq!(hit_paths(&drive_search(&idx, &q("cv", ""))), [r"Z:\Docs\cv.pdf"]);
}

/// The saved file is the Go app's: magic, a JSON header line, then the index.
#[test]
fn drive_file_format() {
    let save_dir = TempDir::new("driveindex-format");
    let ix = test_indexer(&save_dir);
    let s = DriveStore::new(Arc::clone(&ix.cfg), r"Q:\", "", "ABCD1234-NTFS");
    let idx = Index::new_live();
    idx.update(|u| {
        u.set(5, r"Q:\", -1, 0, true);
        u.set(20, "a.txt", 5, 3, false);
    });
    s.set(|x| {
        x.idx = Some(Arc::new(idx));
        x.root_slot = 5;
        x.mode = "live".into();
        x.built = 1_700_000_000_000;
        x.synced = 1_700_000_100_000;
        x.journal = 42;
        x.next = 9000;
        x.dirty = true;
    });
    s.save();
    let b = std::fs::read(save_dir.0.join("ABCD1234-NTFS.idx")).unwrap();
    let head = br#"KDSDRIVE1
{"root":"Q:\\","mode":"live","rootSlot":5,"built":1700000000000,"synced":1700000100000,"journal":42,"next":9000}
"#;
    assert!(b.starts_with(head), "{}", String::from_utf8_lossy(&b[..b.len().min(200)]));
    assert!(!s.st.lock().unwrap().dirty);
    // A live index's status gives the last sync as its time.
    assert_eq!(s.status().built, 1_700_000_100_000);

    let back = DriveStore::new(Arc::clone(&ix.cfg), r"Q:\", "", "ABCD1234-NTFS");
    back.load();
    let st = back.st.lock().unwrap();
    assert_eq!((st.journal, st.next, st.synced, st.root_slot), (42, 9000, 1_700_000_100_000, 5));

    // Partial or unchanged indexes are not written; damaged files are not loaded.
    std::fs::write(save_dir.0.join("bad.idx"), b"KDSDRIVE1\nnot json\n").unwrap();
    let bad = DriveStore::new(Arc::clone(&ix.cfg), r"Q:\", "", "bad");
    bad.load();
    assert!(bad.st.lock().unwrap().idx.is_none() && bad.loaded.wait(Duration::ZERO));
}

#[test]
fn pipe_security_grants_only_the_user() {
    let sid = current_user_sid().unwrap();
    let sd = pipe_security(&sid);
    assert!(sddl_valid(&sd), "{sd}");
    assert!(sd.ends_with(&format!("(A;;GRGW;;;{sid})")), "user not granted: {sd}");
    assert_eq!(pipe_security("S-1-5-21-bad;(A;;GA;;;WD)"), "D:P(D;;GA;;;NU)(A;;GA;;;SY)(A;;GA;;;BA)");
    assert_eq!(pipe_security(""), "D:P(D;;GA;;;NU)(A;;GA;;;SY)(A;;GA;;;BA)");
    assert_eq!(valid_sid("S-1-5-18").as_deref(), Some("S-1-5-18"));
}

// ---------------------------------------------------------------------------------------
// service_windows_test.go

/// An indexer with one ready drive that never looks at the real ones.
fn fake_indexer(dir: &TempDir) -> Arc<DriveIndexer> {
    let ix = Arc::new(DriveIndexer::new(true, Some(dir.0.clone())));
    let idx = Index::new_live();
    idx.update(|u| {
        u.set(5, r"Q:\", -1, 0, true);
        u.set(20, "Films", 5, 0, true);
        u.set(21, "Holiday.mp4", 20, 900, false);
    });
    let s = Arc::new(DriveStore::new(Arc::clone(&ix.cfg), r"Q:\", "", "q"));
    s.set(|x| {
        x.idx = Some(Arc::new(idx));
        x.root_slot = 5;
        x.mode = "live".into();
        x.state = "ready".into();
        x.synced = 1_700_000_000_000;
    });
    s.loaded.set();
    {
        let mut st = ix.state.lock().unwrap();
        st.stores = Some(HashMap::from([("q".to_string(), s)]));
        st.listed = Some(Instant::now() + Duration::from_secs(3600));
        st.watching = true;
    }
    ix
}

/// A connection fed with request lines, whose replies are collected.
struct FakeConn {
    input: Cursor<Vec<u8>>,
    output: Arc<Mutex<Vec<u8>>>,
}

impl Read for FakeConn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.input.read(buf)
    }
}

impl Write for FakeConn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.output.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl ServiceConn for FakeConn {
    fn set_deadline(&mut self, _deadline: Instant) {}
}

fn serve_lines(ix: &Arc<DriveIndexer>, lines: &[String]) -> Vec<IndexServiceReply> {
    let input: Vec<u8> = lines.iter().flat_map(|l| format!("{l}\n").into_bytes()).collect();
    let output = Arc::new(Mutex::new(Vec::new()));
    serve_conn(FakeConn { input: Cursor::new(input), output: Arc::clone(&output) }, ix);
    let out = output.lock().unwrap().clone();
    out.split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .map(|l| serde_json::from_slice(l).unwrap())
        .collect()
}

fn req_line(req: &IndexServiceRequest) -> String {
    serde_json::to_string(req).unwrap()
}

/// The service answers status, search and refresh requests on one connection.
#[test]
fn index_service_requests() {
    let dir = TempDir::new("driveindex-service");
    let ix = fake_indexer(&dir);
    let op = |op: &str| IndexServiceRequest { op: op.into(), ..Default::default() };
    let lines = vec![
        req_line(&op("status")),
        req_line(&IndexServiceRequest { query: Some(q("holi", "")), ..op("search") }),
        req_line(&IndexServiceRequest { root: r"Q:\".into(), ..op("refresh") }),
        req_line(&IndexServiceRequest { root: r"Z:\".into(), ..op("refresh") }),
        req_line(&op("delete")),
        r#""not a request""#.to_string(),
        req_line(&op("search")),
    ];
    let replies = serve_lines(&ix, &lines);
    assert_eq!(replies.len(), 7);
    let r = &replies[0];
    let st = r.status.as_ref().expect("status");
    assert!(!r.build.is_empty() && st.source == "service" && st.admin && st.supported);
    assert_eq!(st.drives.len(), 1);
    assert_eq!((st.drives[0].mode.as_str(), st.drives[0].entries), ("live", 3));
    let res = replies[1].result.as_ref().expect("search result");
    assert!(replies[1].error.is_empty() && res.hits.len() == 1 && res.hits[0].path == r"Q:\Films", "{:?}", replies[1]);
    assert_eq!(replies[2].error, "");
    assert_eq!(replies[3].error, r"Z:\ is not indexed.");
    assert_eq!(replies[4].error, "The background indexer does not understand the request.");
    assert_eq!(replies[5].error, "The request could not be read.");
    assert_eq!(replies[6].error, "No search was given.");
}

/// A request line over 64 KB closes the connection without an answer.
#[test]
fn index_service_drops_long_requests() {
    let dir = TempDir::new("driveindex-long");
    let ix = fake_indexer(&dir);
    let long = format!(r#"{{"op":"status","root":"{}"}}"#, "x".repeat(70_000));
    assert!(serve_lines(&ix, &[long, req_line(&IndexServiceRequest { op: "status".into(), ..Default::default() })]).is_empty());
}

/// The wire format matches the Go app's, so either can talk to the other's service.
#[test]
fn protocol_json_matches_go() {
    let req = IndexServiceRequest { op: "search".into(), query: Some(q("holi", "videos")), root: String::new() };
    assert_eq!(serde_json::to_string(&req).unwrap(), r#"{"op":"search","query":{"text":"holi","kind":"videos"}}"#);
    let st = Status {
        supported: true,
        source: "service".into(),
        setup_err: "x".into(),
        drives: vec![DriveState { root: r"C:\".into(), state: "building".into(), read: 12, ..Default::default() }],
        ..Default::default()
    };
    assert_eq!(
        serde_json::to_string(&st).unwrap(),
        r#"{"supported":true,"admin":false,"source":"service","setupError":"x","drives":[{"root":"C:\\","state":"building","entries":0,"read":12}]}"#
    );
    let go = r#"{"status":{"supported":true,"admin":true,"source":"service","drives":[]},"build":"abc"}"#;
    let reply: IndexServiceReply = serde_json::from_str(go).unwrap();
    assert_eq!(reply.build, "abc");
    assert!(reply.status.unwrap().drives.is_empty());
}

/// The pipe's security lets this user in, and the client sees this process as its server.
/// Whether others are kept out is up to Windows.
#[test]
fn index_pipe_opens_for_user() {
    let dir = TempDir::new("driveindex-pipe");
    let sid = current_user_sid().unwrap();
    let name = format!(r"\\.\pipe\KamkmDirStatIndexTest-{}", std::process::id());
    let l = Arc::new(PipeListener::listen(&name, &pipe_security(&sid)).unwrap());
    // Another program cannot make the pipe again while it exists.
    assert!(PipeListener::listen(&name, &pipe_security(&sid)).is_err(), "pipe made twice");
    let ix = fake_indexer(&dir);
    let server = {
        let (l, ix) = (Arc::clone(&l), Arc::clone(&ix));
        std::thread::spawn(move || serve_pipe(&l, &ix))
    };
    let req = IndexServiceRequest { op: "search".into(), query: Some(q("", "videos")), ..Default::default() };
    let reply = call_test_pipe(&name, std::process::id(), &req).unwrap();
    assert_eq!(reply.result.as_ref().map(|r| r.total), Some(1), "{reply:?}");
    // Several clients in turn, each on a new instance.
    for _ in 0..3 {
        let reply = call_test_pipe(&name, std::process::id(), &IndexServiceRequest { op: "status".into(), ..Default::default() })
            .unwrap();
        assert_eq!(reply.status.unwrap().drives.len(), 1);
    }
    // A pipe served by another process is refused.
    let err = call_test_pipe(&name, std::process::id() + 1, &req).unwrap_err();
    assert_eq!(err, "Another program answered in place of the background indexer.");
    l.close();
    server.join().unwrap();
}

#[test]
fn setup_messages_and_arguments() {
    assert_eq!(setup_failure(2), Some("The background indexer could not be copied to Program Files."));
    assert_eq!(setup_failure(6), Some("The account to give access to is not valid."));
    assert_eq!(setup_failure(7), None);
    assert_eq!(escape_arg("--install-index-service"), "--install-index-service");
    assert_eq!(escape_arg(r"C:\Program Files\KamkmDirStat Index\KamkmDirStatIndex.exe"), r#""C:\Program Files\KamkmDirStat Index\KamkmDirStatIndex.exe""#);
    assert_eq!(escape_arg(""), r#""""#);
    assert_eq!(escape_arg(r#"a "b" c\"#), r#""a \"b\" c\\""#);
    let exe = service_exe_path().unwrap();
    assert!(exe.ends_with(r"KamkmDirStat Index\KamkmDirStatIndex.exe"), "{exe:?}");
    assert!(service_data_dir().ends_with(r"config\systemprofile\AppData\Local\KamkmDirStat\drives"));
    assert_eq!(build_id().len(), 24);
    assert_eq!(INDEX_PIPE_NAME, r"\\.\pipe\KamkmDirStatIndex");
    assert_eq!(INDEX_SERVICE_NAME, "KamkmDirStatIndex");
    // Ordinary arguments are left to the app.
    assert!(!handle_service_command(&[]));
    assert!(!handle_service_command(&["--restarted".into()]));
}

#[test]
fn refresh_finds_drives_by_root() {
    let dir = TempDir::new("driveindex-refresh");
    let ix = fake_indexer(&dir);
    assert_eq!(ix.refresh_drive(r"q:\"), Ok(()));
    assert_eq!(ix.refresh_drive(""), Ok(()));
    assert_eq!(ix.refresh_drive(r"Z:\"), Err(r"Z:\ is not indexed.".into()));
    let cancel = std::sync::atomic::AtomicBool::new(true);
    // Nothing to wait for, so a set cancel flag stops the merged search itself.
    assert!(ix.search(&q("holi", ""), Some(&cancel)).is_err());
    let r = ix.search(&q("holi", ""), None).unwrap();
    assert_eq!(r.total, 1);
}

// ---------------------------------------------------------------------------------------
// real_windows_test.go

/// Indexes this computer's drives and searches them. It reads every folder on every drive,
/// so it runs only when KAMKM_DRIVE_TEST is set; KAMKM_DRIVE_TEST=C:\ picks one drive.
#[test]
fn real_drives() {
    let Ok(only) = std::env::var("KAMKM_DRIVE_TEST") else {
        eprintln!("set KAMKM_DRIVE_TEST=1 to index this computer's drives");
        return;
    };
    for d in crate::backend::drives::list_drives() {
        if !indexable(d.kind) || (only != "1" && !only.eq_ignore_ascii_case(&d.path)) {
            continue;
        }
        let read = Arc::new(AtomicI64::new(0));
        let idx = Arc::new(Index::new_live());
        let start = Instant::now();
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let walker = {
            let (read, idx, root, cancel) = (Arc::clone(&read), Arc::clone(&idx), d.path.clone(), Arc::clone(&cancel));
            std::thread::spawn(move || walk_drive(&cancel, &root, &idx, &read))
        };
        let mut last = Instant::now();
        while !walker.is_finished() {
            std::thread::sleep(Duration::from_millis(100));
            if last.elapsed() >= Duration::from_secs(10) {
                last = Instant::now();
                eprintln!("{} ({:?}, {}): {} entries after {:?}", d.path, d.kind, d.fs, read.load(Ordering::Relaxed), start.elapsed());
            }
        }
        if let Err(e) = walker.join().unwrap() {
            eprintln!("{}: {e}", d.path);
        }
        let s = Instant::now();
        let r = drive_search(&idx, &q("notepad", ""));
        eprintln!(
            "{}: {} entries walked in {:?}; search {:?}, {} matches",
            d.path,
            idx.len(),
            start.elapsed(),
            s.elapsed(),
            r.total
        );
    }
}

/// Reads a drive's file table, then creates, renames, grows and deletes a file and checks
/// each change reaches the index through the change journal. It uses the system drive when
/// run as administrator with KAMKM_DRIVE_TEST set, or the NTFS drive in KAMKM_LIVE_ROOT,
/// such as a USB drive, which Windows lets users read directly.
#[test]
fn live_drive_index() {
    let root = match std::env::var("KAMKM_LIVE_ROOT") {
        Ok(r) => r,
        Err(_) => {
            if std::env::var("KAMKM_DRIVE_TEST").is_err() || !crate::backend::drives::is_elevated() {
                eprintln!("run as administrator with KAMKM_DRIVE_TEST=1, or set KAMKM_LIVE_ROOT");
                return;
            }
            let tmp = std::env::temp_dir();
            format!(r"{}\", tmp.to_string_lossy().split('\\').next().unwrap_or("C:"))
        }
    };
    let save_dir = TempDir::new("driveindex-live");
    let ix = test_indexer(&save_dir);
    let s = Arc::new(DriveStore::new(Arc::clone(&ix.cfg), &root, "", "live-test"));
    let start = Instant::now();
    {
        let s = Arc::clone(&s);
        std::thread::spawn(move || s.run());
    }
    let wait_for = |what: &str, ok: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(120);
        while !ok() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}: {:?}", s.status());
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    wait_for("the index", &|| {
        let st = s.status();
        st.state == "ready" && st.mode == "live"
    });
    eprintln!("{root}: {} entries from the file table in {:?}", s.status().entries, start.elapsed());
    let find = |text: &str| {
        let idx = s.st.lock().unwrap().idx.clone().unwrap();
        drive_search(&idx, &q(text, "files")).hits
    };
    let dir = std::path::Path::new(&root).join(format!("kamkm-live-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(dir.clone());
    let dir_s = dir.to_string_lossy().into_owned();
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let name = format!("kamkm-live-{nanos}.txt");
    let p = dir.join(&name);
    std::fs::write(&p, b"12345").unwrap();
    let changed = Instant::now();
    wait_for("the new file", &|| {
        let h = find(&name);
        h.len() == 1 && h[0].path == dir_s && h[0].size == 5
    });
    eprintln!("created file found after {:?}", changed.elapsed());
    let renamed = name.replacen("live", "moved", 1);
    std::fs::rename(&p, dir.join(&renamed)).unwrap();
    wait_for("the rename", &|| find(&name).is_empty() && find(&renamed).len() == 1);
    std::fs::write(dir.join(&renamed), vec![0u8; 70000]).unwrap();
    wait_for("the new size", &|| {
        let h = find(&renamed);
        h.len() == 1 && h[0].size == 70000
    });
    std::fs::remove_file(dir.join(&renamed)).unwrap();
    wait_for("the delete", &|| find(&renamed).is_empty());
    s.signal.cancel();
    assert!(s.done.wait(Duration::from_secs(60)));
    // The saved index resumes from the journal.
    let again = DriveStore::new(Arc::clone(&ix.cfg), &root, "", "live-test");
    again.load();
    let st = again.st.lock().unwrap();
    assert!(st.idx.is_some() && st.mode == "live" && st.journal != 0, "not saved");
}
