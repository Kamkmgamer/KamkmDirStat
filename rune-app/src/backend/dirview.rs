//! The report of one scanned folder that the window shows: its largest entries and a
//! treemap of what is beneath it. Port of `internal/dirview/dirview.go`.
//!
//! The shape and the JSON field names match the Go app exactly (the native server scanner
//! and `remote_report.py` exchange the same JSON), including which fields are left out
//! when empty. `testdata/view.golden.json` in the Go package is checked by the tests.

// The UI moves to this API in a later round; until then parts of it are only used by tests.
#![allow(dead_code)]

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// Entries listed for one folder; the rest are only counted ("N smaller items").
pub const ENTRY_LIMIT: usize = 500;
/// Blocks in one treemap.
pub const MAP_NODE_LIMIT: usize = 12_000;
/// Entries smaller than 1/MAP_DETAIL of the folder are merged into its remainder.
pub const MAP_DETAIL: i64 = 4_000;

fn is_false(b: &bool) -> bool {
    !*b
}
fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}
fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}
fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}
fn null_as_empty_vec<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(d)?.unwrap_or_default())
}

/// One folder of the trail from the scan root down to the viewed folder.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Crumb {
    pub id: usize,
    pub name: String,
}

/// One listed entry of a folder. `id` is the folder id for folders and 0 for files.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    pub size: i64,
    #[serde(rename = "dir", default, skip_serializing_if = "is_false")]
    pub directory: bool,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub id: usize,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub files: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub incomplete: bool,
}

/// Treemap data. Short keys keep the payload small; `o` is the combined size of children
/// too small to draw (or past the block budget).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MapNode {
    pub n: String,
    pub s: i64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub d: bool,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub i: usize,
    #[serde(default, deserialize_with = "null_as_empty_vec", skip_serializing_if = "Vec::is_empty")]
    pub c: Vec<MapNode>,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub o: i64,
}

/// One folder of a scan as the window shows it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct View {
    pub id: usize,
    #[serde(default, deserialize_with = "null_as_empty_vec")]
    pub trail: Vec<Crumb>,
    pub size: i64,
    pub files: u64,
    /// Every entry of the folder, including those not listed.
    pub items: usize,
    #[serde(default, skip_serializing_if = "is_false")]
    pub incomplete: bool,
    /// The largest `ENTRY_LIMIT` entries, largest first.
    #[serde(default, deserialize_with = "null_as_empty_vec")]
    pub entries: Vec<Entry>,
    #[serde(rename = "moreCount", default, skip_serializing_if = "is_zero_usize")]
    pub more_count: usize,
    #[serde(rename = "moreSize", default, skip_serializing_if = "is_zero_i64")]
    pub more_size: i64,
    pub map: Option<MapNode>,
}

/// What a view needs to know about one scanned entry. `id` is a folder's number in the
/// scan and 0 for files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Item<'a> {
    pub name: &'a str,
    pub size: i64,
    pub files: u64,
    pub directory: bool,
    pub id: usize,
    pub incomplete: bool,
}

/// Reads a scan whose entries are held as values of type `Node`.
pub trait Source {
    type Node;
    fn item<'a>(&'a self, n: &'a Self::Node) -> Item<'a>;
    /// A folder's entries, largest first.
    fn children(&self, n: &Self::Node) -> Result<Vec<Self::Node>, String>;

    /// A folder's entries with `size >= threshold` (up to `limit` items), largest first,
    /// together with the combined size of all remaining entries. Sources backed by sorted
    /// records can override this to skip decoding entries below `threshold`.
    fn map_children(
        &self,
        n: &Self::Node,
        threshold: i64,
        limit: usize,
    ) -> Result<(Vec<Self::Node>, i64), String> {
        let kids = self.children(n)?;
        let mut kept = Vec::new();
        let mut other = 0i64;
        for kid in kids {
            let s = self.item(&kid).size;
            if s < threshold || kept.len() >= limit {
                other += s;
            } else {
                kept.push(kid);
            }
        }
        Ok((kept, other))
    }
}

/// Makes the view of one folder. `trail` names the folders from the scan root down to it,
/// and `kids` are its entries, largest first.
pub fn build<S: Source>(
    src: &S,
    trail: Vec<Crumb>,
    folder: &S::Node,
    kids: Vec<S::Node>,
) -> Result<View, String> {
    let total = kids.len();
    build_with_prefix(src, trail, folder, kids, total, 0)
}

