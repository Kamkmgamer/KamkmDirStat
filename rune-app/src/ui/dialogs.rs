//! Modal dialogs: Appearance (mode, themes, and the New theme / Import / Export / Edit /
//! Delete panes) and the confirmation dialog for deleting files, themes and history, clearing
//! caches, and ending processes.

use crate::theme::{self, AppearanceMode, Palette};
use crate::ui::state::{AppState, ConfirmAction};
use crate::ui::theme_edit::{ColorField, ThemePane};
use crate::ui::{fs, fs_bold, fs_medium, h_div, icons, reveal};
use rune::{Color, El, FileDialogOptions, LineCap, ScrollSpec, Shape, Tx, canvas, col, el, row, text, text_input};
use rune_kit::{ColorPicker, Hsv, Kit, PaletteFocus, PaletteSeed};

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

#[derive(Clone, Copy, PartialEq)]
enum Btn {
    Normal,
    Primary,
    Ghost,
    GhostDanger,
}

/// A button styled as `.btn` (30pt) or `.btn.sm` (26pt) in style.css.
fn button(key: &str, label: &str, icon: Option<fn(f32, Color) -> El>, kind: Btn, small: bool, enabled: bool, p: Palette) -> El {
    let fg = if !enabled {
        p.text_faint
    } else {
        match kind {
            Btn::Primary => p.accent_fg,
            Btn::GhostDanger => p.error_fg,
            _ => p.text,
        }
    };
    let mut b = row()
        .key(key.to_string())
        .role("button")
        .label(label)
        .focusable(enabled)
        .disabled(!enabled)
        .h(if small { 26.0 } else { 30.0 })
        .px(if small { 9.0 } else { 12.0 })
        .gap(7.0)
        .center()
        .radius(6.0);
    if let Some(ic) = icon {
        b = b.child(ic(15.0, fg));
    }
    b = b.child(
        text(label.to_string())
            .font(if kind == Btn::Primary { fs_bold(if small { 12.0 } else { 12.5 }) } else { fs_medium(if small { 12.0 } else { 12.5 }) })
            .color(fg),
    );
    match kind {
        Btn::Primary if enabled => b.fill(p.accent).hover(p.accent_hover),
        Btn::Normal | Btn::Primary => {
            let b = b.fill(if enabled { p.surface } else { p.surface_raised }).border(1.0, if enabled { p.border_strong } else { p.border });
            if enabled { b.hover(p.hover) } else { b }
        }
        Btn::Ghost => {
            if enabled { b.hover(p.hover) } else { b }
        }
        Btn::GhostDanger => {
            if enabled { b.hover(p.error_surface) } else { b }
        }
    }
}

/// A text field box styled as the inputs in style.css.
fn field_box(input: El, p: Palette) -> El {
    row()
        .h(32.0)
        .px(10.0)
        .center_y()
        .radius(6.0)
        .fill(p.input_bg)
        .border(1.0, p.input)
        .child(input)
}

fn pane(p: Palette) -> El {
    col()
        .w_full()
        .padding(14.0)
        .gap(12.0)
        .radius(9.0)
        .fill(p.surface)
        .border(1.0, p.border)
}

fn pane_msg(text_s: Option<(String, bool)>, p: Palette) -> El {
    match text_s {
        Some((t, err)) => text(t).font(fs(12.0)).color(if err { p.error_fg } else { p.text_muted }).grow(1.0).min_w(0.0).wrap(),
        None => el().grow(1.0),
    }
}

/// Suggested colours for each editor field: the built-in themes' own seeds.
fn suggestions(f: ColorField, themes: &[theme::ThemeDef]) -> Vec<Hsv> {
    themes
        .iter()
        .take(6)
        .map(|t| {
            let (canvas, accent) = theme::seed_hexes(t, f == ColorField::Dark);
            if f == ColorField::Accent { accent } else { canvas }
        })
        .filter_map(|h| Hsv::from_hex(&h))
        .collect()
}

