//! The Activity sections' grid layout, a port of the original's `ui/layout.js`.
//!
//! The sections sit in a grid of 12 columns and rows of [`DASH_ROW`] points. Each section
//! covers a number of columns and rows; the grid puts each one, in order, as far up and then
//! as far left as it fits, as CSS grid auto-placement does. In edit mode a section can be
//! dragged to a new place, resized from any edge or corner, or hidden, and the others adjust so
//! no gaps are left. Everything here is pure: it works on a list of section ids and their sizes.

use crate::settings::{ActivityLayout, CardSize};
use std::collections::{BTreeMap, BTreeSet};

/// Height of one grid row, in points.
pub const DASH_ROW: f32 = 44.0;
/// Space between sections, in points.
pub const DASH_GAP: f32 = 12.0;
/// The most rows a section may cover.
pub const DASH_MAX_ROWS: i32 = 24;
/// Below this width each section takes twice its columns, so two quarter-width cards share a row.
pub const NARROW_WIDTH: f32 = 820.0;

/// The sections in their default order.
pub const CARD_IDS: [&str; 9] = ["tile-cpu", "tile-mem", "tile-gpu", "tile-net", "cpu", "mem", "gpu", "net", "procs"];

/// A section's size in columns and rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sz {
    pub w: i32,
    pub h: i32,
}

/// Where a section is placed, in grid cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Pos {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

pub type Sizes = BTreeMap<&'static str, Sz>;

/// The result of placing sections: each one's place, and how many cells are left empty in the
/// rows they cover.
#[derive(Debug, Clone, Default)]
pub struct Placed {
    pub pos: BTreeMap<&'static str, Pos>,
    pub gaps: i32,
}

impl Placed {
    fn at(&self, id: &str) -> Pos {
        self.pos.get(id).copied().unwrap_or_default()
    }
}

/// The section id as a `'static` str, if it is one.
pub fn card_id(id: &str) -> Option<&'static str> {
    CARD_IDS.iter().copied().find(|c| *c == id)
}

pub fn card_title(id: &str) -> &'static str {
    match id {
        "tile-cpu" => "CPU usage",
        "tile-mem" => "Memory usage",
        "tile-gpu" => "GPU usage",
        "tile-net" => "Network traffic",
        "cpu" => "Processor",
        "mem" => "Memory",
        "gpu" => "Graphics",
        "net" => "Network interfaces",
        _ => "Processes",
    }
}

/// Sections shown only when the machine has a GPU.
pub fn gpu_only(id: &str) -> bool {
    matches!(id, "tile-gpu" | "gpu")
}

/// The smallest size of a section.
pub fn min_of(id: &str) -> Sz {
    if id.starts_with("tile-") {
        Sz { w: 2, h: 2 }
    } else if id == "procs" {
        Sz { w: 4, h: 4 }
    } else {
        Sz { w: 3, h: 3 }
    }
}

/// Default sizes, which fill each row with or without a GPU.
pub fn default_size(id: &str, no_gpu: bool) -> Sz {
    let g = no_gpu;
    match id {
        "tile-cpu" | "tile-mem" | "tile-net" => Sz { w: if g { 4 } else { 3 }, h: 3 },
        "tile-gpu" => Sz { w: 3, h: 3 },
        "cpu" | "mem" => Sz { w: 6, h: 6 },
        "gpu" => Sz { w: 6, h: 5 },
        "net" => Sz { w: if g { 12 } else { 6 }, h: 5 },
        _ => Sz { w: 12, h: 9 },
    }
}

/// The layout as kept while the app runs: the order of every section, the hidden ones, and the
/// sizes that differ from the defaults.
#[derive(Debug, Clone, PartialEq)]
pub struct DashState {
    pub order: Vec<&'static str>,
    pub hidden: BTreeSet<&'static str>,
    pub sizes: BTreeMap<&'static str, Sz>,
}

impl Default for DashState {
    fn default() -> Self {
        DashState { order: CARD_IDS.to_vec(), hidden: BTreeSet::new(), sizes: BTreeMap::new() }
    }
}

