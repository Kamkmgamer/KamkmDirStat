//! Crisp 16x16 SVG vector icons ported directly from `ui/index.html`.

use rune::{Color, El, LineCap, Shape, canvas};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::OnceLock;

#[derive(Hash, PartialEq, Eq)]
struct StrokeKey {
    ptr: usize,
    len: usize,
    width: u32,
    rgba: [u32; 4],
}

thread_local! {
    static STROKE_CACHE: RefCell<HashMap<StrokeKey, Shape>> = RefCell::new(HashMap::new());
}

fn svg_stroke_width(d: &'static str, width: f32, size: f32, color: Color) -> El {
    let key = StrokeKey {
        ptr: d.as_ptr() as usize,
        len: d.len(),
        width: width.to_bits(),
        rgba: [color.r.to_bits(), color.g.to_bits(), color.b.to_bits(), color.a.to_bits()],
    };
    let shape = STROKE_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(shape) = cache.get(&key) {
            return shape.clone();
        }
        if cache.len() >= 256 {
            cache.clear();
        }
        let shape = Shape::new().view_box(16.0, 16.0).stroke_svg(d, width, LineCap::Round, color);
        cache.insert(key, shape.clone());
        shape
    });
    canvas(shape).size(size, size)
}

pub(super) fn svg_stroke(d: &'static str, size: f32, color: Color) -> El {
    svg_stroke_width(d, 1.5, size, color)
}

pub fn directory(size: f32) -> El {
    static SHAPE: OnceLock<Shape> = OnceLock::new();
    let shape = SHAPE.get_or_init(|| {
        Shape::new()
            .view_box(16.0, 16.0)
            .fill_svg(
                "M1 3Q1 2 2 2H6L8 4H14Q15 4 15 5V13Q15 14 14 14H2Q1 14 1 13Z",
                crate::theme::hex_color("#D89818"),
            )
            .fill_svg("M2 5H14V9H2Z", crate::theme::hex_color("#FFF1CE"))
            .fill_svg(
                "M1 7H7L9 5.8H15V12.8Q15 13.6 14 13.6H2Q1 13.6 1 12.8Z",
                crate::theme::hex_color("#FBC447"),
            )
    });
    canvas(shape.clone()).size(size, size)
}

pub fn back(size: f32, color: Color) -> El {
    svg_stroke("M7 3 2 8l5 5M2 8h12", size, color)
}

pub fn forward(size: f32, color: Color) -> El {
    svg_stroke("M9 3l5 5-5 5M14 8H2", size, color)
}

pub fn document(size: f32, color: Color) -> El {
    svg_stroke("M3 1.5h6l4 4v9H3ZM9 2v4h4M6 9h4M6 11.5h3", size, color)
}

pub fn pause(size: f32, color: Color) -> El {
    svg_stroke("M5 3v10M11 3v10", size, color)
}

pub fn refresh(size: f32, color: Color) -> El {
    svg_stroke("M13.5 2.5v4h-4M13.25 6.25A5.5 5.5 0 1 0 13.25 10", size, color)
}

pub fn pin(size: f32, color: Color) -> El {
    svg_stroke("M5 2h6M6 2v5l-3 3h10l-3-3V2M8 10v4", size, color)
}

pub fn cut(size: f32, color: Color) -> El {
    svg_stroke(
        "M5 6l9 7M5 10l9-7M6 4.5a2.25 2.25 0 1 1-4.5 0 2.25 2.25 0 1 1 4.5 0M6 11.5a2.25 2.25 0 1 1-4.5 0 2.25 2.25 0 1 1 4.5 0",
        size,
        color,
    )
}

pub fn paste(size: f32, color: Color) -> El {
    svg_stroke("M5.5 3H3v11h10V3h-2.5M5.5 1.5h5v3h-5zM6 8h4M6 11h3", size, color)
}

pub fn preview(size: f32, color: Color) -> El {
    svg_stroke("M1.5 3h13v10h-13zM9 3v10", size, color)
}

pub fn camera(size: f32, color: Color) -> El {
    svg_stroke(
        "M1.5 5h3l1.5-2h4l1.5 2h3v8h-13zM10.5 8.5a2.5 2.5 0 1 1-5 0 2.5 2.5 0 1 1 5 0",
        size,
        color,
    )
}

