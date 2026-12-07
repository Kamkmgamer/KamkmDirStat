//! Modal dialogs: Appearance (System/Light/Dark + 6 built-in themes) and Confirmation
//! dialogs for deleting files, clearing caches, and ending processes.

use crate::format::format_bytes;
use crate::theme::{self, AppearanceMode, Palette};
use crate::ui::state::{AppState, ConfirmAction};
use crate::ui::{fs, fs_medium, h_div, icons};
use rune::{Color, El, LineCap, Shape, canvas, col, el, row, text};

fn backdrop(child: El, p: Palette) -> El {
    let mut c = if p.dark { Color::BLACK } else { theme::hex_color("#18181e") };
    c.a = if p.dark { 0.58 } else { 0.28 };
    el().w_full()
        .h_full()
        .absolute(0.0, 0.0)
        .center()
        .fill(c)
        .child(child)
}

fn with_alpha(mut c: Color, a: f32) -> Color {
    c.a *= a;
    c
}

/// The theme preview: a tiny window drawn in the theme's own colours, as `.wire` in style.css.
fn wireframe(t: &Palette, w: f32, h: f32) -> El {
    let side_w = w * 0.30;
    let px0 = w * 0.36;
    let px1 = w - w * 0.06;
    let (py0, py1) = (17.0, h - 8.0);
    let pw = px1 - px0;
    // Sparkline: the path from appearance.js in a 100x24 box, stretched over the panel.
    let (sx, sw) = (px0 + 1.0 + (pw - 2.0) * 0.06, (pw - 2.0) * 0.88);
    let (sy, sh) = (py1 - 1.0 - 4.0 - 22.0, 22.0);
    let pts = [
        (0.0, 19.0),
        (14.0, 14.0),
        (26.0, 17.0),
        (40.0, 8.0),
        (54.0, 12.0),
        (68.0, 4.0),
        (82.0, 9.0),
        (100.0, 6.0),
    ];
    let mut d = String::new();
    for (i, (x, y)) in pts.iter().enumerate() {
        d.push_str(&format!(
            "{}{:.2} {:.2} ",
            if i == 0 { "M" } else { "L" },
            sx + x / 100.0 * sw,
            sy + y / 24.0 * sh
        ));
    }
    let muted = with_alpha(t.text_muted, 0.55);
    let shape = Shape::new()
        .view_box(w, h)
        .rounded_rect([0.0, 0.0, w, h], 5.0, t.border)
        .rounded_rect([1.0, 1.0, w - 2.0, h - 2.0], 4.0, t.canvas)
        // title bar
        .rounded_rect_corners([1.0, 1.0, w - 2.0, 10.0], [4.0, 4.0, 0.0, 0.0], t.border)
        .rounded_rect_corners([1.0, 1.0, w - 2.0, 9.0], [4.0, 4.0, 0.0, 0.0], t.chrome)
        // sidebar
        .rounded_rect_corners([1.0, 11.0, side_w, h - 12.0], [0.0, 0.0, 0.0, 4.0], t.border)
        .rounded_rect_corners([1.0, 11.0, side_w - 1.0, h - 12.0], [0.0, 0.0, 0.0, 4.0], t.chrome)
        .rounded_rect([w * 0.07, 17.0, w * 0.16, 3.0], 1.5, muted)
        .rounded_rect([w * 0.07, 24.0, w * 0.12, 3.0], 1.5, muted)
        .rounded_rect([w * 0.07, 31.0, w * 0.16, 3.0], 1.5, muted)
        .rounded_rect([w * 0.05, h - 7.0 - 7.0, w * 0.20, 7.0], 2.0, t.accent)
        // panel
        .rounded_rect([px0, py0, pw, py1 - py0], 3.0, t.border)
        .rounded_rect([px0 + 1.0, py0 + 1.0, pw - 2.0, py1 - py0 - 2.0], 2.0, t.surface)
        .rounded_rect(
            [px0 + 1.0 + (pw - 2.0) * 0.08, py0 + 1.0 + 7.0, (pw - 2.0) * 0.46, 3.0],
            1.5,
            with_alpha(t.text, 0.85),
        )
        .stroke_svg(&d, 2.0, LineCap::Round, t.chart1);
    canvas(shape).size(w, h)
}