impl DashState {
    /// Reads the saved layout: unknown sections are dropped, sections added later go near where
    /// they are by default, and sizes are kept only from version 2, within their limits.
    pub fn load(saved: &ActivityLayout) -> Self {
        let mut order: Vec<&'static str> = Vec::new();
        for id in &saved.order {
            if let Some(c) = card_id(id)
                && !order.contains(&c)
            {
                order.push(c);
            }
        }
        let hidden = saved.hidden.iter().filter_map(|h| card_id(h)).collect();
        let mut sizes = BTreeMap::new();
        if saved.v == 2 {
            for (id, s) in &saved.sizes {
                if let Some(c) = card_id(id) {
                    let m = min_of(c);
                    sizes.insert(c, Sz { w: s.w.clamp(m.w, 12), h: s.h.clamp(m.h, DASH_MAX_ROWS) });
                }
            }
        }
        for (i, id) in CARD_IDS.iter().enumerate() {
            if !order.contains(id) {
                order.insert(i.min(order.len()), id);
            }
        }
        DashState { order, hidden, sizes }
    }

    /// The layout as saved in the settings (Go: `{v:2, order, hidden, sizes}`).
    pub fn to_saved(&self) -> ActivityLayout {
        ActivityLayout {
            order: self.order.iter().map(|s| s.to_string()).collect(),
            hidden: self.order.iter().filter(|id| self.hidden.contains(*id)).map(|s| s.to_string()).collect(),
            v: 2,
            sizes: self.sizes.iter().map(|(k, s)| (k.to_string(), CardSize { w: s.w, h: s.h })).collect(),
        }
    }

    pub fn size(&self, id: &str, no_gpu: bool) -> Sz {
        self.sizes.get(id).copied().unwrap_or_else(|| default_size(id, no_gpu))
    }

    pub fn shown(&self, id: &str, no_gpu: bool) -> bool {
        !self.hidden.contains(id) && !(gpu_only(id) && no_gpu)
    }