pub fn pulse(size: f32, color: Color) -> El {
    svg_stroke("M1.5 8.5h3l2-5 3 9 2-4h3", size, color)
}

pub fn drive(size: f32, color: Color) -> El {
    svg_stroke(
        "M3.25 4h9.5a1.5 1.5 0 0 1 1.5 1.5v5a1.5 1.5 0 0 1-1.5 1.5h-9.5a1.5 1.5 0 0 1-1.5-1.5v-5A1.5 1.5 0 0 1 3.25 4Z M4.5 9.5h.01 M7 9.5h4.5",
        size,
        color,
    )
}

pub fn history(size: f32, color: Color) -> El {
    svg_stroke(
        "M2.25 5.25V1.75m0 3.5h3.5M2.4 5.1A6.25 6.25 0 1 1 1.75 9 M8 4.75V8l2.25 1.5",
        size,
        color,
    )
}

pub fn alert(size: f32, color: Color) -> El {
    svg_stroke("M8 1.75 14.25 13H1.75Z M8 6v3.25 M8 11.5h.01", size, color)
}

pub fn settings(size: f32, color: Color) -> El {
    svg_stroke("M1.5 4h2m4 0h7m-13 8h7m4 0h2 M7.5 4a2 2 0 1 1-4 0a2 2 0 1 1 4 0 M12.5 12a2 2 0 1 1-4 0a2 2 0 1 1 4 0", size, color)
}

pub fn panel(size: f32, color: Color) -> El {
    svg_stroke(
        "M3.25 2.5h9.5a1.5 1.5 0 0 1 1.5 1.5v8a1.5 1.5 0 0 1-1.5 1.5h-9.5a1.5 1.5 0 0 1-1.5-1.5V4a1.5 1.5 0 0 1 1.5-1.5Z M6 2.5v11",
        size,
        color,
    )
}

pub fn pc(size: f32, color: Color) -> El {
    svg_stroke(
        "M3 2.5h10a1.25 1.25 0 0 1 1.25 1.25v6a1.25 1.25 0 0 1-1.25 1.25H3A1.25 1.25 0 0 1 1.75 9.75v-6A1.25 1.25 0 0 1 3 2.5Z M5.5 13.75h5 M8 11v2.75",
        size,
        color,
    )
}

pub fn server(size: f32, color: Color) -> El {
    svg_stroke(
        "M3.2 2.5h9.6a1.2 1.2 0 0 1 1.2 1.2v2.1a1.2 1.2 0 0 1-1.2 1.2H3.2A1.2 1.2 0 0 1 2 5.8V3.7a1.2 1.2 0 0 1 1.2-1.2Z M3.2 9h9.6a1.2 1.2 0 0 1 1.2 1.2v2.1a1.2 1.2 0 0 1-1.2 1.2H3.2A1.2 1.2 0 0 1 2 12.3v-2.1A1.2 1.2 0 0 1 3.2 9Z M4.5 4.75h.01 M4.5 11.25h.01",
        size,
        color,
    )
}

pub fn folder(size: f32, color: Color) -> El {
    svg_stroke(
        "M1.75 4.25c0-.83.67-1.5 1.5-1.5h3l1.5 1.75h5c.83 0 1.5.67 1.5 1.5v5.75c0 .83-.67 1.5-1.5 1.5H3.25c-.83 0-1.5-.67-1.5-1.5Z",
        size,
        color,
    )
}

pub fn scan(size: f32, color: Color) -> El {
    svg_stroke(
        "M2 5V3.25C2 2.56 2.56 2 3.25 2H5 M11 2h1.75c.69 0 1.25.56 1.25 1.25V5 M14 11v1.75c0 .69-.56 1.25-1.25 1.25H11 M5 14H3.25C2.56 14 2 13.44 2 12.75V11 M5 8h6",
        size,
        color,
    )
}