fn small_btn(key: &str, label: &str, icon: El, ghost: bool, p: Palette) -> El {
    let mut b = row()
        .key(key.to_string())
        .role("button")
        .label(label)
        .focusable(true)
        .h(26.0)
        .px(9.0)
        .gap(7.0)
        .center_y()
        .radius(6.0)
        .hover(p.hover)
        .child(icon)
        .child(text(label.to_string()).font(fs_medium(12.0)).color(p.text));
    if !ghost {
        b = b.fill(p.surface).border(1.0, p.border_strong);
    }
    b
}

fn appearance_dialog(s: &AppState, p: Palette) -> El {
    let mode_btn = |label: &str, m: AppearanceMode, icon: El| {
        let active = s.settings.mode == m;
        let mut seg = row()
            .key(format!("mode-{label}"))
            .role("radio")
            .label(label)
            .checked(active)
            .focusable(true)
            .grow(1.0)
            .h(28.0)
            .gap(7.0)
            .center()
            .radius(6.0)
            .on_press(move |s: &mut AppState| {
                s.settings.mode = m;
                s.save_prefs();
                { let d = s.last_system_dark.get(); s.rerender_treemaps(d); }
            })
            .child(icon)
            .child(
                text(label.to_string())
                    .font(fs_medium(12.5))
                    .color(if active { p.text } else { p.text_muted }),
            );
        if active {
            seg = seg
                .fill(p.surface_overlay)
                .border(1.0, p.border_strong)
                .shadow(1.0, 2.0, Color { r: 0.0, g: 0.0, b: 0.0, a: 0.12 });
        }
        seg
    };
    let ic = |m: AppearanceMode| if s.settings.mode == m { p.text } else { p.text_muted };

    let seg = row()
        .w(260.0)
        .padding(2.0)
        .gap(2.0)
        .radius(8.0)
        .fill(p.surface_raised)
        .border(1.0, p.border)
        .child(mode_btn("System", AppearanceMode::System, icons::pc(15.0, ic(AppearanceMode::System))))
        .child(mode_btn("Light", AppearanceMode::Light, icons::sun(15.0, ic(AppearanceMode::Light))))
        .child(mode_btn("Dark", AppearanceMode::Dark, icons::moon(15.0, ic(AppearanceMode::Dark))));

    // Four cards a row: (620 - 2 border - 40 padding - 3 * 10 gap) / 4.
    const CARD_W: f32 = 137.0;
    let wire_w = CARD_W - 12.0;
    let mut grid = col().w_full().gap(10.0);
    let mut line = row().w_full().gap(10.0);
    for (idx, tdef) in s.themes.iter().enumerate() {
        if idx > 0 && idx % 4 == 0 {
            grid = grid.child(line);
            line = row().w_full().gap(10.0);
        }
        let pal = theme::resolve_palette(tdef, p.dark);
        let active = s.settings.theme == tdef.id;
        let tid = tdef.id.clone();
        let card = col()
            .key(format!("theme-{}", tdef.id))
            .role("radio")
            .label(tdef.label.clone())
            .checked(active)
            .focusable(true)
            .w(CARD_W)
            .pt(5.0)
            .px(5.0)
            .pb(9.0)
            .gap(9.0)
            .radius(9.0)
            .fill(p.surface)
            .border(if active { 2.0 } else { 1.0 }, if active { p.accent_text } else { p.border })
            .on_press(move |s: &mut AppState| {
                s.settings.theme = tid.clone();
                s.save_prefs();
                { let d = s.last_system_dark.get(); s.rerender_treemaps(d); }
            })
            .child(wireframe(&pal, wire_w, 66.0))
            .child(
                row()
                    .px(4.0)
                    .h(19.0)
                    .center_y()
                    .child(text(tdef.label.clone()).font(fs_medium(12.5)).color(p.text)),
            );
        line = line.child(card);
    }
    grid = grid.child(line);

    let close = row()
        .key("appearance-close")
        .role("button")
        .label("Close")
        .focusable(true)
        .size(30.0, 30.0)
        .center()
        .radius(6.0)
        .hover(p.hover)
        .on_press(|s: &mut AppState| s.appearance_open = false)
        .child(icons::close_x(16.0, p.text_muted));

    let head = row()
        .w_full()
        .pl(20.0)
        .pr(12.0)
        .py(14.0)
        .justify_between()
        .center_y()
        .child(text("Appearance").font(fs_medium(16.0)).color(p.text))
        .child(close);

    let actions = row()
        .w_full()
        .gap(6.0)
        .center_y()
        .child(small_btn("theme-new", "New theme", icons::plus(15.0, p.text), false, p))
        .child(small_btn("theme-import", "Import", icons::import(15.0, p.text), false, p))
        .child(el().grow(1.0))
        .child(small_btn("theme-export", "Export", icons::download(15.0, p.text), true, p));

    let body = col()
        .w_full()
        .pt(20.0)
        .px(20.0)
        .pb(18.0)
        .gap(12.0)
        .child(
            row()
                .w_full()
                .justify_between()
                .center_y()
                .gap(16.0)
                .child(text("Mode").font(fs_medium(13.0)).color(p.text))
                .child(seg),
        )
        .child(
            col()
                .w_full()
                .gap(10.0)
                .child(text("Theme").font(fs_medium(13.0)).color(p.text))
                .child(grid)
                .child(actions),
        );

    let shadow = Color { r: 0.0, g: 0.0, b: 0.0, a: if p.dark { 0.5 } else { 0.14 } };
    let panel = col()
        .key("appearance-dialog")
        .w(620.0)
        .radius(12.0)
        .fill(p.surface_overlay)
        .border(1.0, p.border_strong)
        .shadow(18.0, 48.0, shadow)
        .clip_rounded(12.0)
        .child(head)
        .child(h_div(p.border))
        .child(body);

    backdrop(panel, p)
}