    /// The sections on screen, in order.
    pub fn visible(&self, no_gpu: bool) -> Vec<&'static str> {
        self.order.iter().copied().filter(|id| self.shown(id, no_gpu)).collect()
    }

    pub fn sizes_of(&self, ids: &[&'static str], no_gpu: bool) -> Sizes {
        ids.iter().map(|id| (*id, self.size(id, no_gpu))).collect()
    }

    /// Keeps the sizes in `s`, remembering only those that differ from the defaults.
    pub fn commit(&mut self, s: &Sizes, no_gpu: bool) {
        for (id, sz) in s {
            if *sz == default_size(id, no_gpu) {
                self.sizes.remove(id);
            } else {
                self.sizes.insert(id, *sz);
            }
        }
    }

    /// Puts the shown sections in the order given, leaving hidden ones where they are.
    pub fn set_order(&mut self, ids: &[&'static str], no_gpu: bool) {
        let mut q = ids.iter().copied();
        let shown: Vec<bool> = self.order.iter().map(|id| self.shown(id, no_gpu)).collect();
        for (slot, is_shown) in self.order.iter_mut().zip(shown) {
            if is_shown && let Some(next) = q.next() {
                *slot = next;
            }
        }
    }
}

/// Places the sections in order: each as far up and then as far left as it fits.
pub fn layout(ids: &[&'static str], s: &Sizes) -> Placed {
    let mut occ: Vec<u32> = Vec::new();
    let mut pos = BTreeMap::new();
    let (mut r, mut c) = (0usize, 0i32);
    for id in ids {
        let sz = s.get(id).copied().unwrap_or(Sz { w: 1, h: 1 });
        let w = sz.w.clamp(1, 12);
        let h = sz.h.max(1) as usize;
        let mut m;
        loop {
            if c + w > 12 {
                r += 1;
                c = 0;
                continue;
            }
            m = ((1u32 << w) - 1) << c;
            let free = (r..r + h).all(|y| occ.get(y).copied().unwrap_or(0) & m == 0);
            if free {
                break;
            }
            c += 1;
        }
        if occ.len() < r + h {
            occ.resize(r + h, 0);
        }
        for y in r..r + h {
            occ[y] |= m;
        }
        pos.insert(*id, Pos { x: c, y: r as i32, w, h: h as i32 });
        c += w;
    }
    let gaps = occ.iter().map(|m| 12 - m.count_ones() as i32).sum();
    Placed { pos, gaps }
}

fn same_rows(ids: &[&'static str], a: &Placed, b: &Placed) -> bool {
    ids.iter().all(|id| a.at(id).y == b.at(id).y)
}

fn index_of(ids: &[&'static str], id: &str) -> i32 {
    ids.iter().position(|x| *x == id).map(|i| i as i32).unwrap_or(-1)
}

/// Sorts by nearness in order to position `i`: nearest first, and after before before when
/// equally near.
fn sort_nearest(list: &mut [&'static str], ids: &[&'static str], i: i32) {
    list.sort_by_key(|id| {
        let d = index_of(ids, id) - i;
        (d.abs(), -d)
    });
}

/// Works out the layout changes. `narrow` is set below [`NARROW_WIDTH`], where only the
/// section being changed changes.
#[derive(Debug, Clone, Copy)]
pub struct Engine {
    pub narrow: bool,
}

impl Engine {
    /// Closes gaps by widening sections, or else making them taller, a step at a time and
    /// taking turns. A step is kept only if it closes some of a gap without moving any section
    /// to another row.
    pub fn fill(&self, ids: &[&'static str], mut s: Sizes, fixed: &[&'static str], prefer: &[&'static str]) -> Sizes {
        if self.narrow {
            return s;
        }
        let mut cand: Vec<&'static str> = Vec::new();
        for id in prefer.iter().chain(ids.iter().rev()) {
            if !cand.contains(id) && !fixed.contains(id) {
                cand.push(id);
            }
        }
        let mut l = layout(ids, &s);
        let (mut turn, mut guard) = (0usize, 0);
        while l.gaps > 0 && !cand.is_empty() && guard < 400 {
            guard += 1;
            let mut next = None;
            for k in [true, false] {
                // true: width, false: height
                for j in 0..cand.len() {
                    if next.is_some() {
                        break;
                    }
                    let id = cand[(turn + j) % cand.len()];
                    let Some(sz) = s.get_mut(id) else { continue };
                    let (v, max) = if k { (&mut sz.w, 12) } else { (&mut sz.h, DASH_MAX_ROWS) };
                    if *v >= max {
                        continue;
                    }
                    *v += 1;
                    let t = layout(ids, &s);
                    if t.gaps < l.gaps && same_rows(ids, &t, &l) {
                        next = Some(t);
                        turn = (turn + j + 1) % cand.len();
                    } else {
                        let sz = s.get_mut(id).unwrap();
                        if k { sz.w -= 1 } else { sz.h -= 1 }
                    }
                }
                if next.is_some() {
                    break;
                }
            }
            match next {
                Some(t) => l = t,
                None => break,
            }
        }
        s
    }

    /// Section `a` takes size `next`, from the sizes in `base`, and the others make room (Go:
    /// `adjust`). Those in the row it shares with `reference` (`a` itself when resizing, or the
    /// section it was dropped beside) shrink a column at a time, nearest first; those that still
    /// do not fit move on to the next row. With `follow`, sections beside `a` that line up with
    /// its bottom edge keep lining up. Then any gaps are closed.
    pub fn adjust(
        &self,
        ids: &[&'static str],
        base: &Sizes,
        a: &'static str,
        next: Sz,
        reference: &'static str,
        follow: bool,
    ) -> Sizes {
        let mut s = base.clone();
        s.insert(a, next);
        if self.narrow || ids.len() < 2 {
            return s;
        }
        let without: Vec<&'static str> = ids.iter().copied().filter(|x| *x != a).collect();
        let before = layout(if reference == a { ids } else { &without }, base);
        let Some(home) = before.pos.get(reference).copied() else {
            return self.fill(ids, s, &[a], &[]);
        };
        if reference != a {
            let m = min_of(a);
            s.get_mut(a).unwrap().h = home.h.clamp(m.h, DASH_MAX_ROWS);
        }
        let ai = index_of(ids, a);
        let (top, bottom) = (home.y, home.y + home.h);
        let mut mates: Vec<&'static str> = ids
            .iter()
            .copied()
            .filter(|id| *id != a && before.pos.get(id).is_some_and(|p| p.y >= top && p.y + p.h <= bottom))
            .collect();
        sort_nearest(&mut mates, ids, ai);
        let dh = next.h - base.get(a).map(|b| b.h).unwrap_or(next.h);
        if follow && reference == a && dh != 0 {
            for id in &mates {
                let p = before.at(id);
                if p.y + p.h == bottom {
                    let m = min_of(id);
                    let sz = s.get_mut(id).unwrap();
                    sz.h = (sz.h + dh).clamp(m.h, DASH_MAX_ROWS);
                }
            }
        }
        let holds = |l: &Placed, keep: &[&'static str]| l.at(a).y == top && keep.iter().all(|id| l.at(id).y == before.at(id).y);
        if !holds(&layout(ids, &s), &mates) {
            let mut later: Vec<&'static str> = mates.iter().copied().filter(|id| index_of(ids, id) > ai).collect();
            later.sort_by_key(|id| index_of(ids, id));
            let mut fitted: Option<Sizes> = None;
            let mut out: Vec<&'static str> = Vec::new();
            let mut drop = 0;
            while drop <= later.len() && fitted.is_none() {
                out = later[later.len() - drop..].to_vec();
                let keep: Vec<&'static str> = mates.iter().copied().filter(|id| !out.contains(id)).collect();
                let mut t = s.clone();
                let mut more = true;
                while more && fitted.is_none() {
                    more = false;
                    for id in &keep {
                        if holds(&layout(ids, &t), &keep) {
                            fitted = Some(t.clone());
                            break;
                        }
                        let m = min_of(id);
                        let sz = t.get_mut(id).unwrap();
                        if sz.w > m.w {
                            sz.w -= 1;
                            more = true;
                        }
                    }
                }
                if fitted.is_none() && holds(&layout(ids, &t), &keep) {
                    fitted = Some(t);
                }
                drop += 1;
            }
            if let Some(f) = fitted {
                s = f;
                if let Some(last) = out.last().copied() {
                    // The row the pushed sections land in must keep all of its own sections.
                    let after: Vec<&'static str> = ids[(index_of(ids, last) + 1) as usize..].to_vec();
                    let rest: Vec<&'static str> = ids.iter().copied().filter(|x| !out.contains(x)).collect();
                    let w = layout(&rest, &s);
                    let l = layout(ids, &s);
                    let fits = after.first().is_some_and(|nxt| {
                        rest.iter().all(|id| w.at(id).y != w.at(nxt).y || l.at(id).y == l.at(out[0]).y)
                    });
                    if !fits {
                        let mut left = 12;
                        let total: i32 = out.iter().map(|id| s[id].w).sum();
                        let n = out.len();
                        for (i, id) in out.iter().enumerate() {
                            let m = min_of(id);
                            let w = if i == n - 1 {
                                m.w.max(left)
                            } else {
                                m.w.max((12.0 * s[id].w as f64 / total.max(1) as f64).round() as i32)
                            };
                            s.get_mut(id).unwrap().w = w;
                            left -= w;
                        }
                    }
                }
            }
        }
        let fixed: Vec<&'static str> = if reference == a { vec![a] } else { Vec::new() };
        self.fill(ids, s, &fixed, &mates)
    }

    /// Resizes `a` to `next`. A taller or shorter section first stands on its own; if that
    /// leaves a gap, the sections beside it that line up with its bottom edge follow it, and if
    /// that still leaves one, the sections below give up or take the room. Returns the order
    /// and the sizes.
    pub fn resize_to(&self, order: &[&'static str], s: &Sizes, a: &'static str, next: Sz) -> (Vec<&'static str>, Sizes) {
        if self.narrow {
            let mut t = s.clone();
            t.insert(a, next);
            return (order.to_vec(), t);
        }
        let was = layout(order, s).gaps;
        let mut best: Option<(Vec<&'static str>, Sizes, i32)> = None;
        let mut consider = |o: Vec<&'static str>, t: Sizes| -> bool {
            let g = layout(&o, &t).gaps;
            if best.as_ref().is_none_or(|b| g < b.2) {
                best = Some((o, t, g));
            }
            g <= was
        };
        if consider(order.to_vec(), self.adjust(order, s, a, next, a, false)) {
            let b = best.unwrap();
            return (b.0, b.1);
        }
        let old_h = s.get(a).map(|x| x.h).unwrap_or(next.h);
        if next.h != old_h {
            if consider(order.to_vec(), self.adjust(order, s, a, next, a, true)) {
                let b = best.unwrap();
                return (b.0, b.1);
            }
            let mut t = s.clone();
            if let Some(o) = self.move_edge(order, &mut t, a, true, next.h - old_h, true) {
                let h = t[a].h;
                let adjusted = self.adjust(&o, &t, a, Sz { w: next.w, h }, a, false);
                consider(o, adjusted);
            }
        }
        let b = best.unwrap();
        (b.0, b.1)
    }

    /// Takes section `a` out. It narrows a column at a time and the sections in its row widen
    /// into the room, taking turns from the nearest, so the next row does not move up.
    pub fn vanish(&self, ids: &[&'static str], base: &Sizes, a: &'static str) -> Sizes {
        let mut s = base.clone();
        if self.narrow || !s.contains_key(a) || ids.len() < 2 {
            s.remove(a);
            return s;
        }
        let mut ids: Vec<&'static str> = ids.to_vec();
        let before = layout(&ids, base);
        let ap = before.at(a);
        let mut mates: Vec<&'static str> = ids
            .iter()
            .copied()
            .filter(|id| {
                let p = before.at(id);
                *id != a && p.y < ap.y + ap.h && p.y + p.h > ap.y
            })
            .collect();
        sort_nearest(&mut mates, &ids, index_of(&ids, a));
        let mut turn = 0usize;
        let start_w = s[a].w;
        let mut w = start_w - 1;
        while w >= 0 && !mates.is_empty() {
            if w > 0 {
                s.get_mut(a).unwrap().w = w;
            } else {
                s.remove(a);
                ids.retain(|x| *x != a);
            }
            let g = layout(&ids, &s);
            for j in 0..mates.len() {
                let id = mates[(turn + j) % mates.len()];
                if s[id].w >= 12 {
                    continue;
                }
                s.get_mut(id).unwrap().w += 1;
                let m = layout(&ids, &s);
                if m.gaps < g.gaps && same_rows(&ids, &m, &g) {
                    turn = (turn + j + 1) % mates.len();
                    break;
                }
                s.get_mut(id).unwrap().w -= 1;
            }
            w -= 1;
        }
        s.remove(a);
        ids.retain(|x| *x != a);
        self.fill(&ids, s, &[], &mates)
    }

    /// Moves one of `a`'s edges by `k` rows (`vertical`) or columns; `k > 0` grows `a`.
    /// `at_end` picks the bottom or right edge rather than the top or left. As with tiled
    /// windows, the sections on the far side give up or take the room, those on `a`'s side that
    /// meet the same line move with it, and nothing else moves. If `k` cannot be done it tries
    /// less. Returns the order to use, or None if nothing moved; `s` changes only on success.
    pub fn move_edge(&self, ids: &[&'static str], s: &mut Sizes, a: &'static str, vertical: bool, k: i32, at_end: bool) -> Option<Vec<&'static str>> {
        let v = vertical;
        let l = layout(ids, s);
        let ap = l.at(a);
        let lo = |p: Pos| if v { p.y } else { p.x };
        let hi = |p: Pos| if v { p.y + p.h } else { p.x + p.w };
        let across = |p: Pos| if v { p.x } else { p.y };
        let wide = |p: Pos| if v { p.w } else { p.h };
        let line = if at_end { hi(ap) } else { lo(ap) };
        let (mut from, mut to) = (across(ap), across(ap) + wide(ap));
        let mut ending: Vec<&'static str>;
        let mut starting: Vec<&'static str>;
        loop {
            let mut grew = false;
            ending = Vec::new();
            starting = Vec::new();
            for id in ids {
                let p = l.at(id);
                if across(p) >= to || across(p) + wide(p) <= from {
                    continue;
                }
                if hi(p) == line {
                    ending.push(id);
                } else if lo(p) == line {
                    starting.push(id);
                } else if lo(p) < line && hi(p) > line {
                    return None;
                } else {
                    continue;
                }
                if across(p) < from {
                    from = across(p);
                    grew = true;
                }
                if across(p) + wide(p) > to {
                    to = across(p) + wide(p);
                    grew = true;
                }
            }
            if !grew {
                break;
            }
        }
        let (near, far) = if at_end { (&ending, &starting) } else { (&starting, &ending) };
        if far.is_empty() {
            return None;
        }
        let i = index_of(ids, a);
        let mut orders: Vec<Vec<&'static str>> = vec![ids.to_vec()];
        if v {
            for d in 1..ids.len() as i32 {
                for j in [i - d, i + d] {
                    if j >= 0 && (j as usize) < ids.len() {
                        let mut o: Vec<&'static str> = ids.iter().copied().filter(|x| *x != a).collect();
                        o.insert((j as usize).min(o.len()), a);
                        orders.push(o);
                    }
                }
            }
        }
        let still = |m: &Placed, id: &'static str| {
            far.contains(&id) || near.contains(&id) || (m.at(id).x == l.at(id).x && m.at(id).y == l.at(id).y)
        };
        let max = if v { DASH_MAX_ROWS } else { 12 };
        let mut n = k;
        while n != 0 {
            let mut t = s.clone();
            let mut ok = true;
            for id in far {
                let sz = t.get_mut(id).unwrap();
                let val = if v { &mut sz.h } else { &mut sz.w };
                *val -= n;
                let m = min_of(id);
                if *val < if v { m.h } else { m.w } {
                    ok = false;
                }
            }
            for id in near {
                let sz = t.get_mut(id).unwrap();
                let val = if v { &mut sz.h } else { &mut sz.w };
                *val += n;
                let m = min_of(id);
                if *val < if v { m.h } else { m.w } || *val > max {
                    ok = false;
                }
            }
            if ok {
                for o in &orders {
                    let m = layout(o, &t);
                    let p = m.at(a);
                    let moved_right = if at_end { hi(p) != line + n || lo(p) != lo(ap) } else { lo(p) != line - n || hi(p) != hi(ap) };
                    if moved_right || m.gaps > l.gaps {
                        continue;
                    }
                    if !ending.iter().all(|id| lo(m.at(id)) == lo(l.at(id))) || !starting.iter().all(|id| hi(m.at(id)) == hi(l.at(id))) {
                        continue;
                    }
                    if !ids.iter().all(|id| still(&m, id)) {
                        continue;
                    }
                    *s = t;
                    return Some(o.clone());
                }
            }
            n -= n.signum();
        }
        None
    }

    /// The sizes after section `a` is shown again: it goes back into the row before or after it,
    /// whichever changes the layout less (Go: `reveal`).
    pub fn reveal(&self, ids: &[&'static str], base: &Sizes, a: &'static str) -> Option<Sizes> {
        let i = index_of(ids, a);
        let without: Vec<&'static str> = ids.iter().copied().filter(|x| *x != a).collect();
        let was = layout(&without, base);
        let mut best: Option<Sizes> = None;
        let mut least = i64::MAX;
        for r in [i - 1, i + 1] {
            if r < 0 || r as usize >= ids.len() {
                continue;
            }
            let reference = ids[r as usize];
            let s = self.adjust(ids, base, a, base[a], reference, false);
            let l = layout(ids, &s);
            let cost = l.gaps as i64 * 1000
                + ids
                    .iter()
                    .map(|x| {
                        let moved = *x != a && l.at(x).y != was.at(x).y;
                        ((s[x].w - base[x].w).abs() + (s[x].h - base[x].h).abs() + if moved { 10 } else { 0 }) as i64
                    })
                    .sum::<i64>();
            if cost < least {
                least = cost;
                best = Some(s);
            }
        }
        best
    }
}

/// Where a section is drawn, in points from the dashboard's top-left corner.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

/// The width of one column for a dashboard `width` points wide.
pub fn col_width(width: f32) -> f32 {
    ((width - DASH_GAP * 11.0) / 12.0).max(1.0)
}

/// The rectangle of a grid place.
pub fn cell_rect(p: Pos, width: f32) -> Rect {
    let cw = col_width(width);
    Rect {
        x: p.x as f32 * (cw + DASH_GAP),
        y: p.y as f32 * (DASH_ROW + DASH_GAP),
        w: p.w as f32 * cw + (p.w - 1).max(0) as f32 * DASH_GAP,
        h: p.h as f32 * DASH_ROW + (p.h - 1).max(0) as f32 * DASH_GAP,
    }
}

/// The height of a dashboard whose sections reach down to row `rows`.
pub fn dash_height(rows: i32) -> f32 {
    (rows as f32 * (DASH_ROW + DASH_GAP) - DASH_GAP).max(0.0)
}

/// Places the visible sections for drawing, `width` points wide: in a narrow view each section
/// takes twice its columns.
pub fn place(state: &DashState, ids: &[&'static str], no_gpu: bool, width: f32) -> (BTreeMap<&'static str, Rect>, f32) {
    let narrow = width > 0.0 && width < NARROW_WIDTH;
    let s: Sizes = ids
        .iter()
        .map(|id| {
            let sz = state.size(id, no_gpu);
            (*id, if narrow { Sz { w: (sz.w * 2).min(12), h: sz.h } } else { sz })
        })
        .collect();
    let l = layout(ids, &s);
    let rows = l.pos.values().map(|p| p.y + p.h).max().unwrap_or(0);
    let rects = l.pos.iter().map(|(id, p)| (*id, cell_rect(*p, width))).collect();
    (rects, dash_height(rows))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defaults(ids: &[&'static str], no_gpu: bool) -> Sizes {
        ids.iter().map(|id| (*id, default_size(id, no_gpu))).collect()
    }

    #[test]
    fn default_layout_fills_every_row() {
        for no_gpu in [false, true] {
            let st = DashState::default();
            let ids = st.visible(no_gpu);
            let l = layout(&ids, &defaults(&ids, no_gpu));
            // gpu and net are 5 rows under 6-row cpu/mem, so there is no gap anywhere.
            assert_eq!(l.gaps, 0, "no_gpu={no_gpu}: {:?}", l.pos);
            assert_eq!(l.at("tile-cpu"), Pos { x: 0, y: 0, w: if no_gpu { 4 } else { 3 }, h: 3 });
            assert_eq!(l.at("cpu").y, 3);
            assert_eq!(l.at("procs").x, 0);
        }
    }

    #[test]
    fn layout_places_up_then_left_like_css_grid() {
        let ids = ["cpu", "tile-cpu", "tile-mem"];
        let s: Sizes = [("cpu", Sz { w: 6, h: 6 }), ("tile-cpu", Sz { w: 6, h: 3 }), ("tile-mem", Sz { w: 6, h: 3 })].into();
        let l = layout(&ids, &s);
        assert_eq!(l.at("tile-cpu"), Pos { x: 6, y: 0, w: 6, h: 3 });
        // The cursor never goes back left of the previous section in its row.
        assert_eq!(l.at("tile-mem"), Pos { x: 6, y: 3, w: 6, h: 3 });
        assert_eq!(l.gaps, 0);
    }

    #[test]
    fn hiding_a_tile_lets_its_row_widen() {
        let e = Engine { narrow: false };
        let ids = DashState::default().visible(false);
        let base = defaults(&ids, false);
        let s = e.vanish(&ids, &base, "tile-gpu");
        let rest: Vec<_> = ids.iter().copied().filter(|x| *x != "tile-gpu").collect();
        let l = layout(&rest, &s);
        assert_eq!(l.gaps, 0);
        let row0: i32 = ["tile-cpu", "tile-mem", "tile-net"].iter().map(|id| s[id].w).sum();
        assert_eq!(row0, 12, "the tiles share the row: {s:?}");
        assert_eq!(l.at("cpu").y, 3, "the next row stays where it was");
    }

    #[test]
    fn revealing_puts_a_section_back_without_gaps() {
        let e = Engine { narrow: false };
        let ids = DashState::default().visible(false);
        let base = defaults(&ids, false);
        let s = e.vanish(&ids, &base, "tile-mem");
        let mut st = DashState::default();
        st.hidden.insert("tile-mem");
        st.commit(&s, false);
        st.hidden.remove("tile-mem");
        let ids = st.visible(false);
        let base = st.sizes_of(&ids, false);
        let s = e.reveal(&ids, &base, "tile-mem").unwrap();
        assert_eq!(layout(&ids, &s).gaps, 0);
    }

    #[test]
    fn widening_a_section_shrinks_its_neighbours() {
        let e = Engine { narrow: false };
        let ids = DashState::default().visible(false);
        let base = defaults(&ids, false);
        let (order, s) = e.resize_to(&ids, &base, "cpu", Sz { w: 8, h: 6 });
        let l = layout(&order, &s);
        assert_eq!(s["cpu"].w, 8);
        assert_eq!(s["mem"].w, 4, "{s:?}");
        assert_eq!(l.at("mem").y, l.at("cpu").y);
        assert_eq!(l.gaps, 0);
    }

    #[test]
    fn moving_a_section_next_to_another_takes_its_row() {
        let e = Engine { narrow: false };
        let st = DashState::default();
        let ids = st.visible(false);
        let base = st.sizes_of(&ids, false);
        // Move tile-net before tile-cpu: the tiles keep sharing the first row.
        let closed = {
            let mut c = e.vanish(&ids, &base, "tile-net");
            c.insert("tile-net", base["tile-net"]);
            c
        };
        let mut order = ids.clone();
        order.retain(|x| *x != "tile-net");
        order.insert(0, "tile-net");
        let s = e.adjust(&order, &closed, "tile-net", base["tile-net"], "tile-cpu", false);
        let l = layout(&order, &s);
        assert_eq!(l.at("tile-net").y, 0);
        assert_eq!(l.at("tile-cpu").y, 0);
        assert_eq!(l.gaps, 0, "{s:?}");
    }

    #[test]
    fn taller_section_moves_the_shared_bottom_edge() {
        let e = Engine { narrow: false };
        let ids = DashState::default().visible(false);
        let mut s = defaults(&ids, false);
        // Growing gpu's bottom edge by one row takes the row from procs? procs starts below both
        // gpu and net, so they grow together and procs keeps its own height.
        let o = e.move_edge(&ids, &mut s, "gpu", true, 1, true);
        assert!(o.is_some());
        assert_eq!(s["gpu"].h, 6);
        assert_eq!(s["net"].h, 6);
        assert_eq!(s["procs"].h, 8);
    }

    #[test]
    fn saved_layouts_are_checked() {
        let saved = ActivityLayout {
            order: vec!["procs".into(), "bogus".into(), "procs".into(), "cpu".into()],
            hidden: vec!["gpu".into(), "nope".into()],
            v: 2,
            sizes: [("cpu".to_string(), CardSize { w: 40, h: 1 })].into(),
        };
        let st = DashState::load(&saved);
        assert_eq!(st.order.len(), 9);
        // Missing sections go back to their default places among the saved ones.
        assert_eq!(st.order, ["tile-cpu", "tile-mem", "tile-gpu", "tile-net", "procs", "mem", "gpu", "net", "cpu"]);
        assert!(st.hidden.contains("gpu"));
        assert_eq!(st.sizes["cpu"], Sz { w: 12, h: 3 });
        // Version 1 sizes are not kept.
        let st = DashState::load(&ActivityLayout { v: 1, ..saved.clone() });
        assert!(st.sizes.is_empty());
        // Round trip.
        let back = DashState::load(&st.to_saved());
        assert_eq!(back, st);
    }

    #[test]
    fn narrow_views_double_the_columns() {
        let st = DashState::default();
        let ids = st.visible(false);
        let (rects, h) = place(&st, &ids, false, 600.0);
        assert_eq!(rects["tile-cpu"].x, 0.0);
        assert!(rects["tile-mem"].x > 0.0 && rects["tile-mem"].y == 0.0);
        assert!(rects["tile-gpu"].y > 0.0, "two tiles per row");
        assert!(h > 0.0);
    }
}