fn theme_editor(s: &AppState, editing: bool, p: Palette) -> El {
    let d = &s.theme_draft;
    let name_input = text_input(&d.name, fs(13.0))
        .key("theme-name")
        .label("Theme name")
        .single_line()
        .w_full()
        .placeholder("My theme", p.text_faint)
        .color(p.text)
        .on_edit(|s: &mut AppState| &mut s.theme_draft.name)
        .on_submit(|s: &mut AppState, tx: &mut Tx| s.save_draft_theme(tx));

    let mut colors = row().w_full().gap(10.0);
    for f in ColorField::ALL {
        let valid = d.hex(f);
        let swatch_col = valid.as_deref().map(theme::hex_color).unwrap_or(p.input_bg);
        let open = d.picker == Some(f);
        let swatch = el()
            .key(format!("swatch-{}", f.key()))
            .role("button")
            .label(format!("Pick the {}", f.label().to_lowercase()))
            .focusable(true)
            .size(32.0, 32.0)
            .padding(3.0)
            .radius(6.0)
            .fill(p.input_bg)
            .border(if open { 2.0 } else { 1.0 }, if open { p.accent_text } else { p.input })
            .on_press_tx(move |s: &mut AppState, tx: &mut Tx| {
                let d = &mut s.theme_draft;
                d.picker = if d.picker == Some(f) { None } else { Some(f) };
                if d.picker.is_some() {
                    tx.scroll_into_view("theme-picker");
                }
            })
            .child(el().w_full().h_full().radius(3.0).fill(swatch_col).border(1.0, with_alpha(p.text, 0.12)));
        let hex_input = text_input(d.field(f), fs(12.0).mono())
            .key(format!("hex-{}", f.key()))
            .label(f.label())
            .single_line()
            .w_full()
            .color(if valid.is_some() { p.text } else { p.error_fg })
            .on_edit(move |s: &mut AppState| s.theme_draft.field_mut(f))
            .on_submit(|s: &mut AppState, tx: &mut Tx| s.save_draft_theme(tx));
        let mut hex_box = field_box(hex_input, p).grow(1.0).min_w(0.0);
        if valid.is_none() {
            hex_box = hex_box.border(1.0, p.error);
        }
        colors = colors.child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(6.0)
                .child(text(f.label()).font(fs(12.0)).color(p.text_muted))
                .child(row().w_full().gap(6.0).center_y().child(swatch).child(hex_box)),
        );
    }

    let mut ed = pane(p)
        .key("theme-editor")
        .child(text(if editing { "Edit theme" } else { "New theme" }).font(fs_bold(13.0)).color(p.text))
        .child(
            col()
                .w_full()
                .gap(6.0)
                .child(text("Name").font(fs(12.0)).color(p.text_muted))
                .child(field_box(name_input, p).w_full()),
        )
        .child(colors);

    if let Some(f) = d.picker {
        let hsv = d.hex(f).and_then(|h| Hsv::from_hex(&h)).unwrap_or_else(|| Hsv::new(220.0, 0.8, 0.9));
        let kit = Kit::from_palette_focus(PaletteSeed { bg: p.surface, fg: p.text, accent: p.accent }, PaletteFocus::Accent);
        let picker = ColorPicker::new(hsv)
            .size(240.0, 120.0)
            .swatches(suggestions(f, &s.themes))
            .on_change(move |s: &mut AppState, hsv: Hsv, _| s.set_draft_color(f, hsv.hex()))
            .on_commit(move |s: &mut AppState, hsv: Hsv, _| s.set_draft_color(f, hsv.hex()))
            .build(&kit);
        ed = ed.child(
            row()
                .key("theme-picker")
                .w_full()
                .padding(12.0)
                .gap(12.0)
                .radius(8.0)
                .fill(p.surface_raised)
                .border(1.0, p.border)
                .child(picker)
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(8.0)
                        .child(text(f.label()).font(fs_bold(12.5)).color(p.text))
                        .child(
                            text(match f {
                                ColorField::Accent => "Buttons, links, selection and charts. It is lightened in dark mode and darkened in light mode only as far as they need to stay readable.",
                                ColorField::Light => "The window background in light mode. Panels, borders and text are derived from it.",
                                ColorField::Dark => "The window background in dark mode. Panels, borders and text are derived from it.",
                            })
                            .font(fs(12.0))
                            .color(p.text_muted)
                            .w_full()
                            .wrap(),
                        )
                        .child(el().grow(1.0))
                        .child(
                            row().w_full().justify_end().child(
                                button("picker-done", "Done", None, Btn::Normal, true, true, p)
                                    .on_press(|s: &mut AppState| s.theme_draft.picker = None),
                            ),
                        ),
                ),
        );
    }

    ed.child(text("Other colours are derived from these. The window previews the theme while you edit it.").font(fs(11.5)).color(p.text_faint).w_full().wrap())
        .child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .child(pane_msg(d.msg.clone().map(|m| (m, true)), p))
                .child(
                    button("theme-cancel", "Cancel", None, Btn::Normal, false, true, p).on_press(|s: &mut AppState| {
                        s.close_theme_panes();
                        s.after_theme_change();
                    }),
                )
                .child(
                    button("theme-save", if editing { "Save changes" } else { "Save theme" }, None, Btn::Primary, false, true, p)
                        .on_press_tx(|s: &mut AppState, tx: &mut Tx| s.save_draft_theme(tx)),
                ),
        )
}

