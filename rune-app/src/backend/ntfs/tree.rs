//! Builds the scan tree from a parsed MFT, ported from `ntfs_tree.go`.

use super::{DIR, Index, LINK, NAMED, USED};
use crate::backend::tree::ScanTree;
use std::collections::HashMap;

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
    const UNKNOWN: u8 = 0;
    const INSIDE: u8 = 1;
    const OUTSIDE: u8 = 2;
    let entries = &idx.entries;
    let len = entries.len();
    if root as usize >= len {
        return 0;
    }
    let mut state = vec![UNKNOWN; len];
    let mut nodes: HashMap<u32, usize> = HashMap::new();
    state[root as usize] = INSIDE;
    nodes.insert(root, top);
    let mut chain: Vec<u32> = Vec::new();
    let sep = t.separator;

    // resolve returns the tree node for directory record r, creating it and any missing
    // parents, or None if r is not beneath root.
    let mut resolve = |t: &mut ScanTree, mut r: u32| -> Option<usize> {
        chain.clear();
        loop {
            if r as usize >= len || state[r as usize] == INSIDE {
                break;
            }
            let e = &entries[r as usize];
            if state[r as usize] == OUTSIDE
                || r < 16
                || e.flags & (USED | DIR | NAMED) != USED | DIR | NAMED
                || e.flags & LINK != 0
                || chain.len() > 4096
            {
                break;
            }
            chain.push(r);
            let parent = e.parent;
            if parent as usize >= len || entries[parent as usize].seq != e.parent_seq || parent == r {
                r = len as u32; // the parent was deleted and its record reused
                continue;
            }
            r = parent;
        }
        let mut node = if (r as usize) < len && state[r as usize] == INSIDE {
            nodes.get(&r).copied()
        } else {
            None
        };
        for &c in chain.iter().rev() {
            let Some(parent_node) = node else {
                state[c as usize] = OUTSIDE;
                continue;
            };
            let name = entries[c as usize].name.clone();
            let path = join_path(&t.nodes[parent_node].full_path, sep, &name);
            let id = t.add_node(parent_node, name, path, 0, true, false);
            state[c as usize] = INSIDE;
            nodes.insert(c, id);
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
            // Files keep no path of their own (see `ScanTree::path_of`).
            t.add_node(node, e.name.clone(), String::new(), e.size.max(0) as u64, false, false);
            files += 1;
        }
    }
    files
}
