//! OKLCH theme engine ported directly from `ui/theme.js`.
//! Supports the 6 built-in themes (Graphite, Mono, Grove, Ocean, Ember, Iris),
//! custom themes, and T3 Code theme JSON import/export.

use rune::Color;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AppearanceMode {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThemeDef {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub light: BTreeMap<String, String>,
    #[serde(default)]
    pub dark: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub dark: bool,
    pub canvas: Color,
    pub chrome: Color,
    pub surface: Color,
    pub surface_raised: Color,
    pub surface_overlay: Color,
    pub hover: Color,
    pub border: Color,
    pub border_strong: Color,
    pub input: Color,
    pub input_bg: Color,
    pub text: Color,
    pub text_muted: Color,
    pub text_faint: Color,
    pub accent: Color,
    pub accent_hover: Color,
    pub accent_fg: Color,
    pub accent_text: Color,
    pub accent_surface: Color,
    pub focus: Color,
    pub success: Color,
    pub warning: Color,
    pub warning_fg: Color,
    pub warning_surface: Color,
    pub error: Color,
    pub error_fg: Color,
    pub error_surface: Color,
    pub chart1: Color,
    pub chart2: Color,
    pub map_bg: Color,
    pub scrollbar: Color,
    pub scrollbar_hover: Color,
}

#[derive(Debug, Clone, Copy)]
struct Rgb {
    r: f64,
    g: f64,
    b: f64,
}

#[derive(Debug, Clone, Copy)]
struct Oklch {
    l: f64,
    c: f64,
    h: f64,
}

fn clamp(v: f64, lo: f64, hi: f64) -> f64 {
    v.max(lo).min(hi)
}

fn to_linear(c: f64) -> f64 {
    let c = c / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn from_linear(c: f64) -> f64 {
    let v = if c <= 0.0031308 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    255.0 * clamp(v, 0.0, 1.0)
}

fn rgb_to_oklch(c: Rgb) -> Oklch {
    let r = to_linear(c.r);
    let g = to_linear(c.g);
    let b = to_linear(c.b);
    let l = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b).cbrt();
    let m = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b).cbrt();
    let s = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b).cbrt();
    let big_l = 0.2104542553 * l + 0.793617785 * m - 0.0040720468 * s;
    let a = 1.9779984951 * l - 2.428592205 * m + 0.4505937099 * s;
    let b_ch = 0.0259040371 * l + 0.7827717662 * m - 0.808675766 * s;
    let ch = a.hypot(b_ch);
    let h = if ch < 1e-6 {
        0.0
    } else {
        (b_ch.atan2(a).to_degrees() + 360.0) % 360.0
    };
    Oklch { l: big_l, c: ch, h }
}

fn oklch_linear(c: Oklch) -> [f64; 3] {
    let rad = c.h.to_radians();
    let a = c.c * rad.cos();
    let b = c.c * rad.sin();
    let l = (c.l + 0.3963377774 * a + 0.2158037573 * b).powi(3);
    let m = (c.l - 0.1055613458 * a - 0.0638541728 * b).powi(3);
    let s = (c.l - 0.0894841775 * a - 1.291485548 * b).powi(3);
    [
        4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
        -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
        -0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s,
    ]
}

