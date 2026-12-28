use super::snapshots::{Reader, Snapshot, cancelled};
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::AtomicBool;
#[cfg(not(windows))]
use std::time::SystemTime;

const SAMPLE: usize = 16 * 1024;
const BUFFER: usize = 128 * 1024;
const VERIFY_BATCH: usize = 16;
type Identity = (u64, u64);

#[derive(PartialEq, Eq)]
pub(super) struct Stamp {
    pub(super) id: Identity,
    pub(super) links: u64,
    bytes: u64,
    #[cfg(windows)]
    modified: u64,
    #[cfg(not(windows))]
    modified: SystemTime,
}

#[cfg(unix)]
fn stamp(file: &File) -> io::Result<Stamp> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("Not a regular file."));
    }
    Ok(Stamp {
        id: (meta.dev(), meta.ino()),
        links: meta.nlink(),
        bytes: meta.len(),
        modified: meta.modified()?,
    })
}

#[cfg(windows)]
fn stamp(file: &File) -> io::Result<Stamp> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // Single syscall obtains attributes, size, mtime, volume serial, file index, and link count.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
        .map_err(io::Error::other)?;
    if info.dwFileAttributes & 0x400 != 0 {
        return Err(io::Error::other("Reparse point."));
    }
    if info.dwFileAttributes & 0x10 != 0 {
        return Err(io::Error::other("Not a regular file."));
    }
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    if index == 0 || info.nNumberOfLinks == 0 {
        return Err(io::Error::other("File identity unavailable."));
    }
    let bytes = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
    let modified = (u64::from(info.ftLastWriteTime.dwHighDateTime) << 32)
        | u64::from(info.ftLastWriteTime.dwLowDateTime);
    Ok(Stamp {
        id: (u64::from(info.dwVolumeSerialNumber), index),
        links: u64::from(info.nNumberOfLinks),
        bytes,
        modified,
    })
}

pub(super) fn open(path: &str, bytes: u64) -> io::Result<(File, Stamp)> {
    if !Path::new(path).is_absolute() {
        return Err(io::Error::other("Invalid snapshot path."));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
    }
    let file = options.open(path)?;
    let metadata = stamp(&file)?;
    if metadata.bytes != bytes {
        return Err(io::Error::other("File size changed since the scan."));
    }
    Ok((file, metadata))
}

pub(in crate::ui) fn verify_pair(keeper: &str, candidate: &str, bytes: u64) -> io::Result<()> {
    let (mut a, first) = open(keeper, bytes)?;
    let (mut b, other) = open(candidate, bytes)?;
    if first.id == other.id || other.links != 1 {
        return Err(io::Error::other("Hard-linked copies are protected."));
    }
    let mut x = vec![0; BUFFER];
    let mut y = vec![0; BUFFER];
    let mut remaining = bytes;
    while remaining > 0 {
        let n = remaining.min(BUFFER as u64) as usize;
        a.read_exact(&mut x[..n])?;
        b.read_exact(&mut y[..n])?;
        if x[..n] != y[..n] {
            return Err(io::Error::other("The copies no longer match."));
        }
        remaining -= n as u64;
    }
    unchanged(&a, &first)?;
    unchanged(&b, &other)?;
    if open(keeper, bytes)?.1 != first || open(candidate, bytes)?.1 != other {
        return Err(io::Error::other("A file changed during review."));
    }
    Ok(())
}

fn unchanged(file: &File, previous: &Stamp) -> io::Result<()> {
    if stamp(file)? == *previous {
        Ok(())
    } else {
        Err(io::Error::other("File changed during verification."))
    }
}

struct Candidate {
    path: String,
    stamp: Stamp,
}

pub(super) struct Copy {
    pub path: String,
    pub links: u64,
    #[cfg(windows)]
    pub modified: u64,
    #[cfg(not(windows))]
    pub modified: SystemTime,
}

pub(super) struct Group {
    pub bytes: u64,
    pub copies: Vec<Copy>,
    pub recoverable: u64,
}

#[derive(Default)]
pub(super) struct Duplicates {
    pub groups: Vec<Group>,
    pub recoverable: u64,
    pub skipped: usize,
    pub aliases: usize,
}

