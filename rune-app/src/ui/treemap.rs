//! Cushion treemap in the style of WinDirStat (van Wijk & van de Wetering),
//! ported directly from `ui/treemap.js` and rendered into a Rune `Pixels` buffer.

use crate::backend::tree::{DirView, MapNode};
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
const OTHER_TYPE: [u8; 3] = [0x8f, 0x92, 0x97];
const SMALL_COLOR: [u8; 3] = [0x6e, 0x72, 0x78];
const FOLDER_COLOR: [u8; 3] = [0x77, 0x81, 0x8c];

#[derive(Debug, Clone)]
pub struct TreemapLeaf {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub size: u64,
    pub dir_id: usize,
    pub name: String,
    pub is_dir: bool,
    pub is_other: bool,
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

fn collect_ext_totals(n: &MapNode, totals: &mut HashMap<String, u64>) {
    if !n.is_dir {
        *totals.entry(ext_of(&n.name)).or_insert(0) += n.size;
    }
    for c in &n.children {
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

pub fn render_treemap(
    view: &DirView,
    width: u32,
    height: u32,
    palette: Palette,
    show_labels: bool,
    sep: char,
) -> RenderedTreemap {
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
    collect_ext_totals(&view.map, &mut totals);
    let total_types = totals.len();
    let mut ranked: Vec<(String, u64)> = totals.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1));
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
    }

    impl<'a> Ctx<'a> {
        fn fill_rect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, col: [u8; 3]) {
            let x0 = (x0.round() as isize).clamp(0, self.cw as isize) as usize;
            let x1 = (x1.round() as isize).clamp(0, self.cw as isize) as usize;
            let y0 = (y0.round() as isize).clamp(0, self.ch as isize) as usize;
            let y1 = (y1.round() as isize).clamp(0, self.ch as isize) as usize;
            for y in y0..y1 {
                let row_off = y * self.cw;
                for x in x0..x1 {
                    let o = (row_off + x) * 4;
                    self.data[o] = col[0];
                    self.data[o + 1] = col[1];
                    self.data[o + 2] = col[2];
                    self.data[o + 3] = 255;
                }
            }
        }

        fn paint_cushion(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, s: [f64; 4], col: [u8; 3]) {
            let x0 = (x0.round() as isize).clamp(0, self.cw as isize) as usize;
            let x1 = (x1.round() as isize).clamp(0, self.cw as isize) as usize;
            let y0 = (y0.round() as isize).clamp(0, self.ch as isize) as usize;
            let y1 = (y1.round() as isize).clamp(0, self.ch as isize) as usize;
            let (r, g, b) = (col[0] as f64, col[1] as f64, col[2] as f64);
            for y in y0..y1 {
                let ny = -(2.0 * s[1] * (y as f64 + 0.5) + s[3]);
                let row_off = y * self.cw;
                for x in x0..x1 {
                    let nx = -(2.0 * s[0] * (x as f64 + 0.5) + s[2]);
                    let mut c =
                        (nx * self.lx + ny * self.ly + self.lz) / (nx * nx + ny * ny + 1.0).sqrt();
                    if c > 1.0 {
                        c = 1.0;
                    }
                    let mut p = self.is_ * c;
                    if p < 0.0 {
                        p = 0.0;
                    }
                    p = (p + self.ia) * self.bright;
                    let o = (row_off + x) * 4;
                    self.data[o] = (r * p).clamp(0.0, 255.0) as u8;
                    self.data[o + 1] = (g * p).clamp(0.0, 255.0) as u8;
                    self.data[o + 2] = (b * p).clamp(0.0, 255.0) as u8;
                    self.data[o + 3] = 255;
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
                    name: "Smaller items".into(),
                    is_dir: false,
                    is_other: true,
                    label: format!("{trail} (smaller items)"),
                });
                return;
            };

            let mut kids: Vec<ChildRef<'_>> = n
                .children
                .iter()
                .filter(|c| c.size > 0)
                .map(|c| ChildRef {
                    node: Some(c),
                    size: c.size,
                })
                .collect();
            if n.other_size > 0 {
                kids.push(ChildRef {
                    node: None,
                    size: n.other_size,
                });
            }
            kids.sort_by(|a, b| b.size.cmp(&a.size));

            if !n.is_dir || kids.is_empty() || w < 3.0 || hh < 3.0 {
                let col = if n.is_dir {
                    FOLDER_COLOR
                } else {
                    self.ext_colors
                        .get(&ext_of(&n.name))
                        .copied()
                        .unwrap_or(OTHER_TYPE)
                };
                self.paint_cushion(x0, y0, x1, y1, s, col);
                self.leaves.push(TreemapLeaf {
                    x0,
                    y0,
                    x1,
                    y1,
                    size: n.size,
                    dir_id: if n.is_dir { n.id } else { dir_id },
                    name: n.name.clone(),
                    is_dir: n.is_dir,
                    is_other: false,
                    label: trail.to_string(),
                });
                if self.show_labels && w >= 52.0 && hh >= 18.0 {
                    self.labels.push(TreemapLabel {
                        x: x0 + 4.0,
                        y: y0 + 3.0,
                        w: w - 8.0,
                        text: format!("{} ({})", n.name, format_bytes(n.size)),
                        is_file: true,
                    });
                }
                return;
            }

            let here = if is_root { self.view_id } else { n.id };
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
                    size: n.size,
                    dir_id: n.id,
                    name: n.name.clone(),
                    is_dir: true,
                    is_other: false,
                    label: format!("{trail}{}", self.sep),
                });
                self.labels.push(TreemapLabel {
                    x: x0 + 4.0,
                    y: y0 + 1.0,
                    w: w - 8.0,
                    text: format!("{}{} ({})", n.name, self.sep, format_bytes(n.size)),
                    is_file: false,
                });
            }

            let mut rects = Vec::with_capacity(kids.len());
            squarify(&kids, cx0, cy0, cx1, cy1, |k, a, b, c, d| {
                rects.push((k, a, b, c, d));
            });
            for (k, a, b, c, d) in rects {
                let child_trail = match k.node {
                    Some(cn) if trail.is_empty() => cn.name.clone(),
                    Some(cn) => format!("{trail}{}{}", self.sep, cn.name),
                    None => trail.to_string(),
                };
                self.place(
                    k.node,
                    k.size,
                    a,
                    b,
                    c,
                    d,
                    s,
                    h * 0.91,
                    &child_trail,
                    here,
                    false,
                    depth + 1,
                );
            }
        }
    }

    if view.map.size > 0 {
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
        };
        ctx.place(
            Some(&view.map),
            view.map.size,
            0.0,
            0.0,
            cw as f32,
            ch as f32,
            [0.0; 4],
            0.38,
            "",
            view.id,
            true,
            0,
        );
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
    }
}