fn confirm_dialog(action: &ConfirmAction, p: Palette) -> El {
    let (title, body, ok_label) = match action {
        ConfirmAction::DeleteTrash { name, path, size, .. } => (
            format!("Move \"{name}\" to Recycle Bin?"),
            format!("{} ({}) will be moved to the Recycle Bin.", path, format_bytes(*size)),
            "Move to Recycle Bin",
        ),
        ConfirmAction::DeletePermanent { name, path, size, .. } => (
            format!("Delete \"{name}\" permanently?"),
            format!("{} ({}) cannot be recovered.", path, format_bytes(*size)),
            "Delete permanently",
        ),
        ConfirmAction::EndProcess { pid, name, force } => (
            format!(
                "{} \"{name}\"?",
                if *force { "Force end" } else { "End" }
            ),
            format!(
                "PID {pid} will be {}.",
                if *force { "terminated immediately" } else { "asked to exit" }
            ),
            if *force { "Force end" } else { "End process" },
        ),
        ConfirmAction::ExecuteCleanup { total_size, count } => (
            format!("Clear {count} selected categories?"),
            format!(
                "This permanently deletes {} of caches and build files.",
                format_bytes(*total_size)
            ),
            "Clear permanently",
        ),
    };

    let panel = col()
        .key("confirm-dialog")
        .w(420.0)
        .padding(18.0)
        .gap(12.0)
        .radius(10.0)
        .fill(p.surface_overlay)
        .border(1.0, p.border_strong)
        .child(text(title).font(fs_medium(15.0)).color(p.text))
        .child(text(body).font(fs(12.5)).color(p.text_muted))
        .child(
            row()
                .w_full()
                .justify_end()
                .gap(8.0)
                .child(
                    row()
                        .key("confirm-cancel")
                        .h(30.0)
                        .px(12.0)
                        .center()
                        .radius(6.0)
                        .fill(p.surface_raised)
                        .border(1.0, p.border)
                        .on_press(|s: &mut AppState| s.confirm = None)
                        .child(text("Cancel").font(fs(12.0)).color(p.text)),
                )
                .child(
                    row()
                        .key("confirm-ok")
                        .h(30.0)
                        .px(12.0)
                        .center()
                        .radius(6.0)
                        .fill(p.error)
                        .on_press(|s: &mut AppState| s.execute_confirmed(true))
                        .child(text(ok_label).font(fs_medium(12.0)).color(p.accent_fg)),
                ),
        );

    backdrop(panel, p)
}

pub fn view_overlays(s: &AppState, p: Palette) -> Option<El> {
    if let Some(action) = &s.confirm {
        return Some(confirm_dialog(action, p));
    }
    if s.appearance_open {
        return Some(appearance_dialog(s, p));
    }
    None
}