fn oklch_to_rgb(c: Oklch) -> Rgb {
    let in_gamut = |ch: f64| {
        oklch_linear(Oklch { c: ch, ..c })
            .iter()
            .all(|&v| (-1e-4..=1.0 + 1e-4).contains(&v))
    };
    let mut ch = c.c.max(0.0);
    if !in_gamut(ch) {
        let (mut lo, mut hi) = (0.0, ch);
        for _ in 0..20 {
            let mid = (lo + hi) * 0.5;
            if in_gamut(mid) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        ch = lo;
    }
    let [r, g, b] = oklch_linear(Oklch {
        l: clamp(c.l, 0.0, 1.0),
        c: ch,
        h: c.h,
    });
    Rgb {
        r: from_linear(r),
        g: from_linear(g),
        b: from_linear(b),
    }
}

pub fn parse_color_rgb(value: &str) -> Option<(f64, f64, f64, f64)> {
    let s = value.trim().to_ascii_lowercase();
    if let Some(hex) = s.strip_prefix('#') {
        let expanded: String = if hex.len() == 3 || hex.len() == 4 {
            hex.chars().flat_map(|c| [c, c]).collect()
        } else {
            hex.to_string()
        };
        if expanded.len() != 6 && expanded.len() != 8 {
            return None;
        }
        let r = u8::from_str_radix(&expanded[0..2], 16).ok()? as f64;
        let g = u8::from_str_radix(&expanded[2..4], 16).ok()? as f64;
        let b = u8::from_str_radix(&expanded[4..6], 16).ok()? as f64;
        let a = if expanded.len() == 8 {
            u8::from_str_radix(&expanded[6..8], 16).ok()? as f64 / 255.0
        } else {
            1.0
        };
        return Some((r, g, b, a));
    }
    if let Some(inner) = s.strip_prefix("oklch(").and_then(|x| x.strip_suffix(')')) {
        let mut split = inner.split('/');
        let main = split.next()?.trim();
        let alpha = split.next().map(|a| a.trim());
        let parts: Vec<&str> = main
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter(|x| !x.is_empty())
            .collect();
        if parts.len() != 3 {
            return None;
        }
        let parse_num = |t: &str, scale: f64| -> Option<f64> {
            if t == "none" {
                Some(0.0)
            } else if let Some(p) = t.strip_suffix('%') {
                p.parse::<f64>().ok().map(|v| v / 100.0 * scale)
            } else {
                t.parse::<f64>().ok()
            }
        };
        let l = parse_num(parts[0], 1.0)?;
        let c = parse_num(parts[1], 0.4)?;
        let h = if parts[2] == "none" {
            0.0
        } else {
            parts[2].parse::<f64>().ok()?
        };
        let a = match alpha {
            Some(at) => parse_num(at, 1.0)?,
            None => 1.0,
        };
        let rgb = oklch_to_rgb(Oklch {
            l: clamp(l, 0.0, 1.0),
            c: c.max(0.0),
            h,
        });
        return Some((rgb.r, rgb.g, rgb.b, clamp(a, 0.0, 1.0)));
    }
    None
}

fn parse_rgb(s: &str) -> Option<Rgb> {
    parse_color_rgb(s).map(|(r, g, b, _)| Rgb { r, g, b })
}

fn mix(a: Rgb, b: Rgb, t: f64) -> Rgb {
    Rgb {
        r: a.r + (b.r - a.r) * t,
        g: a.g + (b.g - a.g) * t,
        b: a.b + (b.b - a.b) * t,
    }
}

fn luminance(c: Rgb) -> f64 {
    0.2126 * to_linear(c.r) + 0.7152 * to_linear(c.g) + 0.0722 * to_linear(c.b)
}

fn round8(c: Rgb) -> Rgb {
    Rgb {
        r: c.r.round(),
        g: c.g.round(),
        b: c.b.round(),
    }
}

fn contrast(a: Rgb, b: Rgb) -> f64 {
    let x = luminance(round8(a));
    let y = luminance(round8(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}

fn worst(c: Rgb, on: &[Rgb]) -> f64 {
    on.iter().map(|&s| contrast(c, s)).fold(f64::INFINITY, f64::min)
}

fn is_dark_rgb(c: Rgb) -> bool {
    luminance(c) < 0.179
}

fn solve(base: Oklch, on: &[Rgb], target: f64, lighter: bool) -> Rgb {
    let init = oklch_to_rgb(base);
    if worst(init, on) >= target {
        return init;
    }
    let (mut lo, mut hi) = if lighter { (base.l, 1.0) } else { (0.0, base.l) };
    for _ in 0..24 {
        let mid = (lo + hi) * 0.5;
        let ok = worst(oklch_to_rgb(Oklch { l: mid, ..base }), on) >= target;
        if ok == lighter {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    oklch_to_rgb(Oklch {
        l: if lighter { hi } else { lo },
        ..base
    })
}

fn soften(fg: Rgb, bg: Rgb, on: &[Rgb], target: f64) -> Rgb {
    let (mut lo, mut hi) = (0.0, 1.0);
    for _ in 0..20 {
        let mid = (lo + hi) * 0.5;
        if worst(mix(fg, bg, mid), on) >= target {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    mix(fg, bg, lo)
}

fn readable_on(bg: Rgb) -> Rgb {
    let light = Rgb { r: 255.0, g: 255.0, b: 255.0 };
    let dark = Rgb { r: 17.0, g: 17.0, b: 19.0 };
    if contrast(light, bg) >= contrast(dark, bg) {
        light
    } else {
        dark
    }
}

fn to_rune(c: Rgb) -> Color {
    Color {
        r: to_linear(c.r) as f32,
        g: to_linear(c.g) as f32,
        b: to_linear(c.b) as f32,
        a: 1.0,
    }
}

pub fn with_alpha(c: Color, a: f32) -> Color {
    Color { a, ..c }
}

pub fn hex_color(s: &str) -> Color {
    parse_rgb(s).map(to_rune).unwrap_or(Color::BLACK)
}

pub fn built_in_themes() -> Vec<ThemeDef> {
    let make = |id: &str, label: &str, lc: &str, la: &str, dc: &str, da: &str| {
        let mut light = BTreeMap::new();
        let mut dark = BTreeMap::new();
        if !lc.is_empty() {
            light.insert("canvas".into(), lc.into());
        }
        if !la.is_empty() {
            light.insert("accent".into(), la.into());
        }
        if !dc.is_empty() {
            dark.insert("canvas".into(), dc.into());
        }
        if !da.is_empty() {
            dark.insert("accent".into(), da.into());
        }
        ThemeDef {
            id: id.into(),
            label: label.into(),
            light,
            dark,
        }
    };
    vec![
        make("graphite", "Graphite", "", "", "", ""),
        make("mono", "Mono", "#fafafa", "#18181b", "#0e0e0f", "#e4e4e7"),
        make(
            "grove",
            "Grove",
            "oklch(0.972 0.0055 157.2)",
            "oklch(0.523 0.112 158.1)",
            "oklch(0.235 0.018 162.8)",
            "oklch(0.796 0.133 157.3)",
        ),
        make(
            "ocean",
            "Ocean",
            "oklch(0.974 0.0029 241.6)",
            "oklch(0.537 0.12 247)",
            "oklch(0.225 0.022 250.6)",
            "oklch(0.759 0.106 241.5)",
        ),
        make(
            "ember",
            "Ember",
            "oklch(0.977 0.0027 60.7)",
            "oklch(0.553 0.129 44.7)",
            "oklch(0.225 0.016 42)",
            "oklch(0.762 0.124 52.1)",
        ),
        make(
            "iris",
            "Iris",
            "oklch(0.977 0.0039 303.2)",
            "oklch(0.525 0.154 294.2)",
            "oklch(0.215 0.028 293.7)",
            "oklch(0.672 0.169 293.9)",
        ),
    ]
}

pub fn resolve_palette(theme: &ThemeDef, dark: bool) -> Palette {
    let (spec, other) = if dark {
        (&theme.dark, &theme.light)
    } else {
        (&theme.light, &theme.dark)
    };
    let default_canvas = if dark { "#0f1012" } else { "#fafafa" };
    let default_accent = if dark { "#2c6be6" } else { "#2563eb" };
    let canvas_str = spec.get("canvas").map(|s| s.as_str()).unwrap_or(default_canvas);
    let accent_str = spec
        .get("accent")
        .or_else(|| other.get("accent"))
        .map(|s| s.as_str())
        .unwrap_or(default_accent);

    let given = parse_rgb(canvas_str).unwrap_or_else(|| parse_rgb(default_canvas).unwrap());
    let accent_rgb = parse_rgb(accent_str).unwrap_or_else(|| parse_rgb(default_accent).unwrap());

    let base = rgb_to_oklch(given);
    let acc = rgb_to_oklch(accent_rgb);
    let l0 = clamp(base.l, if dark { 0.1 } else { 0.9 }, if dark { 0.32 } else { 1.0 });
    let hue = if base.c > 0.006 { base.h } else { acc.h };
    let tint = base.c.min(0.05);
    let at = |d: f64| oklch_to_rgb(Oklch { l: clamp(l0 + d, 0.0, 1.0), c: tint, h: hue });

    let canvas = if (l0 - base.l).abs() < 1e-9 { given } else { at(0.0) };
    let (chrome, surface, surface_raised, surface_overlay, hover, border, border_strong, input, input_bg, map_bg) =
        if dark {
            (
                at(-0.012),
                at(0.03),
                at(0.05),
                at(0.06),
                at(0.07),
                at(0.085),
                at(0.135),
                at(0.16),
                at(-0.016),
                at(-0.04),
            )
        } else {
            (
                at(-0.018),
                at(0.03),
                at(-0.012),
                at(0.03),
                at(-0.022),
                at(-0.085),
                at(-0.13),
                at(-0.16),
                at(0.03),
                at(-0.05),
            )
        };

    let surfaces = [canvas, chrome, surface, surface_raised, hover];
    let panels = &surfaces[..4];

    let text = solve(
        Oklch {
            l: if dark { 0.95 } else { 0.22 },
            c: tint.min(0.012),
            h: hue,
        },
        panels,
        7.0,
        dark,
    );
    let away = if dark { chrome } else { canvas };
    let text_muted = soften(text, away, &surfaces, if dark { 5.2 } else { 5.0 });
    let text_faint = soften(text, away, panels, 3.2);

    let accent_hover = oklch_to_rgb(Oklch {
        l: clamp(acc.l + if is_dark_rgb(accent_rgb) { 0.06 } else { -0.06 }, 0.0, 1.0),
        ..acc
    });
    let accent_fg = readable_on(accent_rgb);
    let accent_text = solve(acc, &surfaces, 4.6, dark);
    let accent_surface = oklch_to_rgb(Oklch {
        l: clamp(l0 + if dark { 0.075 } else { -0.045 }, 0.0, 1.0),
        c: (acc.c * 0.5).min(0.09),
        h: acc.h,
    });
    let focus = solve(acc, &surfaces, 3.0, dark);

    let (succ_b, warn_b, warn_f, err_b, err_f) = if dark {
        ("#30c06f", "#fe9a00", "#ffb900", "#f2414a", "#ff6467")
    } else {
        ("#16a34a", "#f59e0b", "#b45309", "#e5313a", "#c10007")
    };
    let success = solve(rgb_to_oklch(parse_rgb(succ_b).unwrap()), panels, 3.0, dark);
    let wb = parse_rgb(warn_b).unwrap();
    let warning = solve(rgb_to_oklch(wb), panels, 3.0, dark);
    let warning_surface = mix(canvas, wb, if dark { 0.16 } else { 0.09 });
    let warning_fg = solve(
        rgb_to_oklch(parse_rgb(warn_f).unwrap()),
        &[warning_surface, canvas, chrome, surface, surface_raised],
        4.6,
        dark,
    );
    let eb = parse_rgb(err_b).unwrap();
    let error = solve(rgb_to_oklch(eb), panels, 3.0, dark);
    let error_surface = mix(canvas, eb, if dark { 0.16 } else { 0.09 });
    let error_fg = solve(
        rgb_to_oklch(parse_rgb(err_f).unwrap()),
        &[error_surface, canvas, chrome, surface, surface_raised],
        4.6,
        dark,
    );

    let neutral = acc.c <= 0.04;
    let warm = !neutral && acc.h > 15.0 && acc.h < 120.0;
    let chart1 = solve(
        if neutral {
            Oklch {
                l: if dark { 0.72 } else { 0.55 },
                c: 0.14,
                h: 255.0,
            }
        } else {
            Oklch {
                c: acc.c.max(0.11),
                ..acc
            }
        },
        panels,
        3.0,
        dark,
    );
    let chart2 = solve(
        Oklch {
            l: rgb_to_oklch(chart1).l,
            c: 0.15,
            h: if warm { 250.0 } else { 55.0 },
        },
        panels,
        3.0,
        dark,
    );
    let scrollbar = mix(surface, text, if dark { 0.2 } else { 0.22 });
    let scrollbar_hover = mix(surface, text, if dark { 0.34 } else { 0.38 });

    Palette {
        dark,
        canvas: to_rune(canvas),
        chrome: to_rune(chrome),
        surface: to_rune(surface),
        surface_raised: to_rune(surface_raised),
        surface_overlay: to_rune(surface_overlay),
        hover: to_rune(hover),
        border: to_rune(border),
        border_strong: to_rune(border_strong),
        input: to_rune(input),
        input_bg: to_rune(input_bg),
        text: to_rune(text),
        text_muted: to_rune(text_muted),
        text_faint: to_rune(text_faint),
        accent: to_rune(accent_rgb),
        accent_hover: to_rune(accent_hover),
        accent_fg: to_rune(accent_fg),
        accent_text: to_rune(accent_text),
        accent_surface: to_rune(accent_surface),
        focus: to_rune(focus),
        success: to_rune(success),
        warning: to_rune(warning),
        warning_fg: to_rune(warning_fg),
        warning_surface: to_rune(warning_surface),
        error: to_rune(error),
        error_fg: to_rune(error_fg),
        error_surface: to_rune(error_surface),
        chart1: to_rune(chart1),
        chart2: to_rune(chart2),
        map_bg: to_rune(map_bg),
        scrollbar: to_rune(scrollbar),
        scrollbar_hover: to_rune(scrollbar_hover),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_all_built_in_themes() {
        for t in built_in_themes() {
            let light = resolve_palette(&t, false);
            let dark = resolve_palette(&t, true);
            assert!(!light.dark);
            assert!(dark.dark);
            assert!(light.canvas.r > 0.8);
            assert!(dark.canvas.r < 0.3);
        }
    }
}