fn sample(path: &str, bytes: u64, buffer: &mut [u8]) -> io::Result<(Stamp, [u8; 32])> {
    let (mut file, original) = open(path, bytes)?;
    let read = bytes.min(SAMPLE as u64) as usize;
    file.read_exact(&mut buffer[..read])?;
    let mut hash = Sha256::new();
    hash.update(&buffer[..read]);
    if bytes > SAMPLE as u64 {
        let last = (bytes - SAMPLE as u64).min(SAMPLE as u64) as usize;
        file.seek(SeekFrom::End(-(last as i64)))?;
        file.read_exact(&mut buffer[..last])?;
        hash.update(&buffer[..last]);
    }
    unchanged(&file, &original)?;
    Ok((original, hash.finalize().into()))
}

fn reopen(candidate: &Candidate) -> io::Result<File> {
    let (file, current) = open(&candidate.path, candidate.stamp.bytes)?;
    if current != candidate.stamp {
        return Err(io::Error::other("File changed during verification."));
    }
    Ok(file)
}

fn fingerprint(
    candidate: &Candidate,
    buffer: &mut [u8],
    cancel: &AtomicBool,
) -> io::Result<[u8; 32]> {
    let mut file = reopen(candidate)?;
    let mut hash = Sha256::new();
    loop {
        cancelled(cancel)?;
        let count = file.read(buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    unchanged(&file, &candidate.stamp)?;
    Ok(hash.finalize().into())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SlotState {
    Active,
    Different,
    Failed,
}

struct BatchSlot {
    candidate: Candidate,
    file: File,
    state: SlotState,
}

fn verify_bucket(
    bytes: u64,
    mut bucket: Vec<Candidate>,
    anchor_buf: &mut [u8],
    cand_buf: &mut [u8],
    cancel: &AtomicBool,
) -> (Vec<Group>, usize) {
    let mut local_groups = Vec::new();
    let mut local_skipped = 0usize;
    if cancelled(cancel).is_err() {
        return (local_groups, local_skipped);
    }
    bucket.sort_unstable_by(|a, b| a.path.cmp(&b.path));

    let mut remaining = bucket;
    while remaining.len() > 1 {
        if cancelled(cancel).is_err() {
            return (local_groups, local_skipped);
        }
        let anchor = remaining.remove(0);
        let Ok(mut fa) = reopen(&anchor) else {
            local_skipped += 1;
            continue;
        };

        let mut group = vec![anchor];
        let mut unmatched: Vec<Candidate> = Vec::new();
        let mut rest = remaining.into_iter();
        let mut anchor_failed = false;
        let mut need_rewind = false;

        loop {
            let batch: Vec<Candidate> = rest.by_ref().take(VERIFY_BATCH).collect();
            if batch.is_empty() {
                break;
            }
            if cancelled(cancel).is_err() {
                return (local_groups, local_skipped);
            }
            if need_rewind && fa.seek(SeekFrom::Start(0)).is_err() {
                anchor_failed = true;
                unmatched.extend(batch);
                unmatched.extend(rest);
                break;
            }

            let mut slots: Vec<BatchSlot> = Vec::with_capacity(batch.len());
            for candidate in batch {
                match reopen(&candidate) {
                    Ok(file) => slots.push(BatchSlot {
                        candidate,
                        file,
                        state: SlotState::Active,
                    }),
                    Err(_) => local_skipped += 1,
                }
            }
            if slots.is_empty() {
                continue;
            }

            need_rewind = true;

            let mut bytes_left = bytes;
            let mut batch_anchor_failed = false;
            while bytes_left != 0 {
                if cancelled(cancel).is_err() {
                    return (local_groups, local_skipped);
                }
                let count = bytes_left.min(anchor_buf.len() as u64) as usize;
                if fa.read_exact(&mut anchor_buf[..count]).is_err() {
                    batch_anchor_failed = true;
                    break;
                }
                let mut any_active = false;
                for slot in &mut slots {
                    if slot.state != SlotState::Active {
                        continue;
                    }
                    if slot.file.read_exact(&mut cand_buf[..count]).is_err() {
                        slot.state = SlotState::Failed;
                        local_skipped += 1;
                    } else if anchor_buf[..count] != cand_buf[..count] {
                        slot.state = SlotState::Different;
                    } else {
                        any_active = true;
                    }
                }
                if !any_active {
                    break;
                }
                bytes_left -= count as u64;
            }

            if !batch_anchor_failed && unchanged(&fa, &group[0].stamp).is_err() {
                batch_anchor_failed = true;
            }

            if batch_anchor_failed {
                anchor_failed = true;
                for slot in slots {
                    if slot.state != SlotState::Failed {
                        unmatched.push(slot.candidate);
                    }
                }
                unmatched.extend(rest);
                break;
            }

            for slot in slots {
                match slot.state {
                    SlotState::Active => {
                        if unchanged(&slot.file, &slot.candidate.stamp).is_ok() {
                            group.push(slot.candidate);
                        } else {
                            local_skipped += 1;
                        }
                    }
                    SlotState::Different => unmatched.push(slot.candidate),
                    SlotState::Failed => {}
                }
            }
        }

        if anchor_failed {
            local_skipped += 1;
            // Drop the failed anchor; any previously verified matches remain identical to each other.
            group.remove(0);
        }
        if group.len() > 1 {
            let copies: Vec<Copy> = group
                .into_iter()
                .map(|candidate| Copy {
                    path: candidate.path,
                    links: candidate.stamp.links,
                    modified: candidate.stamp.modified,
                })
                .collect();
            let single = copies.iter().filter(|copy| copy.links == 1).count();
            let recoverable = bytes.saturating_mul(single.min(copies.len() - 1) as u64);
            local_groups.push(Group {
                bytes,
                copies,
                recoverable,
            });
        }
        remaining = unmatched;
    }

    (local_groups, local_skipped)
}

pub(super) fn find(snapshot: &Snapshot, cancel: &AtomicBool) -> io::Result<Duplicates> {
    let mut out = Duplicates::default();
    let mut sizes_map = HashMap::<u64, bool>::new();
    let mut input = Reader::open(&snapshot.path)?;
    while let Some(bytes) = input.next_bytes()? {
        cancelled(cancel)?;
        if bytes > 0 {
            sizes_map
                .entry(bytes)
                .and_modify(|repeated| *repeated = true)
                .or_insert(false);
        }
    }
    let sizes: HashSet<u64> = sizes_map
        .into_iter()
        .filter_map(|(bytes, repeated)| repeated.then_some(bytes))
        .collect();
    let mut sample_inputs = Vec::new();
    if !sizes.is_empty() {
        let mut input = Reader::open(&snapshot.path)?;
        while let Some(entry) = input.next_if_size_in(&sizes, cancel)? {
            sample_inputs.push((entry.path, entry.bytes));
        }
    }
    drop(sizes);

    // Parallel head+tail sampling; IndexedParallelIterator::collect preserves exact snapshot
    // order so hard-link deduplication (`seen`) remains completely deterministic.
    let sampled_rows: Vec<(String, u64, io::Result<(Stamp, [u8; 32])>)> = sample_inputs
        .into_par_iter()
        .map_init(
            || vec![0u8; SAMPLE],
            |buf, (path, bytes)| {
                let res = cancelled(cancel).and_then(|()| sample(&path, bytes, buf));
                (path, bytes, res)
            },
        )
        .collect();
    cancelled(cancel)?;

    let mut fingerprints = HashMap::<_, Vec<Candidate>>::new();
    let mut seen = HashSet::new();
    for (path, bytes, res) in sampled_rows {
        match res {
            Ok((stamp, hash)) if seen.insert(stamp.id) => {
                fingerprints
                    .entry((bytes, hash))
                    .or_default()
                    .push(Candidate { path, stamp });
            }
            Ok(_) => out.aliases += 1,
            Err(_) => out.skipped += 1,
        }
    }
    drop(seen);

    // Route small groups (already fully hashed by head+tail sample) AND 2-file groups directly
    // to byte-for-byte verification (skipping full-file SHA-256 halves I/O and fails fast on
    // the first differing chunk). Only K > 2 large groups need full-file SHA-256 bucketing.
    let mut ready_buckets: Vec<(u64, Vec<Candidate>)> = Vec::new();
    let mut to_hash: Vec<(usize, u64, Candidate)> = Vec::new();
    let mut next_group_id = 0usize;
    for ((bytes, _sampled), candidates) in fingerprints {
        if candidates.len() < 2 {
            continue;
        }
        if bytes <= 2 * SAMPLE as u64 || candidates.len() == 2 {
            ready_buckets.push((bytes, candidates));
        } else {
            let gid = next_group_id;
            next_group_id += 1;
            for candidate in candidates {
                to_hash.push((gid, bytes, candidate));
            }
        }
    }

    if !to_hash.is_empty() {
        let hashed: Vec<(usize, u64, Candidate, io::Result<[u8; 32]>)> = to_hash
            .into_par_iter()
            .map_init(
                || vec![0u8; BUFFER],
                |buf, (gid, bytes, candidate)| {
                    let hash = fingerprint(&candidate, buf, cancel);
                    (gid, bytes, candidate, hash)
                },
            )
            .collect();
        cancelled(cancel)?;
        let mut by_hash: HashMap<(usize, [u8; 32]), (u64, Vec<Candidate>)> = HashMap::new();
        for (gid, bytes, candidate, hash) in hashed {
            match hash {
                Ok(h) => {
                    by_hash
                        .entry((gid, h))
                        .or_insert_with(|| (bytes, Vec::new()))
                        .1
                        .push(candidate);
                }
                Err(_) => out.skipped += 1,
            }
        }
        for (bytes, bucket) in by_hash.into_values() {
            if bucket.len() > 1 {
                ready_buckets.push((bytes, bucket));
            }
        }
    }

    // Verify all candidate buckets byte-for-byte in parallel with lockstep batched anchor reads.
    let verified_results: Vec<(Vec<Group>, usize)> = ready_buckets
        .into_par_iter()
        .map_init(
            || (vec![0u8; BUFFER], vec![0u8; BUFFER]),
            |(anchor_buf, cand_buf), (bytes, bucket)| {
                verify_bucket(bytes, bucket, anchor_buf, cand_buf, cancel)
            },
        )
        .collect();
    cancelled(cancel)?;
    for (groups, skipped) in verified_results {
        out.skipped += skipped;
        for group in groups {
            out.recoverable = out.recoverable.saturating_add(group.recoverable);
            out.groups.push(group);
        }
    }
    out.groups.sort_unstable_by(|a, b| {
        b.recoverable
            .cmp(&a.recoverable)
            .then_with(|| a.copies[0].path.cmp(&b.copies[0].path))
    });
    cancelled(cancel)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::tree::ScanTree;
    use std::fs;

    #[test]
    fn verifies_full_contents_and_counts_only_reclaimable_copies() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().to_string_lossy().into_owned();
        let mut tree = ScanTree::new_root(base.clone(), base.clone(), true);
        let original = vec![1; SAMPLE * 3];
        let mut different = original.clone();
        different[SAMPLE + 1] = 2;
        for (name, data) in [
            ("a", &original),
            ("b", &original),
            ("same-sample", &different),
        ] {
            fs::write(dir.path().join(name), data).unwrap();
            tree.add_node(
                0,
                name.into(),
                String::new(),
                data.len() as u64,
                false,
                false,
            );
        }
        fs::hard_link(dir.path().join("a"), dir.path().join("alias-a")).unwrap();
        fs::hard_link(dir.path().join("b"), dir.path().join("outside-scan-b")).unwrap();
        tree.add_node(
            0,
            "alias-a".into(),
            String::new(),
            original.len() as u64,
            false,
            false,
        );
        tree.finalize();
        let cache = tempfile::tempdir().unwrap();
        let snapshot = super::super::snapshots::record(
            cache.path(),
            &[base],
            &tree,
            0,
            &AtomicBool::new(false),
        )
        .unwrap();
        let result = find(&snapshot, &AtomicBool::new(false)).unwrap();
        assert_eq!(
            (result.groups.len(), result.aliases, result.recoverable),
            (1, 1, 0)
        );
        assert_eq!(result.groups[0].copies.len(), 2);
        fs::remove_file(dir.path().join("outside-scan-b")).unwrap();
        let result = find(&snapshot, &AtomicBool::new(false)).unwrap();
        assert_eq!(result.recoverable, original.len() as u64);
    }
}

#[test]
fn rechecks_the_retained_duplicate_before_trash() {
    let root = tempfile::tempdir().unwrap();
    let file = |name| root.path().join(name).to_string_lossy().into_owned();
    let (keep, remove) = (file("keep"), file("remove"));
    std::fs::write(&keep, "abc").unwrap();
    std::fs::write(&remove, "abc").unwrap();
    verify_pair(&keep, &remove, 3).unwrap();
    assert!(verify_pair(&keep, &keep, 3).is_err());
    std::fs::write(&keep, "abd").unwrap();
    assert!(verify_pair(&keep, &remove, 3).is_err());
    std::fs::remove_file(&keep).unwrap();
    assert!(verify_pair(&keep, &remove, 3).is_err());
}
