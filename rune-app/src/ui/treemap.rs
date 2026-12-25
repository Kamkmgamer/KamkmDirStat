//! Cushion treemap in the style of WinDirStat (van Wijk & van de Wetering),
//! ported directly from `ui/treemap.js` and rendered into a Rune `Pixels` buffer.
//!
//! It draws the [`View`] of one folder of a scan (the store's view, see
//! `backend::tree_store`): each block is a [`TreemapLeaf`] for hit testing, the tooltip and
//! the context menu, and the blocks of the folder's own entries are kept in
//! [`RenderedTreemap::tops`] so hovering a row of the folder list can outline its block.

use crate::backend::dirview::{MapNode, View};
use crate::format::{ext_of, format_bytes};
use crate::theme::Palette;
use rune::Pixels;
use std::collections::HashMap;

pub const EXT_PALETTE: [[u8; 3]; 10] = [
    [0x53, 0x9a, 0xf2],
    [0xe6, 0x71, 0x5b],
    [0x53, 0xbe, 0x70],
    [0xea, 0xb5, 0x32],
    [0x00, 0xc1, 0xd1],
    [0xa8, 0x78, 0xdb],
    [0xf0, 0x90, 0x3c],
    [0x6d, 0x7c, 0xdf],
    [0xa2, 0xc8, 0x54],
    [0xdb, 0x6e, 0xa5],
];
pub const OTHER_TYPE: [u8; 3] = [0x8f, 0x92, 0x97];
const SMALL_COLOR: [u8; 3] = [0x6e, 0x72, 0x78];
const FOLDER_COLOR: [u8; 3] = [0x77, 0x81, 0x8c];

/// What a block of the map stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeafKind {
    File,
    Dir,
    /// The entries too small to draw, merged ("Smaller items").
    Other,
}

#[derive(Debug, Clone)]
pub struct TreemapLeaf {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub size: u64,
    /// For a folder its own id; for a file or the smaller items, the folder holding them.
    pub dir_id: usize,
    /// The folder holding the block.
    pub parent: usize,
    pub name: String,
    pub kind: LeafKind,
    /// Its path below the viewed folder, '/'-separated, as the tooltip shows it.
    pub label: String,
}

#[derive(Debug, Clone)]
pub struct TreemapLabel {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub text: String,
    pub is_file: bool,
}

#[derive(Clone)]
pub struct RenderedTreemap {
    pub width: u32,
    pub height: u32,
    pub pixels: Pixels,
    pub leaves: Vec<TreemapLeaf>,
    pub labels: Vec<TreemapLabel>,
    pub legend: Vec<(String, [u8; 3])>,
    /// The colour given to each extension (without the dot) on this map.
    pub ext_colors: HashMap<String, [u8; 3]>,
    /// The block of each entry of the viewed folder, keyed by (is a folder, name).
    pub tops: HashMap<(bool, String), [f32; 4]>,
    /// The size of the viewed folder.
    pub total: u64,
    /// Whether it was drawn with a dark palette.
    pub dark: bool,
}

impl RenderedTreemap {
    /// The topmost block under a point, in map points.
    pub fn hit(&self, x: f32, y: f32) -> Option<usize> {
        self.leaves.iter().rposition(|l| x >= l.x0 && x < l.x1 && y >= l.y0 && y < l.y1)
    }
}

fn srgb_byte(linear: f32) -> u8 {
    let c = linear.clamp(0.0, 1.0);
    let e = if c <= 0.003_130_8 { c * 12.92 } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 };
    (e * 255.0).round() as u8
}

/// An sRGB byte triple as a linear Rune colour.
pub fn rgb_color(rgb: [u8; 3]) -> rune::Color {
    let d = |v: u8| {
        let c = v as f32 / 255.0;
        if c <= 0.040_45 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
    };
    rune::Color { r: d(rgb[0]), g: d(rgb[1]), b: d(rgb[2]), a: 1.0 }
}

/// The swatch colour of a file in the list: its extension's map colour, or the "other" grey.
pub fn file_color(tm: Option<&RenderedTreemap>, name: &str) -> rune::Color {
    let rgb = tm
        .and_then(|t| t.ext_colors.get(&ext_of(name)).copied())
        .unwrap_or(OTHER_TYPE);
    rgb_color(rgb)
}

