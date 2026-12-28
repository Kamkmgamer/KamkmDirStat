//! Ported from `internal/ntfs/mft_test.go` and `ntfs_tree_test.go`, plus a whole volume
//! built in memory so the reader, the extension records and the tree builder are tested
//! together without administrator rights.

use super::*;
use crate::backend::tree::ScanTree;
use std::collections::HashMap;
use std::sync::atomic::AtomicI64;

#[test]
fn decode_runs_cases() {
    // 0x10 clusters at 0x1000; 8 sparse clusters; 0x20 clusters 0x200 back (at 0xE00).
    let runs = decode_runs(&[0x21, 0x10, 0x00, 0x10, 0x01, 0x08, 0x21, 0x20, 0x00, 0xFE, 0x00]).unwrap();
    assert_eq!(
        runs,
        [
            Run { lcn: 0x1000, clusters: 0x10 },
            Run { lcn: -1, clusters: 8 },
            Run { lcn: 0xE00, clusters: 0x20 }
        ]
    );
    for bad in [&[0x21u8, 0x10][..], &[0x91, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1], &[0x11, 0x05, 0x80]] {
        assert!(decode_runs(bad).is_err(), "{bad:x?} accepted");
    }
}

const SEQ: u16 = 7;

/// Builds a 1024-byte MFT record from attributes and protects it with fixups.
pub(crate) fn test_record(flags: u16, base: u64, attrs: &[Vec<u8>]) -> Vec<u8> {
    let mut r = vec![0u8; 1024];
    r[0..4].copy_from_slice(b"FILE");
    r[4..6].copy_from_slice(&0x30u16.to_le_bytes()); // update sequence at 0x30, 3 entries
    r[6..8].copy_from_slice(&3u16.to_le_bytes());
    r[0x10..0x12].copy_from_slice(&SEQ.to_le_bytes()); // sequence number
    r[0x14..0x16].copy_from_slice(&0x38u16.to_le_bytes());
    r[0x16..0x18].copy_from_slice(&flags.to_le_bytes());
    r[0x20..0x28].copy_from_slice(&base.to_le_bytes());
    let mut offset = 0x38;
    for a in attrs {
        r[offset..offset + a.len()].copy_from_slice(a);
        offset += a.len();
    }
    r[offset..offset + 4].copy_from_slice(&ATTR_END.to_le_bytes());
    r[0x18..0x1C].copy_from_slice(&((offset + 8) as u32).to_le_bytes());
    r[0x30..0x32].copy_from_slice(&0xBEEFu16.to_le_bytes());
    for i in 1..=2 {
        let end = i * 512 - 2;
        let (a, b) = (r[end], r[end + 1]);
        r[0x30 + 2 * i] = a;
        r[0x31 + 2 * i] = b;
        r[end..end + 2].copy_from_slice(&0xBEEFu16.to_le_bytes());
    }
    r
}

pub(crate) fn resident_attr(kind: u32, value: &[u8]) -> Vec<u8> {
    let length = (0x18 + value.len() + 7) & !7;
    let mut a = vec![0u8; length];
    a[0..4].copy_from_slice(&kind.to_le_bytes());
    a[4..8].copy_from_slice(&(length as u32).to_le_bytes());
    a[0x10..0x14].copy_from_slice(&(value.len() as u32).to_le_bytes());
    a[0x14..0x16].copy_from_slice(&0x18u16.to_le_bytes());
    a[0x18..0x18 + value.len()].copy_from_slice(value);
    a
}

/// A non-resident unnamed $DATA attribute starting at VCN 0 with the given run list.
fn nonresident_data(size: u64, last_vcn: u64, runs: &[u8]) -> Vec<u8> {
    let length = (0x40 + runs.len() + 1 + 7) & !7;
    let mut a = vec![0u8; length];
    a[0..4].copy_from_slice(&ATTR_DATA.to_le_bytes());
    a[4..8].copy_from_slice(&(length as u32).to_le_bytes());
    a[8] = 1;
    a[0x18..0x20].copy_from_slice(&last_vcn.to_le_bytes());
    a[0x20..0x22].copy_from_slice(&0x40u16.to_le_bytes());
    a[0x28..0x30].copy_from_slice(&size.to_le_bytes());
    a[0x30..0x38].copy_from_slice(&size.to_le_bytes());
    a[0x38..0x40].copy_from_slice(&size.to_le_bytes());
    a[0x40..0x40 + runs.len()].copy_from_slice(runs);
    a
}