pub fn shield(size: f32, color: Color) -> El {
    svg_stroke(
        "M8 1.75 2.75 3.75v4c0 3.1 2.2 5.4 5.25 6.5 3.05-1.1 5.25-3.4 5.25-6.5v-4Z M8 5.25v3 M8 10.75h.01",
        size,
        color,
    )
}

pub fn lock(size: f32, color: Color) -> El {
    svg_stroke(
        "M4.5 7h7a1.5 1.5 0 0 1 1.5 1.5v4a1.5 1.5 0 0 1-1.5 1.5h-7A1.5 1.5 0 0 1 3 12.5v-4A1.5 1.5 0 0 1 4.5 7Z M5.25 7V5a2.75 2.75 0 0 1 5.5 0v2",
        size,
        color,
    )
}

pub fn cpu(size: f32, color: Color) -> El {
    svg_stroke(
        "M5 3.5h6a1.5 1.5 0 0 1 1.5 1.5v6a1.5 1.5 0 0 1-1.5 1.5H5A1.5 1.5 0 0 1 3.5 11V5A1.5 1.5 0 0 1 5 3.5Z M6.5 6h3a.5.5 0 0 1 .5.5v3a.5.5 0 0 1-.5.5h-3a.5.5 0 0 1-.5-.5v-3a.5.5 0 0 1 .5-.5Z M6 1.5v2 M10 1.5v2 M6 12.5v2 M10 12.5v2 M1.5 6h2 M1.5 10h2 M12.5 6h2 M12.5 10h2",
        size,
        color,
    )
}

pub fn mem(size: f32, color: Color) -> El {
    svg_stroke(
        "M2.75 4.5h10.5a1 1 0 0 1 1 1v4a1 1 0 0 1-1 1H2.75a1 1 0 0 1-1-1v-4a1 1 0 0 1 1-1Z M4.5 10.5v2 M7 10.5v2 M9.5 10.5v2 M12 10.5v2 M4.5 6.75v1.5 M7 6.75v1.5 M9.5 6.75v1.5",
        size,
        color,
    )
}

pub fn gpu(size: f32, color: Color) -> El {
    svg_stroke(
        "M3 4h10a1.25 1.25 0 0 1 1.25 1.25v5a1.25 1.25 0 0 1-1.25 1.25H3a1.25 1.25 0 0 1-1.25-1.25v-5A1.25 1.25 0 0 1 3 4Z M11.5 7.75a2 2 0 1 1-4 0 2 2 0 0 1 4 0Z M4 6.5v2.5 M3.5 11.5v2",
        size,
        color,
    )
}

pub fn net(size: f32, color: Color) -> El {
    svg_stroke(
        "M5 2.5v10 M2.5 10 5 12.5 7.5 10 M11 13.5v-10 M8.5 6 11 3.5 13.5 6",
        size,
        color,
    )
}

pub fn list(size: f32, color: Color) -> El {
    svg_stroke("M5.5 4h8 M5.5 8h8 M5.5 12h8 M2.5 4h.01 M2.5 8h.01 M2.5 12h.01", size, color)
}

pub fn grid(size: f32, color: Color) -> El {
    svg_stroke("M2 2h4.5v4.5H2Z M9.5 2H14v4.5H9.5Z M2 9.5h4.5V14H2Z M9.5 9.5H14V14H9.5Z", size, color)
}

pub fn minus(size: f32, color: Color) -> El {
    svg_stroke("M3.25 8h9.5", size, color)
}

pub fn search(size: f32, color: Color) -> El {
    svg_stroke(
        "M11.25 7a4.25 4.25 0 1 1-8.5 0 4.25 4.25 0 0 1 8.5 0Z M10.25 10.25 13.5 13.5",
        size,
        color,
    )
}

pub fn stop(size: f32, color: Color) -> El {
    svg_stroke(
        "M5.25 3.75h5.5a1.5 1.5 0 0 1 1.5 1.5v5.5a1.5 1.5 0 0 1-1.5 1.5h-5.5a1.5 1.5 0 0 1-1.5-1.5v-5.5a1.5 1.5 0 0 1 1.5-1.5Z",
        size,
        color,
    )
}

pub fn check(size: f32, color: Color) -> El {
    svg_stroke_width("M3.5 8.5 6.5 11.5 12.5 4.5", 2.1, size, color)
}

