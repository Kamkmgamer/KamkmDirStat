use super::snapshots::{Reader, Snapshot, cancelled};
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::SystemTime;

const SAMPLE: usize = 16 * 1024;
const BUFFER: usize = 128 * 1024;
type Identity = (u64, u64);

#[derive(PartialEq, Eq)]
struct Stamp {
    id: Identity,
    links: u64,
    bytes: u64,
    modified: SystemTime,
}

#[cfg(unix)]
fn file_identity(_file: &File, meta: &std::fs::Metadata) -> io::Result<(Identity, u64)> {
    use std::os::unix::fs::MetadataExt;
    Ok(((meta.dev(), meta.ino()), meta.nlink()))
}

#[cfg(windows)]
fn file_identity(file: &File, meta: &std::fs::Metadata) -> io::Result<(Identity, u64)> {
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    if meta.file_attributes() & 0x400 != 0 {
        return Err(io::Error::other("Reparse point."));
    }
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // The borrowed handle is valid for the duration of this call.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
        .map_err(io::Error::other)?;
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    if index == 0 || info.nNumberOfLinks == 0 {
        return Err(io::Error::other("File identity unavailable."));
    }
    Ok((
        (u64::from(info.dwVolumeSerialNumber), index),
        u64::from(info.nNumberOfLinks),
    ))
}

fn stamp(file: &File) -> io::Result<Stamp> {
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("Not a regular file."));
    }
    let (id, links) = file_identity(file, &meta)?;
    Ok(Stamp {
        id,
        links,
        bytes: meta.len(),
        modified: meta.modified()?,
    })
}

fn open(path: &str, bytes: u64) -> io::Result<(File, Stamp)> {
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

fn same(
    a: &Candidate,
    b: &Candidate,
    left: &mut [u8],
    right: &mut [u8],
    cancel: &AtomicBool,
) -> io::Result<bool> {
    let (mut fa, mut fb) = (reopen(a)?, reopen(b)?);
    let mut remaining = a.stamp.bytes;
    while remaining != 0 {
        cancelled(cancel)?;
        let count = remaining.min(left.len() as u64) as usize;
        fa.read_exact(&mut left[..count])?;
        fb.read_exact(&mut right[..count])?;
        if left[..count] != right[..count] {
            return Ok(false);
        }
        remaining -= count as u64;
    }
    unchanged(&fa, &a.stamp)?;
    unchanged(&fb, &b.stamp)?;
    Ok(true)
}

pub(super) fn find(snapshot: &Snapshot, cancel: &AtomicBool) -> io::Result<Duplicates> {
    let mut out = Duplicates::default();
    let mut sizes = HashMap::<u64, bool>::new();
    let mut input = Reader::open(&snapshot.path)?;
    while let Some(entry) = input.next()? {
        cancelled(cancel)?;
        if entry.bytes > 0 {
            sizes
                .entry(entry.bytes)
                .and_modify(|repeated| *repeated = true)
                .or_insert(false);
        }
    }
    sizes.retain(|_, repeated| *repeated);
    let mut sample_inputs = Vec::new();
    let mut input = Reader::open(&snapshot.path)?;
    while let Some(entry) = input.next()? {
        cancelled(cancel)?;
        if sizes.contains_key(&entry.bytes) {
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

    let (mut left, mut right) = (vec![0; BUFFER], vec![0; BUFFER]);
    for ((bytes, sampled), candidates) in fingerprints {
        cancelled(cancel)?;
        if candidates.len() < 2 {
            continue;
        }
        let mut buckets = HashMap::<_, Vec<Candidate>>::new();
        if bytes <= 2 * SAMPLE as u64 {
            buckets.insert(sampled, candidates);
        } else {
            let hashed: Vec<(Candidate, io::Result<[u8; 32]>)> = candidates
                .into_par_iter()
                .map_init(
                    || vec![0u8; BUFFER],
                    |buf, candidate| {
                        let hash = fingerprint(&candidate, buf, cancel);
                        (candidate, hash)
                    },
                )
                .collect();
            cancelled(cancel)?;
            for (candidate, hash) in hashed {
                match hash {
                    Ok(hash) => buckets.entry(hash).or_default().push(candidate),
                    Err(_) => out.skipped += 1,
                }
            }
        }
        for mut bucket in buckets.into_values().filter(|items| items.len() > 1) {
            bucket.sort_unstable_by(|a, b| a.path.cmp(&b.path));
            let mut verified: Vec<Vec<Candidate>> = Vec::new();
            for candidate in bucket {
                cancelled(cancel)?;
                let mut matching = None;
                for (index, group) in verified.iter_mut().enumerate() {
                    while group.last().is_some_and(|anchor| reopen(anchor).is_err()) {
                        group.pop();
                        out.skipped += 1;
                    }
                    if let Some(anchor) = group.last() {
                        match same(anchor, &candidate, &mut left, &mut right, cancel) {
                            Ok(true) => {
                                matching = Some(index);
                                break;
                            }
                            Ok(false) => {}
                            Err(_) => {
                                out.skipped += 1;
                                matching = Some(usize::MAX);
                                break;
                            }
                        }
                    }
                }
                match matching {
                    Some(usize::MAX) => {}
                    Some(index) => verified[index].push(candidate),
                    None => verified.push(vec![candidate]),
                }
            }
            for group in verified {
                let mut copies = Vec::new();
                for candidate in group {
                    cancelled(cancel)?;
                    if reopen(&candidate).is_ok() {
                        copies.push(Copy {
                            path: candidate.path,
                            links: candidate.stamp.links,
                        });
                    } else {
                        out.skipped += 1;
                    }
                }
                if copies.len() > 1 {
                    let single = copies.iter().filter(|copy| copy.links == 1).count();
                    let recoverable = bytes.saturating_mul(single.min(copies.len() - 1) as u64);
                    out.recoverable = out.recoverable.saturating_add(recoverable);
                    out.groups.push(Group {
                        bytes,
                        copies,
                        recoverable,
                    });
                }
            }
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