fn theme_file_pane(s: &AppState, export: Option<&str>, p: Palette) -> El {
    let label = export
        .and_then(|id| s.themes.iter().find(|t| t.id == id))
        .map(|t| t.label.clone())
        .unwrap_or_default();
    let mut area = text_input(&s.theme_file_edit, fs(11.5).mono())
        .key("theme-file-text")
        .label(if export.is_some() { "Theme file" } else { "Paste a theme file" })
        .w_full()
        .color(p.text);
    area = if export.is_some() {
        area.read_only(true)
    } else {
        area.placeholder("{\n  \"version\": 1,\n  \"name\": \"My theme\",\n  \"appearance\": \"dark\",\n  \"colors\": { \"canvas\": \"#101014\", \"accent\": \"#8a7fe8\" }\n}", p.text_faint)
            .on_edit(|s: &mut AppState| &mut s.theme_file_edit)
    };
    let text_box = el()
        .w_full()
        .h(150.0)
        .px(10.0)
        .py(8.0)
        .radius(6.0)
        .fill(p.input_bg)
        .border(1.0, p.input)
        .clip_rounded(6.0)
        .child(area.scroll(ScrollSpec::default()).w_full().h_full());

    let msg = s.theme_file_msg.as_ref().map(|m| (m.text.clone(), m.error));
    let mut foot = row().w_full().gap(8.0).center_y().child(pane_msg(msg, p));
    if let Some(id) = export {
        let file_name = format!("{id}.json");
        foot = foot
            .child(
                button("theme-copy", "Copy", Some(icons::copy), Btn::Normal, false, true, p).on_press_tx(|s: &mut AppState, tx: &mut Tx| {
                    tx.copy(s.theme_file_edit.text.clone());
                    s.theme_file_message("Copied to the clipboard.", false);
                }),
            )
            .child(
                button("theme-save-file", "Save file…", Some(icons::download), Btn::Normal, false, true, p).on_press_tx(
                    move |_: &mut AppState, tx: &mut Tx| {
                        let options = FileDialogOptions {
                            title: "Save theme".into(),
                            directory: dirs::download_dir(),
                            file_name: Some(file_name.clone()),
                            ..Default::default()
                        }
                        .filter("Theme file", &["json"]);
                        tx.save_file(options, |s: &mut AppState, result, _| match result {
                            Ok(Some(path)) => s.write_theme_file(&path),
                            Ok(None) => {}
                            Err(e) => s.theme_file_message(e.to_string(), true),
                        });
                    },
                ),
            );
    } else {
        foot = foot.child(
            button("theme-open-file", "Open file…", Some(icons::file_open), Btn::Normal, false, true, p).on_press_tx(
                |_: &mut AppState, tx: &mut Tx| {
                    let options = FileDialogOptions { title: "Import a theme".into(), ..Default::default() }.filter("Theme file", &["json"]);
                    tx.open_file(options, |s: &mut AppState, result, _| match result {
                        Ok(Some(path)) => s.load_theme_file(&path),
                        Ok(None) => {}
                        Err(e) => s.theme_file_message(e.to_string(), true),
                    });
                },
            ),
        );
    }
    foot = foot.child(button("theme-file-close", "Close", None, Btn::Normal, false, true, p).on_press(|s: &mut AppState| s.close_theme_panes()));
    if export.is_none() {
        let can = !s.theme_file_edit.text.trim().is_empty();
        foot = foot.child(button("theme-import-go", "Import", None, Btn::Primary, false, can, p).on_press_tx(move |s: &mut AppState, tx: &mut Tx| {
            if !s.theme_file_edit.text.trim().is_empty() {
                s.import_theme_text(tx);
            }
        }));
    }

    pane(p)
        .key("theme-file")
        .child(
            text(if export.is_some() { format!("Export \u{201c}{label}\u{201d}") } else { "Import a theme".to_string() })
                .font(fs_bold(13.0))
                .color(p.text),
        )
        .child(
            text(if export.is_some() {
                "Copy it or save it as a file to use on another computer or in T3 Code."
            } else {
                "Paste a theme file from this app or T3 Code, or open one."
            })
            .font(fs(11.5))
            .color(p.text_faint),
        )
        .child(text_box)
        .child(foot)
}