pub fn logo_mark() -> El {
    static SHAPE: OnceLock<Shape> = OnceLock::new();
    let shape = SHAPE.get_or_init(|| {
        let tile_bg = crate::theme::hex_color("#252830");
        let tile_border = Color {
            r: 1.0,
            g: 1.0,
            b: 1.0,
            a: 0.12,
        };
        let blue = crate::theme::hex_color("#4392f7");
        let coral = crate::theme::hex_color("#f07554");
        let green = crate::theme::hex_color("#58c97d");
        Shape::new()
            .view_box(24.0, 24.0)
            .rounded_rect([1.0, 1.0, 22.0, 22.0], 5.0, tile_bg)
            .rounded_rect([4.3, 4.3, 7.83, 15.4], 0.8, blue)
            .rounded_rect([13.03, 4.3, 6.67, 7.25], 0.8, coral)
            .rounded_rect([13.03, 12.45, 6.67, 7.25], 0.8, green)
            .stroke_svg(
                "M6 1.5h12a4.5 4.5 0 0 1 4.5 4.5v12a4.5 4.5 0 0 1-4.5 4.5H6A4.5 4.5 0 0 1 1.5 18V6A4.5 4.5 0 0 1 6 1.5Z",
                1.0,
                LineCap::Round,
                tile_border,
            )
    });
    canvas(shape.clone()).size(20.0, 20.0)
}

pub fn sun(size: f32, color: Color) -> El {
    svg_stroke(
        "M10.75 8a2.75 2.75 0 1 1-5.5 0 2.75 2.75 0 0 1 5.5 0Z M8 1.5v1.25 M8 13.25v1.25 M1.5 8h1.25 M13.25 8h1.25 M3.4 3.4l.9.9 M11.7 11.7l.9.9 M3.4 12.6l.9-.9 M11.7 4.3l.9-.9",
        size,
        color,
    )
}

pub fn moon(size: f32, color: Color) -> El {
    svg_stroke("M13.25 9.5A5.75 5.75 0 0 1 6.5 2.75a5.75 5.75 0 1 0 6.75 6.75Z", size, color)
}

pub fn close_x(size: f32, color: Color) -> El {
    svg_stroke("M4 4l8 8 M12 4l-8 8", size, color)
}

pub fn plus(size: f32, color: Color) -> El {
    svg_stroke("M8 3.25v9.5 M3.25 8h9.5", size, color)
}

pub fn import(size: f32, color: Color) -> El {
    svg_stroke("M8 10.75v-8.5 M4.75 5.5 8 2.25l3.25 3.25 M2.75 13.25h10.5", size, color)
}

pub fn download(size: f32, color: Color) -> El {
    svg_stroke("M8 2.5v8 M4.75 7.5 8 10.75l3.25-3.25 M2.75 13.25h10.5", size, color)
}

pub fn chev_right(size: f32, color: Color) -> El {
    svg_stroke("m6 3.5 4.5 4.5L6 12.5", size, color)
}

pub fn chev_left(size: f32, color: Color) -> El {
    svg_stroke("m10 3.5-4.5 4.5 4.5 4.5", size, color)
}

pub fn up(size: f32, color: Color) -> El {
    svg_stroke("M8 13V3.5M3.75 7.5 8 3.25l4.25 4.25", size, color)
}

pub fn map(size: f32, color: Color) -> El {
    svg_stroke(
        "M3.25 1.75h9.5a1.5 1.5 0 0 1 1.5 1.5v9.5a1.5 1.5 0 0 1-1.5 1.5h-9.5a1.5 1.5 0 0 1-1.5-1.5v-9.5a1.5 1.5 0 0 1 1.5-1.5Z M8.5 1.75v12.5 M8.5 8h5.75 M1.75 9.5H8.5 M11.5 8v6.25",
        size,
        color,
    )
}

pub fn x(size: f32, color: Color) -> El {
    svg_stroke("m4 4 8 8M12 4l-8 8", size, color)
}

