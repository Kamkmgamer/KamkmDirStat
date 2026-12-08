//! Saving an index to a file and reading it back. Port of `internal/search/index_io.go`;
//! the file format is Go's `KDSIDX2` byte for byte, so either app can read the other's.
//!
//! Layout: the magic `KDSIDX2\n`; uvarints for the entry count, name bytes, folder count,
//! type count and the live flag; every name in entry order; then little-endian arrays of
//! name lengths (u16), parents (i32), folder ids (i32, not for a live index), the folder
//! table (i32) and sizes (i64); the info bytes; and the type list (uvarint-prefixed
//! extension and kind, uvarint files, zigzag varint size).

// The UI moves to this API in a later round; until then parts of it are only used by tests.
#![allow(dead_code)]

use super::{INFO_GONE, Index, IndexData, TypeStat, TypesState};
use std::io::{BufReader, BufWriter, Read, Write};
use std::sync::{Mutex, RwLock};

const INDEX_MAGIC: &[u8] = b"KDSIDX2\n";

/// The error for an index file that cannot be read.
pub const INDEX_DAMAGED: &str = "The search index file is damaged.";

pub(crate) fn put_uvarint(b: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        b.push(v as u8 | 0x80);
        v >>= 7;
    }
    b.push(v as u8);
}

pub(crate) fn put_varint(b: &mut Vec<u8>, v: i64) {
    let mut ux = (v as u64) << 1;
    if v < 0 {
        ux = !ux;
    }
    put_uvarint(b, ux);
}

/// Decodes a uvarint at the start of `b`, as Go's `binary.Uvarint`: `None` when the buffer
/// ends first or the value overflows 64 bits.
pub(crate) fn uvarint(b: &[u8]) -> Option<(u64, usize)> {
    let mut x = 0u64;
    let mut s = 0u32;
    for (i, &c) in b.iter().enumerate() {
        if i == 10 {
            return None;
        }
        if c < 0x80 {
            if i == 9 && c > 1 {
                return None;
            }
            return Some((x | (c as u64) << s, i + 1));
        }
        x |= ((c & 0x7f) as u64) << s;
        s += 7;
    }
    None
}

/// Decodes a zigzag varint at the start of `b`, as Go's `binary.Varint`.
pub(crate) fn varint(b: &[u8]) -> Option<(i64, usize)> {
    let (ux, n) = uvarint(b)?;
    let mut x = (ux >> 1) as i64;
    if ux & 1 != 0 {
        x = !x;
    }
    Some((x, n))
}

fn read_uvarint(r: &mut impl Read) -> Option<u64> {
    let mut x = 0u64;
    let mut s = 0u32;
    for i in 0..10 {
        let mut b = [0u8];
        r.read_exact(&mut b).ok()?;
        let c = b[0];
        if c < 0x80 {
            if i == 9 && c > 1 {
                return None;
            }
            return Some(x | (c as u64) << s);
        }
        x |= ((c & 0x7f) as u64) << s;
        s += 7;
    }
    None
}

fn read_varint(r: &mut impl Read) -> Option<i64> {
    let ux = read_uvarint(r)?;
    let mut x = (ux >> 1) as i64;
    if ux & 1 != 0 {
        x = !x;
    }
    Some(x)
}

impl Index {
    /// Writes the index so it can be dropped from memory and read back with
    /// [`read_index`]. A live index may be changed while it is saved; the file holds it as
    /// it was at one moment.
    pub fn save(&self, dst: impl Write) -> std::io::Result<()> {
        let x = self.read();
        let types_guard;
        let types: &[TypeStat] = if self.live {
            &[]
        } else {
            types_guard = self.types.lock().unwrap_or_else(|e| e.into_inner());
            &types_guard.types
        };
        let mut w = BufWriter::with_capacity(1 << 20, dst);
        let name_bytes = x.names.len() - x.unused;
        let mut head = INDEX_MAGIC.to_vec();
        for v in [
            x.info.len(),
            name_bytes,
            x.folder.len(),
            types.len(),
            self.live as usize,
        ] {
            put_uvarint(&mut head, v as u64);
        }
        w.write_all(&head)?;
        // Names are written in entry order without the gaps left by changes.
        let mut written = 0;
        for (i, &info) in x.info.iter().enumerate() {
            if info & INFO_GONE == 0 {
                let n = x.name(i);
                w.write_all(n)?;
                written += n.len();
            }
        }
        if written != name_bytes {
            return Err(std::io::Error::other("search index names do not add up"));
        }
        let mut buf: Vec<u8> = Vec::with_capacity(64 << 10);
        let flush = |buf: &mut Vec<u8>, w: &mut BufWriter<_>, force: bool| -> std::io::Result<()> {
            if force || buf.len() >= 60 << 10 {
                w.write_all(buf)?;
                buf.clear();
            }
            Ok(())
        };
        for (i, &v) in x.nlen.iter().enumerate() {
            let v = if x.info[i] & INFO_GONE != 0 { 0 } else { v };
            buf.extend_from_slice(&v.to_le_bytes());
            flush(&mut buf, &mut w, false)?;
        }
        for list in [&x.parent, &x.id, &x.folder] {
            for &v in list.iter() {
                buf.extend_from_slice(&(v as u32).to_le_bytes());
                flush(&mut buf, &mut w, false)?;
            }
        }
        for &v in &x.size {
            buf.extend_from_slice(&(v as u64).to_le_bytes());
            flush(&mut buf, &mut w, false)?;
        }
        flush(&mut buf, &mut w, true)?;
        w.write_all(&x.info)?;
        for t in types {
            put_uvarint(&mut buf, t.ext.len() as u64);
            buf.extend_from_slice(t.ext.as_bytes());
            put_uvarint(&mut buf, t.kind.len() as u64);
            buf.extend_from_slice(t.kind.as_bytes());
            put_uvarint(&mut buf, t.files);
            put_varint(&mut buf, t.size);
        }
        flush(&mut buf, &mut w, true)?;
        w.flush()
    }
}