fn appearance_dialog(s: &AppState, p: Palette, win_h: f32) -> El {
    let editing = matches!(s.theme_pane, ThemePane::Editor { .. });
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
            .on_press_tx(move |s: &mut AppState, tx: &mut Tx| {
                let set = move |s: &mut AppState| {
                    s.settings.mode = m;
                    s.save_prefs();
                    s.after_theme_change();
                };
                if s.settings.mode == m {
                    set(s);
                } else {
                    reveal::change(s, tx, set);
                }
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
        } else {
            seg = seg.hover(with_alpha(p.hover, 0.6));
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
    let editing_id = match &s.theme_pane {
        ThemePane::Editor { editing } => editing.clone(),
        _ => None,
    };
    for (idx, tdef) in s.themes.iter().enumerate() {
        if idx > 0 && idx % 4 == 0 {
            grid = grid.child(line);
            line = row().w_full().gap(10.0);
        }
        // The card being edited previews the draft, so it changes along with the window.
        let pal = if editing_id.as_deref() == Some(tdef.id.as_str()) {
            theme::resolve_palette(&s.draft_theme(), p.dark)
        } else {
            theme::resolve_palette(tdef, p.dark)
        };
        let active = s.settings.theme == tdef.id;
        let custom = s.is_custom_theme(&tdef.id);
        let tid = tdef.id.clone();
        let mut name_row = row()
            .w_full()
            .px(4.0)
            .h(19.0)
            .gap(6.0)
            .center_y()
            .child(text(tdef.label.clone()).font(fs_medium(12.5)).color(p.text).grow(1.0).min_w(0.0).truncate());
        if custom {
            name_row = name_row.child(text("Custom").font(fs(11.0)).color(p.text_faint));
        }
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
            .hover_border(if active { p.accent_text } else { p.border_strong })
            .on_press_tx(move |s: &mut AppState, tx: &mut Tx| {
                let tid = tid.clone();
                // The active card changes the look only by closing a pane (the editor previews
                // its draft in the window).
                let same = s.settings.theme == tid && s.theme_pane == ThemePane::None;
                let set = move |s: &mut AppState| {
                    s.close_theme_panes();
                    s.settings.theme = tid;
                    s.save_prefs();
                    s.after_theme_change();
                };
                if same {
                    set(s);
                } else {
                    reveal::change(s, tx, set);
                }
            })
            .child(wireframe(&pal, wire_w, 66.0))
            .child(name_row);
        line = line.child(card);
    }
    grid = grid.child(line);

    let close = row()
        .key("appearance-close")
        .role("button")
        .label("Close (Esc)")
        .focusable(true)
        .size(30.0, 30.0)
        .center()
        .radius(6.0)
        .hover(p.hover)
        .on_press(|s: &mut AppState| s.close_appearance())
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

    let current_custom = s.is_custom_theme(&s.settings.theme);
    let mut actions = row()
        .w_full()
        .gap(6.0)
        .center_y()
        .child(button("theme-new", "New theme", Some(icons::plus), Btn::Normal, true, true, p).on_press_tx(|s: &mut AppState, tx: &mut Tx| {
            s.open_theme_editor(false);
            tx.scroll_into_view("theme-editor");
        }))
        .child(button("theme-import", "Import", Some(icons::import), Btn::Normal, true, true, p).on_press_tx(|s: &mut AppState, tx: &mut Tx| {
            s.open_theme_file_pane(false);
            tx.scroll_into_view("theme-file");
        }))
        .child(el().grow(1.0));
    if current_custom {
        actions = actions.child(
            button("theme-edit", "Edit", Some(icons::pen), Btn::Ghost, true, !editing, p).on_press_tx(|s: &mut AppState, tx: &mut Tx| {
                if !matches!(s.theme_pane, ThemePane::Editor { .. }) {
                    s.open_theme_editor(true);
                    tx.scroll_into_view("theme-editor");
                }
            }),
        );
    }
    actions = actions.child(
        button("theme-export", "Export", Some(icons::download), Btn::Ghost, true, !editing, p).on_press_tx(|s: &mut AppState, tx: &mut Tx| {
            if !matches!(s.theme_pane, ThemePane::Editor { .. }) {
                s.open_theme_file_pane(true);
                tx.scroll_into_view("theme-file");
            }
        }),
    );
    if current_custom {
        actions = actions.child(
            button("theme-delete", "Delete", Some(icons::trash_can), Btn::GhostDanger, true, !editing, p).on_press(|s: &mut AppState| {
                if !matches!(s.theme_pane, ThemePane::Editor { .. }) {
                    s.ask_delete_theme();
                }
            }),
        );
    }

    let mut body = col()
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
                .child(text("Theme").font(fs_medium(13.0)).color(p.text).key("appearance-theme-label"))
                .child(grid)
                .child(actions),
        );
    match &s.theme_pane {
        ThemePane::None => {}
        ThemePane::Editor { editing } => body = body.child(theme_editor(s, editing.is_some(), p)),
        ThemePane::Import => body = body.child(theme_file_pane(s, None, p)),
        ThemePane::Export(id) => body = body.child(theme_file_pane(s, Some(id), p)),
    }

    let shadow = Color { r: 0.0, g: 0.0, b: 0.0, a: if p.dark { 0.5 } else { 0.14 } };
    let panel = col()
        .key("appearance-dialog")
        .role("dialog")
        .label("Appearance")
        .w(620.0)
        .radius(12.0)
        .fill(p.surface_overlay)
        .border(1.0, p.border_strong)
        .shadow(18.0, 48.0, shadow)
        .clip_rounded(12.0)
        .on_press(|_: &mut AppState| {})
        .child(head)
        .child(h_div(p.border))
        .child(body.scroll(ScrollSpec::default()).w_full().max_h((win_h - 40.0 - 59.0).max(200.0)));

    backdrop(panel, p)
        .on_press(|s: &mut AppState| s.close_appearance())
        .on_escape(|s: &mut AppState, _| {
            if s.theme_draft.picker.is_some() {
                s.theme_draft.picker = None;
            } else if s.theme_pane != ThemePane::None {
                s.close_theme_panes();
                s.after_theme_change();
            } else {
                s.close_appearance();
            }
        })
}

fn confirm_dialog(action: &ConfirmAction, p: Palette) -> El {
    let (title, body, ok_label) = match action {
        ConfirmAction::EndProcess { pid, name, force } => (
            format!("{} \u{201c}{name}\u{201d}?", if *force { "Force end" } else { "End" }),
            format!("PID {pid} will be {}.", if *force { "terminated immediately" } else { "asked to exit" }),
            if *force { "Force end" } else { "End process" },
        ),
        ConfirmAction::DeleteTheme { label, .. } => (
            format!("Delete the theme \u{201c}{label}\u{201d}?"),
            "It is removed from this computer. Export it first if you want to keep a copy.".to_string(),
            "Delete theme",
        ),
        #[allow(unreachable_patterns)]
        other => other
            .confirm_text()
            .unwrap_or_else(|| ("Are you sure?".to_string(), String::new(), "Confirm")),
    };

    let shield = el()
        .size(34.0, 34.0)
        .center()
        .radius(9.0)
        .fill(p.error_surface)
        .child(icons::shield_alert(19.0, p.error_fg));
    let mut body_col = col()
        .w_full()
        .pt(20.0)
        .px(20.0)
        .pb(18.0)
        .gap(12.0)
        .child(shield)
        .child(text(title).font(fs_medium(16.0)).color(p.text));
    if !body.is_empty() {
        body_col = body_col.child(text(body).font(fs(13.0)).color(p.text_muted).w_full().wrap());
    }
    let shadow = Color { r: 0.0, g: 0.0, b: 0.0, a: if p.dark { 0.5 } else { 0.14 } };
    let panel = col()
        .key("confirm-dialog")
        .role("alertdialog")
        .w(460.0)
        .radius(12.0)
        .fill(p.surface_overlay)
        .border(1.0, p.border_strong)
        .shadow(18.0, 48.0, shadow)
        .clip_rounded(12.0)
        .on_press(|_: &mut AppState| {})
        .child(body_col)
        .child(h_div(p.border))
        .child(
            row()
                .w_full()
                .px(20.0)
                .py(12.0)
                .justify_end()
                .gap(8.0)
                .fill(p.surface)
                .child(button("confirm-cancel", "Cancel", None, Btn::Normal, false, true, p).on_press(|s: &mut AppState| s.confirm = None))
                .child(
                    row()
                        .key("confirm-ok")
                        .role("button")
                        .label(ok_label)
                        .focusable(true)
                        .h(30.0)
                        .px(12.0)
                        .center()
                        .radius(6.0)
                        .fill(p.error)
                        .on_press(|s: &mut AppState| {
                            let d = s.last_system_dark.get();
                            s.execute_confirmed(d)
                        })
                        .child(text(ok_label).font(fs_bold(12.5)).color(Color::WHITE)),
                ),
        );

    backdrop(panel, p)
        .on_press(|s: &mut AppState| s.confirm = None)
        .on_escape(|s: &mut AppState, _| s.confirm = None)
}

pub fn view_overlays(s: &AppState, p: Palette, win_h: f32) -> Option<El> {
    if let Some(action) = &s.confirm {
        return Some(confirm_dialog(action, p));
    }
    if s.appearance_open {
        return Some(appearance_dialog(s, p, win_h));
    }
    crate::ui::storage_dialogs::view(s, p)
}