pub(crate) fn file_name_value(parent: u64, seq: u16, namespace: u8, name: &str, reparse_tag: u32) -> Vec<u8> {
    let units: Vec<u16> = name.encode_utf16().collect();
    let mut v = vec![0u8; 0x42 + 2 * units.len()];
    v[0..8].copy_from_slice(&(parent | (u64::from(seq) << 48)).to_le_bytes());
    if reparse_tag != 0 {
        v[0x38..0x3C].copy_from_slice(&ATTRIBUTE_REPARSE_POINT.to_le_bytes());
        v[0x3C..0x40].copy_from_slice(&reparse_tag.to_le_bytes());
    }
    v[0x40] = units.len() as u8;
    v[0x41] = namespace;
    for (i, u) in units.iter().enumerate() {
        v[0x42 + 2 * i..0x44 + 2 * i].copy_from_slice(&u.to_le_bytes());
    }
    v
}

fn name_attr(parent: u64, namespace: u8, name: &str) -> Vec<u8> {
    resident_attr(ATTR_FILE_NAME, &file_name_value(parent, SEQ, namespace, name, 0))
}

#[test]
fn entry_is_packed_24_bytes() {
    assert_eq!(std::mem::size_of::<Entry>(), 24);
}

#[test]
fn decode_utf16_le_into_arena_handles_ascii_unicode_and_unpaired_surrogates() {
    let mut arena = Vec::new();
    let encode = |units: &[u16]| -> Vec<u8> {
        units.iter().flat_map(|u| u.to_le_bytes()).collect()
    };
    let a_raw = encode(&"hello.txt".encode_utf16().collect::<Vec<_>>());
    let u_raw = encode(&"日本語_🚀.mp4".encode_utf16().collect::<Vec<_>>());
    let bad_raw = encode(&[0x03bb, 0xd800, b'!' as u16]);

    let (o1, l1) = decode_utf16_le_into(&a_raw, &mut arena);
    let (o2, l2) = decode_utf16_le_into(&u_raw, &mut arena);
    let (o3, l3) = decode_utf16_le_into(&bad_raw, &mut arena);

    assert_eq!(std::str::from_utf8(&arena[o1 as usize..o1 as usize + l1 as usize]).unwrap(), "hello.txt");
    assert_eq!(std::str::from_utf8(&arena[o2 as usize..o2 as usize + l2 as usize]).unwrap(), "日本語_🚀.mp4");
    assert_eq!(std::str::from_utf8(&arena[o3 as usize..o3 as usize + l3 as usize]).unwrap(), "\u{3bb}\u{fffd}!");
}

#[test]
fn parse_record_cases() {
    // A file with a short name, a long name and a second hard link elsewhere.
    let mut r = test_record(
        RECORD_IN_USE,
        0,
        &[
            resident_attr(ATTR_FILE_NAME, &file_name_value(40, 3, NAMESPACE_DOS, "REPORT~1.TXT", 0)),
            resident_attr(ATTR_FILE_NAME, &file_name_value(40, 3, 1, "Report for March.txt", 0)),
            resident_attr(ATTR_FILE_NAME, &file_name_value(41, 9, 0, "other name.txt", 0)),
            resident_attr(ATTR_DATA, b"hello, world"),
        ],
    );
    let mut idx = Index { entries: vec![Entry::default(); 2], names: Vec::new(), damaged: 0 };
    assert_eq!(parse_record(&mut r, &mut idx.entries[0], &mut idx.names).1, RecordKind::File);
    let e = idx.entries[0];
    assert!(
        idx.name(0) == "Report for March.txt"
            && e.parent == 40
            && e.parent_seq == 3
            && e.size == 12
            && e.seq == 7
            && e.flags & LINK == 0
            && e.links == 1,
        "entry {e:?} name={:?}",
        idx.name(0)
    );

    // A symbolic link is marked so it is not listed.
    let mut r = test_record(
        RECORD_IN_USE | RECORD_DIRECTORY,
        0,
        &[resident_attr(ATTR_FILE_NAME, &file_name_value(5, 5, 1, "link", TAG_SYMLINK))],
    );
    let mut e = Entry::default();
    let mut names = Vec::new();
    let kind = parse_record(&mut r, &mut e, &mut names).1;
    assert!(kind == RecordKind::Directory && e.flags & LINK != 0, "symbolic link: {kind:?} {e:?}");

    // An extension record's data belongs to its base record.
    let mut r = test_record(RECORD_IN_USE, 77 | (2u64 << 48), &[resident_attr(ATTR_DATA, &[0u8; 99])]);
    let (x, kind) = parse_record(&mut r, &mut e, &mut names);
    assert!(kind == RecordKind::Extension && x.base == 77 && x.has_data && x.size == 99, "extension: {kind:?} {x:?}");

    // A folder whose long name sits in an extension record, with only its 8.3 name in the
    // base record, must be shown by its long name.
    let mut idx = Index { entries: vec![Entry::default(); 100], names: Vec::new(), damaged: 0 };
    let mut base = test_record(
        RECORD_IN_USE | RECORD_DIRECTORY,
        0,
        &[resident_attr(ATTR_FILE_NAME, &file_name_value(5, 5, NAMESPACE_DOS, "PACKAG~1", 0))],
    );
    let kind = parse_record(&mut base, &mut idx.entries[60], &mut idx.names).1;
    assert!(kind == RecordKind::Directory && idx.entries[60].flags & SHORT_NAME != 0);
    let mut ext = test_record(
        RECORD_IN_USE,
        60 | (7u64 << 48),
        &[resident_attr(ATTR_FILE_NAME, &file_name_value(5, 5, 1, "Package_for_RollupFix", 0))],
    );
    let (x, kind) = parse_record(&mut ext, &mut idx.entries[61], &mut idx.names);
    assert!(kind == RecordKind::Extension && !x.short && x.name == "Package_for_RollupFix", "{kind:?} {x:?}");
    idx.apply_extras(vec![x]);
    let e60 = &idx.entries[60];
    assert!(idx.name(60) == "Package_for_RollupFix" && e60.flags & SHORT_NAME == 0, "{e60:?}");

    // A torn write leaves a sector that does not end with the check value.
    let mut r = test_record(RECORD_IN_USE, 0, &[resident_attr(ATTR_DATA, &[])]);
    r[1022] ^= 0xFF;
    assert_eq!(parse_record(&mut r, &mut e, &mut names).1, RecordKind::Damaged);
    // Unused records are skipped.
    assert_eq!(parse_record(&mut test_record(0, 0, &[]), &mut e, &mut names).1, RecordKind::Unused);
}