pub fn broom(size: f32, color: Color) -> El {
    svg_stroke(
        "M13.75 2.25 8.5 7.5 M7.25 6.75 9.25 8.75 8.5 9.5c-.4 1.9-1.7 3.4-3.6 4.25H1.75c.1-2.4 1.1-4.3 3.1-5.35Z M4.25 11.5 6 9.75",
        size,
        color,
    )
}

pub fn pen(size: f32, color: Color) -> El {
    svg_stroke("M10.5 2.75 13.25 5.5 5.75 13H3v-2.75z", size, color)
}

pub fn copy(size: f32, color: Color) -> El {
    svg_stroke(
        "M7 5.5h5c.83 0 1.5.67 1.5 1.5v5c0 .83-.67 1.5-1.5 1.5H7c-.83 0-1.5-.67-1.5-1.5V7c0-.83.67-1.5 1.5-1.5z M10.5 5.5V3.75c0-.69-.56-1.25-1.25-1.25h-5.5c-.69 0-1.25.56-1.25 1.25v5.5c0 .69.56 1.25 1.25 1.25H5.5",
        size,
        color,
    )
}

pub fn trash_can(size: f32, color: Color) -> El {
    svg_stroke(
        "M2.75 4.25h10.5 M6.25 4.25V3c0-.41.34-.75.75-.75h2c.41 0 .75.34.75.75v1.25 M4 4.25l.6 8.4c.05.62.57 1.1 1.2 1.1h4.4c.63 0 1.15-.48 1.2-1.1l.6-8.4",
        size,
        color,
    )
}

pub fn shield_alert(size: f32, color: Color) -> El {
    svg_stroke(
        "M8 1.75 2.75 3.75v4c0 3.1 2.2 5.4 5.25 6.5 3.05-1.1 5.25-3.4 5.25-6.5v-4z M8 5.25v3 M8 10.75h.01",
        size,
        color,
    )
}

pub fn file_open(size: f32, color: Color) -> El {
    svg_stroke(
        "M1.75 4.25c0-.83.67-1.5 1.5-1.5h3l1.5 1.75h5c.83 0 1.5.67 1.5 1.5v5.75c0 .83-.67 1.5-1.5 1.5H3.25c-.83 0-1.5-.67-1.5-1.5z",
        size,
        color,
    )
}

pub fn layout(size: f32, color: Color) -> El {
    svg_stroke(
        "M2.95 1.75h2.85a1.2 1.2 0 0 1 1.2 1.2v2.85a1.2 1.2 0 0 1-1.2 1.2H2.95a1.2 1.2 0 0 1-1.2-1.2V2.95a1.2 1.2 0 0 1 1.2-1.2Z M10.2 1.75h2.85a1.2 1.2 0 0 1 1.2 1.2v2.85a1.2 1.2 0 0 1-1.2 1.2H10.2A1.2 1.2 0 0 1 9 5.8V2.95a1.2 1.2 0 0 1 1.2-1.2Z M2.95 9h10.1a1.2 1.2 0 0 1 1.2 1.2v2.85a1.2 1.2 0 0 1-1.2 1.2H2.95a1.2 1.2 0 0 1-1.2-1.2V10.2A1.2 1.2 0 0 1 2.95 9Z",
        size,
        color,
    )
}

pub fn eye_off(size: f32, color: Color) -> El {
    svg_stroke(
        "M6.6 3.4A6.6 6.6 0 0 1 8 3.25c3.5 0 5.75 3.25 6.25 4.75-.2.6-.7 1.5-1.45 2.35M4.1 4.6C2.9 5.5 2.1 6.8 1.75 8c.5 1.5 2.75 4.75 6.25 4.75 1.2 0 2.3-.4 3.2-1M6.6 6.6a2 2 0 0 0 2.8 2.8M2.25 2.25l11.5 11.5",
        size,
        color,
    )
}

pub fn archive(size: f32, color: Color) -> El {
    svg_stroke(
        "M2.25 3.25h11.5a1 1 0 0 1 1 1v2a.75.75 0 0 1-.75.75H2a.75.75 0 0 1-.75-.75v-2a1 1 0 0 1 1-1ZM3 7v5.5a1.25 1.25 0 0 0 1.25 1.25h7.5A1.25 1.25 0 0 0 13 12.5V7 M6.5 9.75h3",
        size,
        color,
    )
}

