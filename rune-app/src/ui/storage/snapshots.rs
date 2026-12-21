use crate::backend::tree::ScanTree;
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

const RETENTION: usize = 8;
pub(super) const PAGE_SIZE: usize = 100;
const CHANGE_LIMIT: usize = 500;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Header {
    pub at: i64,
    pub bytes: u64,
    pub files: usize,
    pub incomplete: bool,
}

#[derive(Clone)]
pub(super) struct Snapshot {
    pub header: Header,
    pub path: PathBuf,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Record {
    pub path: String,
    pub bytes: u64,
}

fn key(path: &str) -> (&str, &str) {
    path.rsplit_once(std::path::MAIN_SEPARATOR)
        .unwrap_or(("", path))
}

fn json_line<T: Serialize>(out: &mut impl Write, value: &T) -> io::Result<()> {
    serde_json::to_writer(&mut *out, value)?;
    out.write_all(b"\n")
}

fn read_line<T: DeserializeOwned>(
    input: &mut impl BufRead,
    line: &mut Vec<u8>,
) -> io::Result<Option<T>> {
    line.clear();
    if input.read_until(b'\n', line)? == 0 {
        return Ok(None);
    }
    Ok(Some(serde_json::from_slice(line)?))
}

pub(super) struct Reader {
    input: BufReader<GzDecoder<BufReader<File>>>,
    line: Vec<u8>,
    pub header: Header,
}

impl Reader {
    pub fn open(path: &Path) -> io::Result<Self> {
        let mut input = BufReader::new(GzDecoder::new(BufReader::new(File::open(path)?)));
        let mut line = Vec::new();
        let header = read_line(&mut input, &mut line)?
            .ok_or_else(|| io::Error::other("Empty scan snapshot."))?;
        Ok(Self {
            input,
            line,
            header,
        })
    }

    pub fn next(&mut self) -> io::Result<Option<Record>> {
        read_line(&mut self.input, &mut self.line)
    }
}

pub(super) fn cancelled(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(AtomicOrdering::Relaxed) {
        Err(io::Error::other("Cancelled."))
    } else {
        Ok(())
    }
}

pub(super) fn record(
    base: &Path,
    roots: &[String],
    tree: &ScanTree,
    errors: usize,
    cancel: &AtomicBool,
) -> io::Result<Snapshot> {
    cancelled(cancel)?;
    let mut roots = roots.to_vec();
    // Windows directories can opt into case sensitivity. Retain the scanner's spelling.
    roots.sort_unstable();
    roots.dedup();
    let key = Sha256::digest(serde_json::to_vec(&roots)?);
    let folder = base.join(data_encoding::HEXLOWER.encode(&key));
    fs::create_dir_all(&folder)?;
    let root = &tree.nodes[tree.root];
    let mut folders: Vec<_> = tree
        .nodes
        .iter()
        .filter(|node| node.is_dir && !node.deleted)
        .collect();
    folders.sort_unstable_by(|a, b| {
        a.full_path
            .trim_end_matches(tree.separator)
            .cmp(b.full_path.trim_end_matches(tree.separator))
    });
    let header = Header {
        at: chrono::Utc::now().timestamp_millis(),
        bytes: root.size,
        files: root.files,
        incomplete: root.incomplete || errors != 0,
    };
    let mut tmp = tempfile::Builder::new()
        .prefix("scan-")
        .suffix(".tmp")
        .tempfile_in(&folder)?;
    {
        let mut out = GzEncoder::new(BufWriter::new(tmp.as_file_mut()), Compression::fast());
        json_line(&mut out, &header)?;
        let mut files = Vec::new();
        for folder in folders {
            cancelled(cancel)?;
            files.extend(
                folder
                    .children
                    .iter()
                    .map(|&id| &tree.nodes[id])
                    .filter(|n| !n.is_dir && !n.deleted),
            );
            files.sort_unstable_by(|a, b| a.name.cmp(&b.name));
            for file in files.drain(..) {
                cancelled(cancel)?;
                json_line(
                    &mut out,
                    &Record {
                        path: tree.path_of(file.id),
                        bytes: file.size,
                    },
                )?;
            }
        }
        out.finish()?.flush()?;
    }
    let stem = tmp.path().file_stem().unwrap_or_default().to_string_lossy();
    let path = folder.join(format!("{:016}-{stem}.scan.gz", header.at));
    cancelled(cancel)?;
    tmp.persist_noclobber(&path)?;
    if let Ok(paths) = paths(&folder) {
        for old in paths.into_iter().skip(RETENTION) {
            let _ = fs::remove_file(old);
        }
    }
    Ok(Snapshot { header, path })
}

fn paths(folder: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths: Vec<_> = fs::read_dir(folder)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().ends_with(".scan.gz"))
        })
        .collect();
    paths.sort_unstable_by(|a, b| b.cmp(a));
    Ok(paths)
}