const CLUSTER: usize = 4096;
const RECORD: usize = 1024;
const MFT_RECORDS: usize = 64;

/// A small NTFS volume: boot sector, and an MFT of 64 records in two runs (clusters 4-11
/// and 20-27), so the reader has to follow the run list.
fn build_volume(records: &HashMap<usize, Vec<u8>>) -> Vec<u8> {
    let mft_clusters = MFT_RECORDS * RECORD / CLUSTER; // 16
    let mut img = vec![0u8; 32 * CLUSTER];
    img[3..11].copy_from_slice(b"NTFS    ");
    img[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
    img[0x0D] = (CLUSTER / 512) as u8;
    img[0x30..0x38].copy_from_slice(&4u64.to_le_bytes());
    img[0x40] = (-10i8) as u8; // 2^10-byte records
    // The MFT's own record says where the table lies: 8 clusters at 4, 8 clusters at 20.
    let runs = [0x11, 0x08, 0x04, 0x11, 0x08, 0x10, 0x00];
    let mut all = records.clone();
    all.insert(
        0,
        test_record(
            RECORD_IN_USE,
            0,
            &[
                name_attr(5, 3, "$MFT"),
                nonresident_data((MFT_RECORDS * RECORD) as u64, (mft_clusters - 1) as u64, &runs),
            ],
        ),
    );
    for (&n, r) in &all {
        let byte = n * RECORD;
        let cluster = byte / CLUSTER;
        let lcn = if cluster < 8 { 4 + cluster } else { 20 + cluster - 8 };
        let at = lcn * CLUSTER + byte % CLUSTER;
        img[at..at + RECORD].copy_from_slice(r);
    }
    img
}

fn sample_volume() -> Vec<u8> {
    const IN_USE: u16 = RECORD_IN_USE;
    const DIR_REC: u16 = RECORD_IN_USE | RECORD_DIRECTORY;
    let mut r: HashMap<usize, Vec<u8>> = HashMap::new();
    r.insert(5, test_record(DIR_REC, 0, &[name_attr(5, 3, ".")]));
    // A system folder ($Extend) and a file in it: left out, as folder listings do.
    r.insert(11, test_record(DIR_REC, 0, &[name_attr(5, 3, "$Extend")]));
    r.insert(30, test_record(IN_USE, 0, &[name_attr(11, 3, "$Quota"), resident_attr(ATTR_DATA, &[0; 50])]));
    r.insert(16, test_record(DIR_REC, 0, &[name_attr(5, 1, "docs")]));
    r.insert(17, test_record(IN_USE, 0, &[name_attr(16, 1, "a.txt"), resident_attr(ATTR_DATA, &[1; 100])]));
    // One file with two names: counted once, at its first long name.
    r.insert(
        18,
        test_record(
            IN_USE,
            0,
            &[
                name_attr(5, NAMESPACE_DOS, "BIG~1.BIN"),
                name_attr(5, 1, "big.bin"),
                name_attr(16, 1, "hard link.bin"),
                nonresident_data(300_000, 73, &[0x11, 0x4A, 0x1C]),
            ],
        ),
    );
    // A junction and a file seen through it: neither is listed.
    r.insert(
        19,
        test_record(
            DIR_REC,
            0,
            &[
                resident_attr(ATTR_FILE_NAME, &file_name_value(5, SEQ, 1, "junction", TAG_MOUNT_POINT)),
                resident_attr(ATTR_REPARSE, &TAG_MOUNT_POINT.to_le_bytes()),
            ],
        ),
    );
    r.insert(20, test_record(IN_USE, 0, &[name_attr(19, 1, "through junction.txt"), resident_attr(ATTR_DATA, &[0; 10])]));
    // A file whose parent was deleted and the record reused (sequence number differs).
    r.insert(
        21,
        test_record(IN_USE, 0, &[resident_attr(ATTR_FILE_NAME, &file_name_value(16, 2, 1, "orphan.txt", 0))]),
    );
    // A folder with only its short name in its base record and its long name in an
    // extension record, holding one file.
    r.insert(22, test_record(DIR_REC, 0, &[name_attr(5, NAMESPACE_DOS, "PACKAG~1")]));
    r.insert(23, test_record(IN_USE, 22 | (u64::from(SEQ) << 48), &[name_attr(5, 1, "Package_for_RollupFix")]));
    r.insert(24, test_record(IN_USE, 0, &[name_attr(22, 1, "update.cab"), resident_attr(ATTR_DATA, &[0; 64])]));
    // A big file whose data attribute lives in an extension record.
    r.insert(25, test_record(IN_USE, 0, &[name_attr(16, 1, "video.mp4")]));
    r.insert(26, test_record(IN_USE, 25 | (u64::from(SEQ) << 48), &[nonresident_data(5_000_000, 1220, &[0x21, 0xC5, 0x04, 0x20])]));
    // A symbolic link file, an unused record and a damaged one.
    r.insert(
        27,
        test_record(IN_USE, 0, &[resident_attr(ATTR_FILE_NAME, &file_name_value(5, SEQ, 1, "symlink", TAG_SYMLINK))]),
    );
    r.insert(28, test_record(0, 0, &[name_attr(5, 1, "deleted.tmp")]));
    let mut torn = test_record(IN_USE, 0, &[name_attr(5, 1, "torn.txt")]);
    torn[510] ^= 0xFF;
    r.insert(29, torn);
    // A folder nested in a folder that comes later in the table.
    r.insert(31, test_record(DIR_REC, 0, &[name_attr(40, 1, "inner")]));
    r.insert(32, test_record(IN_USE, 0, &[name_attr(31, 1, "deep.txt"), resident_attr(ATTR_DATA, &[0; 7])]));
    r.insert(40, test_record(DIR_REC, 0, &[name_attr(16, 1, "outer")]));
    build_volume(&r)
}

/// Every file and folder under the tree's root, by path relative to it.
fn collect(t: &ScanTree) -> (HashMap<String, u64>, Vec<String>) {
    let (mut files, mut dirs) = (HashMap::new(), Vec::new());
    let mut stack = vec![(t.root, String::new())];
    while let Some((id, prefix)) = stack.pop() {
        for c in t.children(id) {
            let p = format!("{prefix}{}", t.name(c));
            if t.is_dir(c) {
                dirs.push(p.clone());
                stack.push((c, format!("{p}/")));
            } else {
                files.insert(p, t.size(c));
            }
        }
    }
    dirs.sort();
    (files, dirs)
}

#[test]
fn whole_volume_in_memory() {
    let img = sample_volume();
    let v = Volume::open(&img).unwrap();
    assert_eq!((v.cluster_size, v.record_size, v.mft_runs.len()), (4096, 1024, 2));
    let last = AtomicI64::new(0);
    let progress = |records: i64, _files: i64, _bytes: i64| {
        last.fetch_max(records, Ordering::Relaxed);
    };
    let idx = v.read(&|| false, Some(&progress)).unwrap();
    assert_eq!(last.load(Ordering::Relaxed), MFT_RECORDS as i64);
    assert_eq!(idx.entries.len(), MFT_RECORDS);
    assert_eq!(idx.damaged, 1);
    assert_eq!(idx.entries[18].links, 1);

    let mut t = ScanTree::new_root(r"D:\".into(), r"D:\".into(), true);
    t.separator = '\\';
    let root = t.root;
    let added = add_mft_to_tree(&idx, &mut t, root, ROOT_RECORD);
    t.finalize();
    let (files, dirs) = collect(&t);
    let want_files: HashMap<String, u64> = [
        ("big.bin", 300_000),
        ("docs/a.txt", 100),
        ("docs/video.mp4", 5_000_000),
        ("docs/outer/inner/deep.txt", 7),
        ("Package_for_RollupFix/update.cab", 64),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    assert_eq!(files, want_files);
    assert_eq!(added, want_files.len());
    assert_eq!(dirs, ["Package_for_RollupFix", "docs", "docs/outer", "docs/outer/inner"]);
    assert_eq!(t.size(t.root), want_files.values().sum::<u64>());
    // Full paths are built under the drive root.
    let deep = (0..t.len()).find(|&i| t.name(i) == "deep.txt").unwrap();
    assert_eq!(t.path_of(deep), r"D:\docs\outer\inner\deep.txt");
}

#[test]
fn read_stops_when_cancelled() {
    let img = sample_volume();
    let v = Volume::open(&img).unwrap();
    assert_eq!(v.read(&|| true, None).unwrap_err(), NtfsError::Cancelled);
}

#[test]
fn open_rejects_other_volumes() {
    assert_eq!(Volume::open(&vec![0u8; 8192]).err(), Some(NtfsError::NotNtfs));
    let mut img = sample_volume();
    img[0x40] = 0x20; // records of 32 clusters (128 KiB): more than the 64 KiB allowed
    assert!(matches!(Volume::open(&img), Err(NtfsError::Other(m)) if m.starts_with("unsupported MFT record size")));
    let mut img = sample_volume();
    let at = 4 * CLUSTER + 510; // tear the MFT's own record
    img[at] ^= 0xFF;
    assert_eq!(Volume::open(&img).err(), Some(NtfsError::Other("the MFT's first record is damaged".into())));
}

/// Reads an image made by testdata/make_ntfs_image.sh and checks that the scan finds
/// exactly what the mounted file system showed, with hard links counted once. Runs only
/// when KAMKM_NTFS_IMAGE_DIR names such a folder.
#[test]
fn ntfs_image() {
    let Ok(dir) = std::env::var("KAMKM_NTFS_IMAGE_DIR") else {
        eprintln!("set KAMKM_NTFS_IMAGE_DIR to a folder made by testdata/make_ntfs_image.sh");
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    let f = std::fs::File::open(dir.join("volume.img")).unwrap();
    let v = Volume::open(&f).unwrap();
    let idx = v.read(&|| false, None).unwrap();
    let mut t = ScanTree::new_root("volume".into(), String::new(), false);
    let root = t.root;
    let added = add_mft_to_tree(&idx, &mut t, root, ROOT_RECORD);
    t.finalize();
    let (got_files, got_dirs) = collect(&t);

    let read_lines = |name: &str| -> Vec<String> {
        std::fs::read_to_string(dir.join(name))
            .unwrap()
            .lines()
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect()
    };
    let mut by_inode: HashMap<String, (u64, Vec<String>)> = HashMap::new();
    for line in read_lines("files.txt") {
        let parts: Vec<&str> = line.splitn(3, '\t').collect();
        let size: u64 = parts[1].parse().unwrap();
        by_inode.entry(parts[0].to_string()).or_insert((size, Vec::new())).1.push(parts[2].to_string());
    }
    let mut want_size = 0;
    for (inode, (size, paths)) in &by_inode {
        want_size += size;
        let found: Vec<_> = paths.iter().filter(|p| got_files.contains_key(*p)).collect();
        assert_eq!(found.len(), 1, "file {inode} ({paths:?}) found {} times", found.len());
        assert_eq!(got_files[found[0]], *size, "{}", found[0]);
    }
    assert_eq!(got_files.len(), by_inode.len());
    assert_eq!(added, by_inode.len());
    assert_eq!(t.size(t.root), want_size);
    let mut want_dirs = read_lines("dirs.txt");
    want_dirs.sort();
    assert_eq!(got_dirs, want_dirs);
    for name in ["junction", "symlink"] {
        assert!(!got_files.contains_key(name) && !got_dirs.iter().any(|d| d == name), "link {name} was listed");
    }
}