pub fn tag(size: f32, color: Color) -> El {
    svg_stroke(
        "M2.5 8.5V3.5a1 1 0 0 1 1-1h5l5.25 5.25a1 1 0 0 1 0 1.41l-4.59 4.59a1 1 0 0 1-1.41 0ZM5.5 5.5h.01",
        size,
        color,
    )
}

pub fn tray(size: f32, color: Color) -> El {
    svg_stroke(
        "M2.25 9.25h3.25l1 1.75h3l1-1.75h3.25 M2.25 9.25V12.25a1.5 1.5 0 0 0 1.5 1.5h8.5a1.5 1.5 0 0 0 1.5-1.5V9.25L12.25 3.5a1.25 1.25 0 0 0-1.2-.9H4.95a1.25 1.25 0 0 0-1.2.9Z",
        size,
        color,
    )
}

pub fn diff(size: f32, color: Color) -> El {
    svg_stroke(
        "M5.5 2.5v5 M3 5h5 M10.5 2.5v11 M3 11h5 M10.5 8h3",
        size,
        color,
    )
}

pub fn swap(size: f32, color: Color) -> El {
    svg_stroke(
        "M3 5.5h10M10.5 3 13 5.5 10.5 8 M13 10.5H3M5.5 8 3 10.5 5.5 13",
        size,
        color,
    )
}

pub fn bookmark(size: f32, color: Color) -> El {
    svg_stroke(
        "M4 2.25h8a1 1 0 0 1 1 1V13.75L8 10.5 3 13.75V3.25a1 1 0 0 1 1-1Z",
        size,
        color,
    )
}

pub fn port(size: f32, color: Color) -> El {
    svg_stroke(
        "M8 2.25a5.75 5.75 0 1 0 0 11.5a5.75 5.75 0 1 0 0-11.5ZM8 5.25a2.75 2.75 0 1 0 0 5.5a2.75 2.75 0 1 0 0-5.5ZM2.5 8h2.75M10.75 8h2.75",
        size,
        color,
    )
}

pub fn terminal(size: f32, color: Color) -> El {
    svg_stroke(
        "M2.5 3h11a1.25 1.25 0 0 1 1.25 1.25v7.5A1.25 1.25 0 0 1 13.5 13h-11a1.25 1.25 0 0 1-1.25-1.25v-7.5A1.25 1.25 0 0 1 2.5 3Z M4.5 6.25 7 8.25 4.5 10.25 M8.5 10.25h3",
        size,
        color,
    )
}

pub fn chev_down(size: f32, color: Color) -> El {
    svg_stroke("m4 6 4 4 4-4", size, color)
}

pub fn down(size: f32, color: Color) -> El {
    svg_stroke("M8 3v9.5M3.75 8.5 8 12.75l4.25-4.25", size, color)
}

pub fn maximize(size: f32, color: Color) -> El {
    svg_stroke(
        "M3 6V3.5A.5.5 0 0 1 3.5 3H6 M10 3h2.5a.5.5 0 0 1 .5.5V6 M13 10v2.5a.5.5 0 0 1-.5.5H10 M6 13H3.5a.5.5 0 0 1-.5-.5V10",
        size,
        color,
    )
}

pub fn float_panel(size: f32, color: Color) -> El {
    svg_stroke(
        "M3.25 3.25h9.5a1.25 1.25 0 0 1 1.25 1.25v7a1.25 1.25 0 0 1-1.25 1.25h-9.5A1.25 1.25 0 0 1 2 11.5v-7a1.25 1.25 0 0 1 1.25-1.25Z M2 6h12",
        size,
        color,
    )
}

pub fn dock_bottom(size: f32, color: Color) -> El {
    svg_stroke(
        "M3.25 2.5h9.5a1.25 1.25 0 0 1 1.25 1.25v8.5a1.25 1.25 0 0 1-1.25 1.25h-9.5A1.25 1.25 0 0 1 2 12.25v-8.5A1.25 1.25 0 0 1 3.25 2.5Z M2 9.25h12",
        size,
        color,
    )
}