pub(super) fn history(
    current: &Snapshot,
    cancel: &AtomicBool,
) -> io::Result<(Vec<Snapshot>, usize)> {
    let mut answer = Vec::new();
    let mut unreadable = 0;
    let dir = current
        .path
        .parent()
        .ok_or_else(|| io::Error::other("Missing scan history folder."))?;
    for path in paths(dir)?.into_iter().filter(|path| path < &current.path) {
        cancelled(cancel)?;
        match Reader::open(&path) {
            Ok(reader) => answer.push(Snapshot {
                header: reader.header,
                path,
            }),
            Err(_) => unreadable += 1,
        }
    }
    Ok((answer, unreadable))
}

pub(super) struct Change {
    pub path: String,
    pub before: Option<u64>,
    pub after: Option<u64>,
}

impl Change {
    pub fn delta(&self) -> i128 {
        i128::from(self.after.unwrap_or(0)) - i128::from(self.before.unwrap_or(0))
    }
}

#[derive(Default)]
pub(super) struct Changes {
    pub count: usize,
    pub rows: Vec<Change>,
}

impl Changes {
    fn add(&mut self, row: Change) {
        self.count += 1;
        self.rows.push(row);
        if self.rows.len() == CHANGE_LIMIT * 2 {
            self.trim();
        }
    }

    fn trim(&mut self) {
        self.rows.sort_unstable_by(|a, b| {
            b.delta()
                .abs()
                .cmp(&a.delta().abs())
                .then_with(|| a.path.cmp(&b.path))
        });
        self.rows.truncate(CHANGE_LIMIT);
    }
}

#[derive(Default)]
pub(super) struct Comparison {
    pub added: Changes,
    pub removed: Changes,
    pub changed: Changes,
    pub growth: Changes,
}

pub(super) fn compare(
    old: &Snapshot,
    new: &Snapshot,
    cancel: &AtomicBool,
) -> io::Result<Comparison> {
    let (mut old, mut new) = (Reader::open(&old.path)?, Reader::open(&new.path)?);
    let (mut before, mut after) = (old.next()?, new.next()?);
    let mut out = Comparison::default();
    while before.is_some() || after.is_some() {
        cancelled(cancel)?;
        let order = match (&before, &after) {
            (Some(a), Some(b)) => key(&a.path).cmp(&key(&b.path)),
            (Some(_), None) => Ordering::Less,
            _ => Ordering::Greater,
        };
        let change = match order {
            Ordering::Less => {
                let a = before.take().unwrap();
                out.removed.add(Change {
                    path: a.path,
                    before: Some(a.bytes),
                    after: None,
                });
                before = old.next()?;
                continue;
            }
            Ordering::Greater => {
                let b = after.take().unwrap();
                after = new.next()?;
                Change {
                    path: b.path,
                    before: None,
                    after: Some(b.bytes),
                }
            }
            Ordering::Equal => {
                let a = before.take().unwrap();
                let b = after.take().unwrap();
                before = old.next()?;
                after = new.next()?;
                if a.bytes == b.bytes {
                    continue;
                }
                Change {
                    path: b.path,
                    before: Some(a.bytes),
                    after: Some(b.bytes),
                }
            }
        };
        if change.delta() > 0 {
            out.growth.add(Change {
                path: change.path.clone(),
                before: change.before,
                after: change.after,
            });
        }
        if change.before.is_some() {
            out.changed.add(change);
        } else {
            out.added.add(change);
        }
    }
    for rows in [
        &mut out.added,
        &mut out.removed,
        &mut out.changed,
        &mut out.growth,
    ] {
        rows.trim();
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_paths_in_order_even_when_folders_share_a_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().to_string_lossy().into_owned();
        let snap = |items: &[(&str, u64)], errors| {
            let mut tree = ScanTree::new_root(base.clone(), base.clone(), true);
            let sibling = tree.add_node(
                0,
                "a-1".into(),
                dir.path().join("a-1").to_string_lossy().into_owned(),
                0,
                true,
                false,
            );
            let sub = tree.add_node(
                0,
                "a".into(),
                dir.path().join("a").to_string_lossy().into_owned(),
                0,
                true,
                false,
            );
            for (i, (name, bytes)) in items.iter().enumerate() {
                tree.add_node(
                    if i % 2 == 0 { sub } else { sibling },
                    (*name).into(),
                    String::new(),
                    *bytes,
                    false,
                    false,
                );
            }
            tree.finalize();
            record(
                dir.path(),
                std::slice::from_ref(&base),
                &tree,
                errors,
                &AtomicBool::new(false),
            )
            .unwrap()
        };
        let old = snap(
            &[("removed", 4), ("grew", 5), ("shrunk", 9), ("same", 10)],
            0,
        );
        let new = snap(&[("added", 3), ("grew", 8), ("shrunk", 1), ("same", 10)], 1);
        let cancel = AtomicBool::new(false);
        let c = compare(&old, &new, &cancel).unwrap();
        assert_eq!(
            (
                c.added.count,
                c.removed.count,
                c.changed.count,
                c.growth.count
            ),
            (1, 1, 2, 2)
        );
        assert_eq!(c.changed.rows[0].delta(), -8);
        assert!(new.header.incomplete);
        cancel.store(true, AtomicOrdering::Relaxed);
        assert!(compare(&old, &new, &cancel).is_err());
    }
}