fn size_of(n: &MapNode) -> u64 {
    n.s.max(0) as u64
}

fn collect_ext_totals(n: &MapNode, totals: &mut HashMap<String, u64>) {
    if !n.d {
        *totals.entry(ext_of(&n.n)).or_insert(0) += size_of(n);
    }
    for c in &n.c {
        collect_ext_totals(c, totals);
    }
}

#[derive(Clone, Copy)]
struct ChildRef<'a> {
    node: Option<&'a MapNode>,
    size: u64,
}

fn squarify<'a, F>(items: &[ChildRef<'a>], mut x0: f32, mut y0: f32, x1: f32, y1: f32, mut cb: F)
where
    F: FnMut(ChildRef<'a>, f32, f32, f32, f32),
{
    let mut rest: f64 = items.iter().map(|k| k.size as f64).sum();
    let mut i = 0;
    while i < items.len() && rest > 0.0 {
        let w = (x1 - x0) as f64;
        let h = (y1 - y0) as f64;
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let scale = w * h / rest;
        let side = w.min(h);
        let side2 = side * side;
        let mut j = i;
        let mut sum = 0.0;
        let mut big = 0.0f64;
        let mut small = f64::INFINITY;
        let mut worst = f64::INFINITY;
        while j < items.len() {
            let a = items[j].size as f64 * scale;
            let ns = sum + a;
            let nb = big.max(a);
            let nm = small.min(a);
            let r = (side2 * nb / (ns * ns)).max((ns * ns) / (side2 * nm));
            if j > i && r > worst {
                break;
            }
            worst = r;
            sum = ns;
            big = nb;
            small = nm;
            j += 1;
        }
        let thick = (sum / side) as f32;
        let mut pos = 0.0f32;
        for k in i..j {
            let len = if k == j - 1 {
                side as f32 - pos
            } else {
                (items[k].size as f64 * scale / (thick as f64).max(1e-6)) as f32
            };
            if w >= h {
                cb(items[k], x0, y0 + pos, x0 + thick, y0 + pos + len);
            } else {
                cb(items[k], x0 + pos, y0, x0 + pos + len, y0 + thick);
            }
            pos += len;
            rest -= items[k].size as f64;
        }
        if w >= h {
            x0 += thick;
        } else {
            y0 += thick;
        }
        i = j;
    }
}

fn add_ridge(s: &mut [f64; 4], x0: f32, y0: f32, x1: f32, y1: f32, h: f64) {
    let w = (x1 - x0) as f64;
    let hh = (y1 - y0) as f64;
    if w > 0.0 {
        let f = 4.0 * h / w;
        s[2] += f * (x1 as f64 + x0 as f64);
        s[0] -= f;
    }
    if hh > 0.0 {
        let f = 4.0 * h / hh;
        s[3] += f * (y1 as f64 + y0 as f64);
        s[1] -= f;
    }
}

/// Draws the map of `view` at `width` x `height` points with the palette's map background.
/// `sep` ends folder names in the labels ('\\' for a Windows scan, '/' otherwise).
pub fn render_treemap(
    view: &View,
    width: u32,
    height: u32,
    palette: Palette,
    show_labels: bool,
    sep: char,
) -> RenderedTreemap {
    let empty = MapNode::default();
    let map = view.map.as_ref().unwrap_or(&empty);
    let cw = width.max(4) as usize;
    let ch = height.max(4) as usize;
    let mut data = vec![0u8; cw * ch * 4];

    // Palette colours are linear; the pixel buffer holds sRGB bytes.
    let bg_r = srgb_byte(palette.map_bg.r);
    let bg_g = srgb_byte(palette.map_bg.g);
    let bg_b = srgb_byte(palette.map_bg.b);
    for px in data.chunks_exact_mut(4) {
        px[0] = bg_r;
        px[1] = bg_g;
        px[2] = bg_b;
        px[3] = 255;
    }

    let mut totals: HashMap<String, u64> = HashMap::new();
    collect_ext_totals(map, &mut totals);
    let total_types = totals.len();
    let mut ranked: Vec<(String, u64)> = totals.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked.truncate(EXT_PALETTE.len());

    let mut ext_colors: HashMap<String, [u8; 3]> = HashMap::new();
    let mut legend = Vec::new();
    for (i, (ext, _)) in ranked.iter().enumerate() {
        ext_colors.insert(ext.clone(), EXT_PALETTE[i]);
        let lbl = if ext.is_empty() {
            "no extension".to_string()
        } else {
            format!(".{ext}")
        };
        legend.push((lbl, EXT_PALETTE[i]));
    }
    if total_types > ranked.len() {
        legend.push(("other".into(), OTHER_TYPE));
    }
    legend.push(("small items".into(), SMALL_COLOR));

    let ld = (102.0f64).sqrt();
    let lx = -1.0 / ld;
    let ly = -1.0 / ld;
    let lz = 10.0 / ld;
    let ia = 0.2;
    let is_ = 1.0 - ia;
    let bright = 1.22;

    let back = [bg_r as f32, bg_g as f32, bg_b as f32];
    let dark = palette.dark;
    let bands: [[u8; 3]; 5] = std::array::from_fn(|d| {
        let t = if dark {
            0.15 + 0.035 * d as f32
        } else {
            0.09 + 0.03 * d as f32
        };
        let target = if dark { 255.0 } else { 0.0 };
        [
            (back[0] + (target - back[0]) * t) as u8,
            (back[1] + (target - back[1]) * t) as u8,
            (back[2] + (target - back[2]) * t) as u8,
        ]
    });

    let mut leaves = Vec::new();
    let mut labels = Vec::new();
    let mut tops = HashMap::new();

    struct Ctx<'a> {
        cw: usize,
        ch: usize,
        data: &'a mut [u8],
        ext_colors: &'a HashMap<String, [u8; 3]>,
        bands: [[u8; 3]; 5],
        show_labels: bool,
        sep: char,
        view_id: usize,
        lx: f64,
        ly: f64,
        lz: f64,
        ia: f64,
        is_: f64,
        bright: f64,
        leaves: &'a mut Vec<TreemapLeaf>,
        labels: &'a mut Vec<TreemapLabel>,
        tops: &'a mut HashMap<(bool, String), [f32; 4]>,
    }

    impl<'a> Ctx<'a> {
        fn fill_rect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, col: [u8; 3]) {
            let x0 = (x0.round() as isize).clamp(0, self.cw as isize) as usize;
            let x1 = (x1.round() as isize).clamp(0, self.cw as isize) as usize;
            let y0 = (y0.round() as isize).clamp(0, self.ch as isize) as usize;
            let y1 = (y1.round() as isize).clamp(0, self.ch as isize) as usize;
            if x0 >= x1 || y0 >= y1 {
                return;
            }
            let pixel = [col[0], col[1], col[2], 255];
            for y in y0..y1 {
                let start = (y * self.cw + x0) * 4;
                let end = (y * self.cw + x1) * 4;
                for px in self.data[start..end].chunks_exact_mut(4) {
                    px.copy_from_slice(&pixel);
                }
            }
        }

        fn paint_cushion(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, s: [f64; 4], col: [u8; 3]) {
            let x0 = (x0.round() as isize).clamp(0, self.cw as isize) as usize;
            let x1 = (x1.round() as isize).clamp(0, self.cw as isize) as usize;
            let y0 = (y0.round() as isize).clamp(0, self.ch as isize) as usize;
            let y1 = (y1.round() as isize).clamp(0, self.ch as isize) as usize;
            if x0 >= x1 || y0 >= y1 {
                return;
            }
            let r_bright = col[0] as f64 * self.bright;
            let g_bright = col[1] as f64 * self.bright;
            let b_bright = col[2] as f64 * self.bright;
            let nx_start = -(2.0 * s[0] * (x0 as f64 + 0.5) + s[2]);
            let nx_step = -2.0 * s[0];
            let lx = self.lx;
            let ly = self.ly;
            let lz = self.lz;
            let ia = self.ia;
            let is_ = self.is_;
            for y in y0..y1 {
                let ny = -(2.0 * s[1] * (y as f64 + 0.5) + s[3]);
                let ny_ly_lz = ny * ly + lz;
                let ny2_p1 = ny * ny + 1.0;
                let mut nx = nx_start;
                let start = (y * self.cw + x0) * 4;
                let end = (y * self.cw + x1) * 4;
                for px in self.data[start..end].chunks_exact_mut(4) {
                    let c = ((nx * lx + ny_ly_lz) / (nx * nx + ny2_p1).sqrt()).clamp(0.0, 1.0);
                    let p = is_ * c + ia;
                    px[0] = (r_bright * p).clamp(0.0, 255.0) as u8;
                    px[1] = (g_bright * p).clamp(0.0, 255.0) as u8;
                    px[2] = (b_bright * p).clamp(0.0, 255.0) as u8;
                    px[3] = 255;
                    nx += nx_step;
                }
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn place(
            &mut self,
            node: Option<&MapNode>,
            size: u64,
            x0: f32,
            y0: f32,
            x1: f32,
            y1: f32,
            parent_s: [f64; 4],
            h: f64,
            trail: &str,
            dir_id: usize,
            is_root: bool,
            depth: usize,
        ) {
            let mut s = parent_s;
            if !is_root {
                add_ridge(&mut s, x0, y0, x1, y1, h);
            }
            let w = x1 - x0;
            let hh = y1 - y0;

            let Some(n) = node else {
                self.paint_cushion(x0, y0, x1, y1, s, SMALL_COLOR);
                self.leaves.push(TreemapLeaf {
                    x0,
                    y0,
                    x1,
                    y1,
                    size,
                    dir_id,
                    parent: dir_id,
                    name: "Smaller items".into(),
                    kind: LeafKind::Other,
                    label: if trail.is_empty() {
                        "(smaller items)".into()
                    } else {
                        format!("{trail}/(smaller items)")
                    },
                });
                return;
            };

            let mut kids: Vec<ChildRef<'_>> = n
                .c
                .iter()
                .filter(|c| c.s > 0)
                .map(|c| ChildRef { node: Some(c), size: size_of(c) })
                .collect();
            if n.o > 0 {
                kids.push(ChildRef { node: None, size: n.o as u64 });
            }
            kids.sort_by(|a, b| b.size.cmp(&a.size));

            if !n.d || kids.is_empty() || w < 3.0 || hh < 3.0 {
                let col = if n.d {
                    FOLDER_COLOR
                } else {
                    self.ext_colors.get(&ext_of(&n.n)).copied().unwrap_or(OTHER_TYPE)
                };
                self.paint_cushion(x0, y0, x1, y1, s, col);
                self.leaves.push(TreemapLeaf {
                    x0,
                    y0,
                    x1,
                    y1,
                    size: size_of(n),
                    dir_id: if n.d { n.i } else { dir_id },
                    parent: dir_id,
                    name: n.n.clone(),
                    kind: if n.d { LeafKind::Dir } else { LeafKind::File },
                    label: if n.d { format!("{trail}/") } else { trail.to_string() },
                });
                if self.show_labels && w >= 44.0 && hh >= 16.0 {
                    let name = if n.d { format!("{}{}", n.n, self.sep) } else { n.n.clone() };
                    self.labels.push(TreemapLabel {
                        x: x0 + 4.0,
                        y: y0 + 3.0,
                        w: w - 8.0,
                        text: format!("{name} ({})", format_bytes(size_of(n))),
                        is_file: true,
                    });
                }
                return;
            }

            let here = if is_root { self.view_id } else { n.i };
            let mut cx0 = x0;
            let mut cy0 = y0;
            let mut cx1 = x1;
            let mut cy1 = y1;
            const HDR: f32 = 15.0;

            if self.show_labels && !is_root && w >= 38.0 && hh >= HDR + 12.0 {
                let band = self.bands[depth.min(self.bands.len() - 1)];
                cx0 = x0 + 1.0;
                cx1 = x1 - 1.0;
                cy0 = y0 + HDR;
                cy1 = y1 - 1.0;
                self.fill_rect(x0, y0, x1, cy0, band);
                self.fill_rect(x0, cy0, cx0, y1, band);
                self.fill_rect(cx1, cy0, x1, y1, band);
                self.fill_rect(cx0, cy1, cx1, y1, band);
                self.leaves.push(TreemapLeaf {
                    x0,
                    y0,
                    x1,
                    y1: cy0,
                    size: size_of(n),
                    dir_id: n.i,
                    parent: dir_id,
                    name: n.n.clone(),
                    kind: LeafKind::Dir,
                    label: format!("{trail}/"),
                });
                self.labels.push(TreemapLabel {
                    x: x0 + 4.0,
                    y: y0 + 1.0,
                    w: w - 8.0,
                    text: format!("{}{} ({})", n.n, self.sep, format_bytes(size_of(n))),
                    is_file: false,
                });
            }

            let mut rects = Vec::with_capacity(kids.len());
            squarify(&kids, cx0, cy0, cx1, cy1, |k, a, b, c, d| {
                rects.push((k, a, b, c, d));
            });
            for (k, a, b, c, d) in rects {
                if is_root && let Some(cn) = k.node {
                    self.tops.insert((cn.d, cn.n.clone()), [a, b, c, d]);
                }
                let child_trail = match k.node {
                    Some(cn) if trail.is_empty() => cn.n.clone(),
                    Some(cn) => format!("{trail}/{}", cn.n),
                    None => trail.to_string(),
                };
                self.place(k.node, k.size, a, b, c, d, s, h * 0.91, &child_trail, here, false, depth + 1);
            }
        }
    }

    if map.s > 0 {
        let mut ctx = Ctx {
            cw,
            ch,
            data: &mut data,
            ext_colors: &ext_colors,
            bands,
            show_labels,
            sep,
            view_id: view.id,
            lx,
            ly,
            lz,
            ia,
            is_,
            bright,
            leaves: &mut leaves,
            labels: &mut labels,
            tops: &mut tops,
        };
        ctx.place(Some(map), size_of(map), 0.0, 0.0, cw as f32, ch as f32, [0.0; 4], 0.38, "", view.id, true, 0);
    }

    let pixels = Pixels::new();
    pixels.set(width.max(4), height.max(4), data);

    RenderedTreemap {
        width: width.max(4),
        height: height.max(4),
        pixels,
        leaves,
        labels,
        legend,
        ext_colors,
        tops,
        total: view.size.max(0) as u64,
        dark: palette.dark,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::dirview::Entry;

    fn view() -> View {
        let file = |n: &str, s: i64| MapNode { n: n.into(), s, ..Default::default() };
        let sub = MapNode { n: "sub".into(), s: 300, d: true, i: 1, c: vec![file("a.mp4", 200), file("b.txt", 100)], o: 0 };
        View {
            id: 0,
            size: 1000,
            entries: vec![Entry { name: "sub".into(), size: 300, directory: true, id: 1, files: 2, incomplete: false }],
            map: Some(MapNode { n: "root".into(), s: 1000, d: true, i: 0, c: vec![file("big.iso", 600), sub], o: 100 }),
            ..Default::default()
        }
    }

    #[test]
    fn blocks_know_their_folder_and_the_top_entries_are_kept() {
        let pal = crate::theme::resolve_palette(&crate::theme::built_in_themes()[0], true);
        let tm = render_treemap(&view(), 400, 200, pal, true, '/');
        assert_eq!(tm.total, 1000);
        assert!(tm.tops.contains_key(&(false, "big.iso".to_string())));
        assert!(tm.tops.contains_key(&(true, "sub".to_string())));
        let mp4 = tm.leaves.iter().find(|l| l.name == "a.mp4").expect("a.mp4 block");
        assert_eq!((mp4.kind, mp4.dir_id, mp4.parent), (LeafKind::File, 1, 1));
        assert_eq!(mp4.label, "sub/a.mp4");
        let other = tm.leaves.iter().find(|l| l.kind == LeafKind::Other).expect("smaller items");
        assert_eq!(other.dir_id, 0);
        // The hit test finds the block drawn last under a point.
        let [x0, y0, x1, y1] = tm.tops[&(false, "big.iso".to_string())];
        let hit = tm.hit((x0 + x1) / 2.0, (y0 + y1) / 2.0).map(|i| tm.leaves[i].name.clone());
        assert_eq!(hit.as_deref(), Some("big.iso"));
        assert_eq!(tm.legend.last().map(|l| l.0.as_str()), Some("small items"));
    }
}