/// Like [`build`], when the caller only decoded a largest-first prefix of `folder`'s
/// children (`kids`, at least `total_items.min(ENTRY_LIMIT)` items plus any further items
/// with `size >= (folder.size / MAP_DETAIL).max(1)` up to `MAP_NODE_LIMIT`).
/// `total_items` is the folder's full child count and `remaining_size` is the combined
/// size of the undecoded tail `kids.len()..total_items`.
pub fn build_with_prefix<S: Source>(
    src: &S,
    trail: Vec<Crumb>,
    folder: &S::Node,
    kids: Vec<S::Node>,
    total_items: usize,
    remaining_size: i64,
) -> Result<View, String> {
    let f = src.item(folder);
    let mut v = View {
        id: f.id,
        trail,
        size: f.size,
        files: f.files,
        items: total_items,
        incomplete: f.incomplete,
        entries: Vec::with_capacity(total_items.min(ENTRY_LIMIT)),
        ..Default::default()
    };
    for (i, kid) in kids.iter().enumerate() {
        let c = src.item(kid);
        if i >= ENTRY_LIMIT {
            v.more_size += c.size;
            continue;
        }
        v.entries.push(Entry {
            name: c.name.to_string(),
            size: c.size,
            directory: c.directory,
            id: if c.directory { c.id } else { 0 },
            files: c.files,
            incomplete: c.incomplete,
        });
    }
    v.more_count = total_items.saturating_sub(ENTRY_LIMIT);
    if v.more_count > 0 {
        v.more_size += remaining_size;
    }

    // The map is filled breadth first so shallow levels get detail before deep ones when
    // the block budget runs out. Nodes live in a flat list first and are nested at the end.
    struct Flat {
        node: MapNode,
        kids: Vec<usize>,
    }
    let mut flat = vec![Flat {
        node: MapNode {
            n: f.name.to_string(),
            s: f.size,
            d: true,
            i: f.id,
            ..Default::default()
        },
        kids: Vec::new(),
    }];
    let threshold = (f.size / MAP_DETAIL).max(1);
    let mut queue: VecDeque<(Option<S::Node>, usize, Option<(Vec<S::Node>, i64)>)> = VecDeque::new();
    queue.push_back((None, 0, Some((kids, remaining_size))));
    let mut budget = MAP_NODE_LIMIT;
    while let Some((node, at, kids)) = queue.pop_front() {
        // Once the node budget is exhausted, no queued folder can expand any children: its
        // entire size goes straight into its own remainder without reading its children.
        if budget == 0 {
            if let Some((kids, other)) = kids {
                flat[at].node.o += other;
                for kid in kids {
                    flat[at].node.o += src.item(&kid).size;
                }
            } else {
                flat[at].node.o += flat[at].node.s;
            }
            continue;
        }
        let (kids, other) = match kids {
            Some((k, rem)) => (k, rem),
            None => src.map_children(node.as_ref().expect("queued folder"), threshold, budget)?,
        };
        flat[at].node.o += other;
        for kid in kids {
            let c = src.item(&kid);
            if c.size < threshold || budget == 0 {
                flat[at].node.o += c.size;
                continue;
            }
            budget -= 1;
            let idx = flat.len();
            let directory = c.directory;
            let size = c.size;
            flat.push(Flat {
                node: MapNode {
                    n: c.name.to_string(),
                    s: size,
                    d: directory,
                    i: if directory { c.id } else { 0 },
                    ..Default::default()
                },
                kids: Vec::new(),
            });
            flat[at].kids.push(idx);
            if directory {
                if budget > 0 {
                    queue.push_back((Some(kid), idx, None));
                } else {
                    flat[idx].node.o = size;
                }
            }
        }
    }
    // Children always come after their parent, so nesting from the end is safe.
    let mut slots: Vec<Option<Flat>> = flat.into_iter().map(Some).collect();
    for i in (0..slots.len()).rev() {
        let kid_ids = match slots[i].as_mut() {
            Some(f) => std::mem::take(&mut f.kids),
            None => continue,
        };
        let mut c = Vec::with_capacity(kid_ids.len());
        for k in kid_ids {
            if let Some(f) = slots[k].take() {
                c.push(f.node);
            }
        }
        if let Some(f) = slots[i].as_mut() {
            f.node.c = c;
        }
    }
    v.map = slots[0].take().map(|f| f.node);
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestNode {
        name: String,
        size: i64,
        files: u64,
        directory: bool,
        id: usize,
        incomplete: bool,
        kids: Vec<std::rc::Rc<TestNode>>,
        fail: bool,
    }
    type N = std::rc::Rc<TestNode>;

    struct TestSource;
    impl Source for TestSource {
        type Node = N;
        fn item<'a>(&'a self, n: &'a N) -> Item<'a> {
            Item {
                name: &n.name,
                size: n.size,
                files: n.files,
                directory: n.directory,
                id: n.id,
                incomplete: n.incomplete,
            }
        }
        fn children(&self, n: &N) -> Result<Vec<N>, String> {
            if n.fail {
                return Err("unreadable".into());
            }
            Ok(n.kids.clone())
        }
    }

    fn file(name: &str, size: i64) -> N {
        N::new(TestNode {
            name: name.into(),
            size,
            files: 1,
            directory: false,
            id: 0,
            incomplete: false,
            kids: vec![],
            fail: false,
        })
    }

    fn dir_with(id: usize, name: &str, kids: Vec<N>, incomplete: bool, fail: bool) -> N {
        N::new(TestNode {
            name: name.into(),
            size: kids.iter().map(|k| k.size).sum(),
            files: kids.iter().map(|k| k.files).sum(),
            directory: true,
            id,
            incomplete,
            kids,
            fail,
        })
    }

    fn dir(id: usize, name: &str, kids: Vec<N>) -> N {
        dir_with(id, name, kids, false, false)
    }

    fn crumb(id: usize, name: &str) -> Crumb {
        Crumb { id, name: name.into() }
    }

    // The window, the native server scanner and remote_report.py all exchange this JSON,
    // so its field names and which fields are left out when empty must not change.
    #[test]
    fn view_json_matches_go_golden_file() {
        let photos = dir(2, "photos", vec![file("a.jpg", 3000), file("b.jpg", 1000)]);
        let empty = dir(3, "empty", vec![]);
        let docs = dir_with(1, "docs", vec![photos, file("notes.txt", 500), empty], true, false);
        let root = dir_with(
            0,
            "/data",
            vec![file("big.iso", 9000), docs.clone(), file("tiny", 1)],
            true,
            false,
        );
        let v = build(&TestSource, vec![crumb(0, "/data"), crumb(1, "docs")], &docs, docs.kids.clone())
            .unwrap();
        let top = build(&TestSource, vec![crumb(0, "/data")], &root, root.kids.clone()).unwrap();
        // Go's encoding/json writes map keys sorted.
        let mut m = std::collections::BTreeMap::new();
        m.insert("root", top);
        m.insert("docs", v);
        let mut got = serde_json::to_string_pretty(&m).unwrap();
        got.push('\n');
        let want = include_str!("../../../internal/dirview/testdata/view.golden.json");
        assert_eq!(got, want.replace("\r\n", "\n"));
        // And it reads back.
        let back: std::collections::BTreeMap<String, View> = serde_json::from_str(want).unwrap();
        assert_eq!(back["root"], m["root"]);
    }

    #[test]
    fn view_limits() {
        let mut kids = Vec::new();
        for i in 0..ENTRY_LIMIT + 200 {
            kids.push(file(&format!("f{i}"), 1000 - i as i64));
        }
        let root = dir(0, "/", kids.clone());
        let v = build(&TestSource, vec![crumb(0, "/")], &root, kids.clone()).unwrap();
        assert_eq!(v.entries.len(), ENTRY_LIMIT);
        assert_eq!(v.more_count, 200);
        assert_eq!(v.items, ENTRY_LIMIT + 200);
        let more: i64 = kids[ENTRY_LIMIT..].iter().map(|k| k.size).sum();
        assert_eq!(v.more_size, more);

        // Entries below 1/MAP_DETAIL of the folder are merged into their folder's remainder.
        let root = dir(0, "/", vec![file("big", 40000), file("kept", 10), file("dust", 9)]);
        let v = build(&TestSource, vec![crumb(0, "/")], &root, root.kids.clone()).unwrap();
        let m = v.map.unwrap();
        assert_eq!((m.c.len(), m.o), (2, 9));

        // Blocks stop at the budget, shallow levels first: three levels of folders use it
        // up, so the files beneath them are merged.
        let mut kids = Vec::new();
        let mut id = 0;
        for _ in 0..MAP_NODE_LIMIT / 3 {
            let mut d = file("f", 1000);
            for _ in 0..3 {
                id += 1;
                d = dir(id, "d", vec![d]);
            }
            kids.push(d);
        }
        let root = dir(0, "/", kids.clone());
        let v = build(&TestSource, vec![crumb(0, "/")], &root, kids).unwrap();
        fn count(m: &MapNode, blocks: &mut usize, other: &mut i64) {
            *other += m.o;
            for c in &m.c {
                *blocks += 1;
                count(c, blocks, other);
            }
        }
        let (mut blocks, mut other) = (0, 0);
        count(v.map.as_ref().unwrap(), &mut blocks, &mut other);
        assert_eq!((blocks, other), (MAP_NODE_LIMIT, root.size));
    }

    #[test]
    fn view_reports_unreadable_folder() {
        let bad = dir_with(1, "bad", vec![file("x", 10)], false, true);
        let root = dir(0, "/", vec![bad]);
        assert!(build(&TestSource, vec![crumb(0, "/")], &root, root.kids.clone()).is_err());
    }
}
