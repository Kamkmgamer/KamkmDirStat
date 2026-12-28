//! Builds the scan tree from a parsed MFT, ported from `ntfs_tree.go`.

use super::{DIR, Index, LINK, NAMED, USED};
use crate::backend::tree::ScanTree;

/// The full path of `name` inside the folder whose full path is `parent`.
pub(crate) fn join_path(parent: &str, sep: char, name: &str) -> String {
    let mut p = String::with_capacity(parent.len() + 1 + name.len());
    p.push_str(parent);
    if !parent.is_empty() && !parent.ends_with(sep) {
        p.push(sep);
    }
    p.push_str(name);
    p
}

/// Adds everything beneath the record `root` to the tree under the node `top` and returns
/// how many files it added. The NTFS system files, records 0 to 15 other than the root
/// folder, are left out because folder listings do not show them either. Each file is
/// added once, at its first long name, so hard links are counted once.
pub fn add_mft_to_tree(idx: &Index, t: &mut ScanTree, top: usize, root: u32) -> usize {
    const UNKNOWN: u32 = u32::MAX;
    const OUTSIDE: u32 = u32::MAX - 1;
    let entries = &idx.entries;
    let len = entries.len();
    if root as usize >= len {
        return 0;
    }
    // Pre-reserve the ScanTree SoA arrays and contiguous name arena once to avoid repeated
    // multi-million-node reallocations.
    let mut active_est = 0usize;
    let mut active_name_bytes = 0usize;
    for e in entries.iter().skip(16) {
        if e.flags & (USED | NAMED) == USED | NAMED && e.flags & LINK == 0 {
            active_est += 1;
            active_name_bytes = active_name_bytes.saturating_add(e.name_len as usize);
        }
    }
    t.reserve(active_est, active_name_bytes);

    // Compact 4 B/record directory-record -> ScanTree node id table (UNKNOWN / OUTSIDE sentinels).
    let mut dir_node = vec![UNKNOWN; len];
    dir_node[root as usize] = top as u32;
    let mut chain: Vec<u32> = Vec::new();

    // resolve returns the tree node for directory record r, creating it and any missing
    // parents, or None if r is not beneath root.
    let mut resolve = |t: &mut ScanTree, mut r: u32| -> Option<usize> {
        if (r as usize) < len {
            let fast = dir_node[r as usize];
            if fast < OUTSIDE {
                return Some(fast as usize);
            }
            if fast == OUTSIDE {
                return None;
            }
        }
        chain.clear();
        loop {
            if r as usize >= len {
                break;
            }
            let st = dir_node[r as usize];
            if st != UNKNOWN {
                break;
            }
            let e = &entries[r as usize];
            if r < 16
                || e.flags & (USED | DIR | NAMED) != USED | DIR | NAMED
                || e.flags & LINK != 0
                || chain.len() > 4096
            {
                break;
            }
            chain.push(r);
            let parent = e.parent;
            if parent as usize >= len || entries[parent as usize].seq != e.parent_seq || parent == r
            {
                r = len as u32; // the parent was deleted and its record reused
                continue;
            }
            r = parent;
        }
        let mut node = if (r as usize) < len && dir_node[r as usize] < OUTSIDE {
            Some(dir_node[r as usize] as usize)
        } else {
            None
        };
        for &c in chain.iter().rev() {
            let Some(parent_node) = node else {
                dir_node[c as usize] = OUTSIDE;
                continue;
            };
            // Inherit path from `top` via parent chain (zero per-dir String allocation).
            let id = t.add_node_str(parent_node, idx.name(c as usize), "", 0, true, false);
            dir_node[c as usize] = id as u32;
            node = Some(id);
        }
        node
    };

    let mut files = 0;
    for (r, e) in entries.iter().enumerate() {
        if r < 16 || e.flags & (USED | NAMED) != USED | NAMED || e.flags & LINK != 0 {
            continue;
        }
        if e.flags & DIR != 0 {
            resolve(t, r as u32);
            continue;
        }
        let parent = e.parent;
        if parent as usize >= len || entries[parent as usize].seq != e.parent_seq {
            continue;
        }
        if let Some(node) = resolve(t, parent) {
            t.add_node_str(node, idx.name(r), "", e.size.max(0) as u64, false, false);
            files += 1;
        }
    }
    files
}