/// Reads an index saved by [`Index::save`] (or by the Go app).
pub fn read_index(src: impl Read) -> Result<Index, String> {
    read(src).ok_or_else(|| INDEX_DAMAGED.to_string())
}

fn read_le<const W: usize, T>(r: &mut impl Read, count: usize, conv: impl Fn([u8; W]) -> T) -> Option<Vec<T>> {
    let mut out = Vec::with_capacity(count.min(1 << 24));
    let mut buf = vec![0u8; 64 << 10];
    let mut left = count;
    while left > 0 {
        let k = left.min(buf.len() / W);
        let b = &mut buf[..k * W];
        r.read_exact(b).ok()?;
        for c in b.chunks_exact(W) {
            out.push(conv(c.try_into().unwrap()));
        }
        left -= k;
    }
    Some(out)
}

fn read(src: impl Read) -> Option<Index> {
    let mut r = BufReader::with_capacity(1 << 20, src);
    let mut magic = [0u8; 8];
    r.read_exact(&mut magic).ok()?;
    if magic != INDEX_MAGIC {
        return None;
    }
    let mut counts = [0usize; 5];
    for c in counts.iter_mut() {
        let v = read_uvarint(&mut r)?;
        if v > 1 << 32 {
            return None;
        }
        *c = v as usize;
    }
    let [n, name_bytes, folders, types, live] = counts;
    let live = live == 1;
    if n > (1 << 31) - 1 || live && folders != 0 {
        return None;
    }
    // Read the names in steps so a damaged count cannot ask for a huge buffer up front.
    let mut names = Vec::with_capacity(name_bytes.min(1 << 26));
    (&mut r).take(name_bytes as u64).read_to_end(&mut names).ok()?;
    if names.len() != name_bytes {
        return None;
    }
    let nlen = read_le(&mut r, n, u16::from_le_bytes)?;
    let mut start = Vec::with_capacity(n);
    let mut offset = 0usize;
    for &l in &nlen {
        start.push(offset.min(u32::MAX as usize) as u32);
        offset += l as usize;
    }
    if offset != name_bytes {
        return None;
    }
    let parent = read_le(&mut r, n, i32::from_le_bytes)?;
    let id = if live { Vec::new() } else { read_le(&mut r, n, i32::from_le_bytes)? };
    let folder = read_le(&mut r, folders, i32::from_le_bytes)?;
    let size = read_le(&mut r, n, i64::from_le_bytes)?;
    let mut info = vec![0u8; n];
    r.read_exact(&mut info).ok()?;
    let str = |r: &mut BufReader<_>| -> Option<String> {
        let l = read_uvarint(r)?;
        if l > 1 << 16 {
            return None;
        }
        let mut b = vec![0u8; l as usize];
        r.read_exact(&mut b).ok()?;
        String::from_utf8(b).ok()
    };
    let mut type_list = Vec::with_capacity(types.min(1 << 16));
    for _ in 0..types {
        let ext = str(&mut r)?;
        let kind = str(&mut r)?;
        let files = read_uvarint(&mut r)?;
        let size = read_varint(&mut r)?;
        type_list.push(TypeStat { ext, kind, files, size });
    }
    // Ids must stay in range, so a damaged file cannot make a search panic.
    if folder.iter().any(|&e| e < -1 || e as i64 >= n as i64) {
        return None;
    }
    let ids = if live { n } else { folder.len() };
    let mut used = 0;
    for i in 0..n {
        if parent[i] < -1 || parent[i] as i64 >= ids as i64 {
            return None;
        }
        if info[i] & INFO_GONE == 0 {
            if live {
                used += 1;
            }
        } else if nlen[i] != 0 {
            return None;
        }
    }
    if !live {
        // Folder ids of entries index the folder table when a hit is turned into a path.
        if id.iter().any(|&v| v < -1) {
            return None;
        }
    }
    Some(Index {
        data: RwLock::new(IndexData {
            names,
            start,
            nlen,
            parent,
            id,
            size,
            info,
            folder,
            used,
            unused: 0,
        }),
        types: Mutex::new(TypesState { types: type_list, stale: live }),
        live,
    })
}
