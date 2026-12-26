//! Storage workspace, laid out like the original page: a toolbar with the folder path, its
//! totals, search, Clean up and Clear; the folder list (or the Files and Clean up views) in a
//! panel; a splitter; and the cushion treemap in a second panel with folder navigation, the
//! type legend and the Names toggle. Its state and logic live in `storage_state`.

use crate::backend::cleanup::{self, CleanItem, is_abs};
use crate::backend::dirview::Entry;
use crate::backend::open::file_manager_name;
use crate::backend::search::Hit;
use crate::format::{format_bytes, format_count};
use crate::theme::Palette;
use crate::ui::icons;
use crate::ui::menus;
use crate::ui::shortcuts_storage::SEARCH_KEY;
use crate::ui::state::{AppState, MachineTab};
use crate::ui::storage_state::{self as st, FindScope, ItemRef, SortKey, StorageWs, sw, sw_mut};
use crate::ui::treemap::{LeafKind, RenderedTreemap, file_color, rgb_color};
use crate::ui::{drives_bar, drives_state, fs, fs_medium};
use rune::{
    Align, Color, Cursor, El, GrowthSpec, Phase, PointerButton, PointerEvent, PointerPress,
    ScrollSpec, TextStyle, Tx, col, el, row, text, text_input,
};
use std::borrow::Cow;
use std::hash::{Hash, Hasher};

pub(super) mod duplicates;
pub(super) mod tools;
pub(super) mod insights;
mod snapshots;

pub(crate) const ROW_H: f32 = 32.0;
pub(crate) const C_SIZE: f32 = 104.0;
const C_SHARE: f32 = 180.0;
const C_FILES: f32 = 96.0;
pub(crate) const C_WHERE: f32 = 300.0;
pub(crate) const C_ACT: f32 = 30.0;
const TOOLBAR_H: f32 = 74.0;
const SPLITTER_H: f32 = 10.0;

const fn fs_semi(size: f32) -> TextStyle {
    TextStyle::new(size, 600.0)
}

/// A share of a total with one decimal, as the Go page's `pct`.
fn pct(a: u64, b: u64) -> String {
    if b == 0 { "0.0%".into() } else { format!("{:.1}%", 100.0 * a as f64 / b as f64) }
}

/// A bottom border line inside a row-based table.
pub(crate) fn rule(p: Palette) -> El {
    el().w_full().h(1.0).fill(p.border)
}

/// A square icon button: `.icon-btn` (30 px) or `.icon-btn.sm` (24 px).
pub(crate) fn icon_btn(key: &str, label: &str, icon: El, size: f32, enabled: bool, p: Palette) -> El {
    let b = row()
        .key(key.to_string())
        .role("button")
        .label(label)
        .help(label)
        .focusable(enabled)
        .disabled(!enabled)
        .size(size, size)
        .center()
        .radius(6.0)
        .child(icon);
    if enabled { b.hover(p.hover) } else { b.layer_opacity(0.35) }
}

/// `.btn.sm`: a bordered 26 px button with an optional icon.
pub(crate) fn btn_sm(key: &str, icon: Option<El>, label: &str, active: bool, p: Palette) -> El {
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
        .fill(if active { p.hover } else { p.surface })
        .border(1.0, p.border_strong)
        .hover(p.hover);
    if let Some(i) = icon {
        b = b.child(i);
    }
    b.child(text(label).font(fs_medium(12.0)).color(p.text))
}

/// `.pills button`: a rounded filter chip.
fn pill(key: &str, label: &str, active: bool, p: Palette) -> El {
    row()
        .key(key.to_string())
        .role("button")
        .label(label)
        .checked(active)
        .h(24.0)
        .px(10.0)
        .center_y()
        .radius(12.0)
        .fill(if active { p.accent_surface } else { p.surface })
        .border(1.0, if active { p.accent_text } else { p.border })
        .hover(p.hover)
        .child(text(label).font(fs_medium(12.0)).color(if active { p.accent_text } else { p.text_muted }))
}

/// One button of a `.segmented` group.
fn seg_btn(key: &str, label: &str, on: bool, p: Palette) -> El {
    let mut b = row()
        .key(key.to_string())
        .role("button")
        .label(label)
        .checked(on)
        .h(22.0)
        .px(9.0)
        .center_y()
        .radius(4.0)
        .child(text(label.to_string()).font(fs_medium(12.0)).color(if on { p.text } else { p.text_muted }));
    if on {
        b = b.fill(p.surface_overlay).border(1.0, p.border_strong);
    } else {
        b = b.hover(p.hover);
    }
    b
}

/// `.segmented`: a small group of mutually exclusive choices.
fn segmented(p: Palette) -> El {
    row().gap(2.0).padding(2.0).radius(7.0).fill(p.surface_raised).border(1.0, p.border)
}

fn kbd(label: &str, p: Palette) -> El {
    row()
        .h(17.0)
        .px(4.0)
        .center()
        .radius(3.0)
        .fill(p.surface)
        .border(1.0, p.border_strong)
        .child(text(label).font(fs(10.5)).color(p.text_muted))
}

/// A link-styled text button.
fn link(key: &str, label: &str, enabled: bool, p: Palette) -> El {
    text(label.to_string())
        .key(key.to_string())
        .role("button")
        .label(label)
        .font(fs(12.0))
        .color(if enabled { p.accent_text } else { p.text_faint })
}

/// A file's colour swatch or a folder icon.
pub(crate) fn item_icon(dir: bool, name: &str, tm: Option<&RenderedTreemap>, p: Palette) -> El {
    if dir {
        icons::folder(16.0, p.text_faint)
    } else {
        el().size(16.0, 16.0).center().child(el().size(9.0, 9.0).radius(2.0).fill(file_color(tm, name)))
    }
}

/// A row is drawn selected, flashed ("Show in its folder") or plain.
pub(crate) fn row_fill(selected: bool, flash: bool, p: Palette) -> Color {
    if flash {
        p.accent_surface
    } else if selected {
        p.accent.mix(p.surface, 0.88)
    } else {
        Color::TRANSPARENT
    }
}

// -----------------------------------------------------------------------------------------
// Toolbar

fn toolbar(s: &AppState, p: Palette, width: f32) -> El {
    let ws = s.active_ws();
    let stw = &ws.storage;
    let local = s.machine_tab == MachineTab::Local;
    let title_font = fs_semi(16.0);

    let mut crumbs = row().gap(1.0).center_y().min_h(26.0).min_w(0.0).shrink();
    let mut at_root = true;
    if let Some(v) = &stw.view {
        at_root = v.trail.len() <= 1;
        let n = v.trail.len();
        for (i, c) in v.trail.iter().enumerate() {
            let last = i + 1 == n;
            if i > 0 {
                crumbs = crumbs.child(el().px(1.0).child(icons::chev_right(12.0, p.text_faint)));
            }
            let mut part = row().gap(6.0).px(5.0).py(2.0).center_y().radius(4.0).min_w(0.0);
            if i == 0 {
                let ic = if stw.meta.archive_path.is_some() {
                    icons::archive(16.0, p.accent_text)
                } else if local {
                    icons::drive(16.0, p.text_faint)
                } else {
                    icons::server(16.0, p.text_faint)
                };
                part = part.child(ic);
            }
            part = part.child(text(c.name.clone()).font(title_font).color(if last { p.text } else { p.text_muted }).truncate());
            if !last {
                let cid = c.id;
                part = part
                    .key(format!("crumb-{cid}"))
                    .role("button")
                    .label(format!("Open {}", c.name))
                    .hover(p.hover)
                    .on_press(move |s: &mut AppState| st::go(s, cid));
            }
            crumbs = crumbs.child(part);
        }
    } else {
        let heading = match &stw.placeholder {
            _ if ws.scanning => "Scanning…",
            Some(_) => "No results",
            None => "No scan yet",
        };
        crumbs = crumbs.child(el().px(5.0).child(text(heading).font(title_font).color(p.text)));
    }

    let mut sub = row().gap(14.0).center_y().pl(5.0).mt(2.0).min_h(16.0);
    if let Some(v) = &stw.view {
        let stat = |b: String, rest: &str| {
            row()
                .gap(4.0)
                .center_y()
                .child(text(b).font(fs_semi(12.0)).color(p.text))
                .child(text(rest.to_string()).font(fs(12.0)).color(p.text_muted))
        };
        sub = sub
            .child(stat(format_bytes(v.size.max(0) as u64), "total"))
            .child(stat(format_count(v.items), "items"))
            .child(stat(format_count(v.files as usize), "files"));
        if v.incomplete {
            sub = sub.child(text("Incomplete").font(fs(12.0)).color(p.warning_fg));
        }
    } else if stw.placeholder.is_none() && !ws.scanning {
        if let Some(line) = crate::ui::server_view::monitoring_line(s) {
            sub = sub.child(text(line).font(fs(12.0)).color(p.text_muted).truncate());
        }
    }

    let mut right = row().gap(8.0).center_y();
    if st::find_available(s) {
        let ph = if stw.ready() { "Search files and folders" } else { "Search every drive" };
        let focused_border = if stw.files_mode { p.accent_text } else { p.input };
        let field = row()
            .key("search-box")
            .w((width - 185.0).clamp(140.0, if insights::available(s) { 275.0 } else { 340.0 }))
            .h(30.0)
            .pl(9.0)
            .pr(8.0)
            .gap(7.0)
            .center_y()
            .radius(6.0)
            .fill(p.input_bg)
            .border(1.0, focused_border)
            .cursor(Cursor::Text)
            .child(icons::search(15.0, p.text_faint))
            .child(
                text_input(&s.search_edit, fs(13.0))
                    .key(SEARCH_KEY)
                    .label(if stw.ready() { "Search files and folders in this scan" } else { "Search files and folders on every drive" })
                    .single_line()
                    .grow(1.0)
                    .min_w(0.0)
                    .placeholder(ph, p.text_faint)
                    .color(p.text)
                    .on_edit(|s: &mut AppState| &mut s.search_edit)
                    .on_focus_change(|s: &mut AppState, focused, _| {
                        if focused {
                            st::enter_files(s);
                        }
                    }),
            )
            .child(kbd(if cfg!(target_os = "macos") { "⌘F" } else { "Ctrl F" }, p));
        right = right.child(field);
    }
    if s.machine_tab == MachineTab::Local {
        right = right.child(
            btn_sm("storage-tools", None, "Tools", false, p)
                .help("Advanced search, reports, scheduled scans and alerts")
                .on_press(tools::open),
        );
    }
    if stw.ready() {
        // Up is hidden at the top folder, but stays in the tree (at zero width) so it is
        // pressable the moment a folder is opened.
        let up = icon_btn("btn-up", "Up one folder (Backspace)", icons::up(16.0, p.text_muted), 30.0, true, p);
        right = right.child(if at_root {
            up.w(0.0).ml(-8.0).clip_rounded(0.0).layer_opacity(0.0)
        } else {
            up.on_press(st::go_up)
        });
        if let Some(arch) = stw.meta.archive_path.clone() {
            right = right.child(
                btn_sm(
                    "btn-open-archive-explorer",
                    Some(icons::archive(15.0, p.accent_text)),
                    "Browse archive",
                    false,
                    p,
                )
                .on_press(move |s: &mut AppState| {
                    crate::ui::explorer::open_archive(s, arch.clone());
                }),
            );
        }
        if st::clean_available(s) {
            right = right.child(
                btn_sm("btn-cleanup", Some(icons::broom(15.0, p.text)), "Clean up", stw.clean_on(), p).on_press(|s: &mut AppState| {
                    if sw(s).clean_on() {
                        st::clean_exit(s);
                    } else {
                        st::clean_enter(s);
                    }
                }),
            );
        }
        if insights::available(s) {
            let preparing = stw.insights.preparing.is_some();
            let button = btn_sm("btn-storage-insights", None, if preparing { "Insights…" } else { "Insights" }, stw.insights.open, p);
            right = right.child(if preparing {
                button.disabled(true).help("Preparing scan history and duplicate candidates")
            } else { button.on_press(insights::toggle) });
        }
        // A server scan still running shows its partial results but cannot be cleared.
        if !stw.partial {
            right = right.child(
                icon_btn("btn-clear-scan", "Clear results: close these results and free their memory", icons::x(16.0, p.text_muted), 30.0, true, p)
                    .on_press(st::clear_results),
            );
        }
    }

    let stacked = width < 820.0;
    let layout = if stacked { col() } else { row().center_y() };
    let title = col().min_w(0.0).child(crumbs).child(sub);
    layout
        .w_full()
        .pt(14.0)
        .pb(12.0)
        .gap(8.0)
        .child(if stacked { title.w_full() } else { title.grow(1.0) })
        .child(right)
}

/// `.files-bar`: the strip at the top of the list panel in the Files and Clean up views.
fn files_bar(p: Palette) -> El {
    row().w_full().px(10.0).py(8.0).gap(10.0).center_y().fill(p.surface_raised)
}

fn close_btn(key: &str, p: Palette) -> El {
    icon_btn(key, "Back to folders (Esc)", icons::x(16.0, p.text_muted), 24.0, true, p)
}

/// A table heading cell; `sorted` draws the arrow (true: descending).
fn th(key: &str, label: &str, w: Option<f32>, sorted: Option<bool>, p: Palette) -> El {
    let t = text(match sorted {
        Some(true) => format!("{label} ▼"),
        Some(false) => format!("{label} ▲"),
        None => label.to_string(),
    })
    .font(fs_medium(12.0))
    .color(if sorted.is_some() { p.text } else { p.text_muted });
    let cell = row().key(key.to_string()).center_y().h_full();
    match w {
        Some(w) => cell.w(w).justify_end().child(t),
        None => cell.grow(1.0).min_w(0.0).child(t),
    }
}

fn table_head(p: Palette) -> El {
    row().w_full().h(ROW_H).px(12.0).gap(24.0).center_y().fill(p.surface_raised)
}

fn more_row(label: String, size: Option<u64>, share: Option<String>, p: Palette) -> El {
    let italic = TextStyle::new(13.0, 400.0).italic();
    let mut r = row()
        .w_full()
        .h(ROW_H)
        .px(12.0)
        .gap(24.0)
        .center_y()
        .child(text(label).font(italic).color(p.text_muted).grow(1.0).min_w(0.0).truncate());
    if let Some(sz) = size {
        r = r.child(text(format_bytes(sz)).font(fs(13.0)).color(p.text_muted).w(C_SIZE - 24.0).align(Align::End));
        r = r.child(text(share.unwrap_or_default()).font(fs(13.0)).color(p.text_muted).w(C_SHARE - 24.0).align(Align::End));
        r = r.child(el().w(C_FILES - 24.0));
    }
    r
}

// -----------------------------------------------------------------------------------------
// The folder list

fn folder_listing(s: &AppState, p: Palette) -> El {
    let stw = sw(s);
    let Some(v) = &stw.view else { return el() };
    let (key, desc) = (stw.sort_key, stw.sort_desc);
    let arrow = |k: SortKey| (key == k).then_some(desc);
    let head = table_head(p)
        .child(th("th-name", "Name", None, arrow(SortKey::Name), p).on_press(|s: &mut AppState| st::sort_by(s, SortKey::Name)))
        .child(th("th-size", "Size", Some(C_SIZE - 24.0), arrow(SortKey::Size), p).on_press(|s: &mut AppState| st::sort_by(s, SortKey::Size)))
        .child(th("th-share", "Share", Some(C_SHARE - 24.0), None, p).on_press(|s: &mut AppState| st::sort_by(s, SortKey::Size)))
        .child(th("th-files", "Files", Some(C_FILES - 24.0), arrow(SortKey::Files), p).on_press(|s: &mut AppState| st::sort_by(s, SortKey::Files)));

    let total = v.size.max(0) as u64;
    let count = if stw.sorted_order.len() == v.entries.len() {
        stw.sorted_order.len()
    } else {
        v.entries.len()
    };
    let mut ver_hash = std::collections::hash_map::DefaultHasher::new();
    (
        s.machine_tab as u8,
        stw.view_id,
        stw.sorted_rev,
        stw.sort_key as u8,
        stw.sort_desc,
        stw.selected.as_deref(),
        stw.flash.as_deref(),
        stw.treemap.as_ref().map(|t| t.dark),
        p.cache_key(),
    )
        .hash(&mut ver_hash);
    let version = ver_hash.finish();

    let mut rows = col().w_full();
    if count > 0 {
        rows = rows.child(
            col()
                .w_full()
                .growth(GrowthSpec::default())
                .virtual_rows_version(version)
                .virtual_overscan(0.5, 0.2)
                .virtual_rows(
                    count,
                    ROW_H,
                    |s: &AppState, i| {
                        let stw = sw(s);
                        let Some(v) = &stw.view else {
                            return Cow::Borrowed("");
                        };
                        let idx = stw.sorted_order.get(i).copied().unwrap_or(i);
                        match v.entries.get(idx) {
                            Some(e) => Cow::Owned(st::row_key(&e.name)),
                            None => Cow::Borrowed(""),
                        }
                    },
                    move |s: &AppState, i| {
                        let stw = sw(s);
                        let Some(v) = &stw.view else { return el() };
                        let idx = stw.sorted_order.get(i).copied().unwrap_or(i);
                        let Some(entry) = v.entries.get(idx) else { return el() };
                        let p = s.current_palette();
                        let total = v.size.max(0) as u64;
                        col()
                            .w_full()
                            .h(ROW_H)
                            .child(entry_row(stw, entry, total, stw.treemap.as_ref(), p))
                            .child(rule(p))
                    },
                ),
        );
    }
    if v.more_count > 0 {
        rows = rows.child(more_row(
            format!("{} more smaller items", format_count(v.more_count)),
            Some(v.more_size.max(0) as u64),
            Some(pct(v.more_size.max(0) as u64, total)),
            p,
        ));
    }
    if v.entries.is_empty() {
        rows = rows.child(more_row("This folder is empty.".into(), None, None, p));
    }

    col()
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(head)
        .child(rule(p))
        .child(rows.key("folder-rows").scroll(ScrollSpec::default()).grow(1.0).min_h(0.0))
}

fn entry_row(stw: &StorageWs, entry: &Entry, total: u64, tm: Option<&RenderedTreemap>, p: Palette) -> El {
    let size = entry.size.max(0) as u64;
    let frac = if total > 0 { (size as f32 / total as f32).clamp(0.0, 1.0) } else { 0.0 };
    let item = stw.entry_ref(entry);
    let (dir, id) = (entry.directory, entry.id);
    let name = entry.name.clone();
    let selected = stw.selected.as_deref() == Some(entry.name.as_str());
    let flash = stw.flash.as_deref() == Some(entry.name.as_str());

    // The share bar takes the file type's map colour, as the Go page does.
    let bar_col = if dir { p.accent_text } else { file_color(tm, &entry.name) };
    let share = row()
        .w(C_SHARE - 24.0)
        .gap(10.0)
        .center_y()
        .child(text(pct(size, total)).font(fs(13.0)).color(p.text_muted).grow(1.0).align(Align::End))
        .child(
            row()
                .w(84.0)
                .h(4.0)
                .radius(2.0)
                .fill(p.border)
                .clip_rounded(2.0)
                .child(el().w((frac * 84.0).max(if size > 0 { 2.0 } else { 0.0 })).h_full().radius(2.0).fill(bar_col)),
        );
    let mut name_cell = row()
        .grow(1.0)
        .min_w(0.0)
        .gap(9.0)
        .center_y()
        .child(item_icon(dir, &entry.name, tm, p))
        .child(text(entry.name.clone()).font(fs(13.0)).color(p.text).shrink().truncate());
    if entry.incomplete {
        name_cell = name_cell.child(text("Incomplete").font(fs(12.0)).color(p.warning_fg));
    }

    let hover_name = (dir, name.clone());
    let menu_item = item.clone();
    let open_item = item.clone();
    row()
        .role("row")
        .label(entry.name.clone())
        .w_full()
        .h(ROW_H - 1.0)
        .px(12.0)
        .gap(24.0)
        .center_y()
        .fill(row_fill(selected, flash, p))
        .hover(p.hover)
        .on_press(move |s: &mut AppState| {
            if st::take_swallow(s) {
                return;
            }
            let w = sw_mut(s);
            w.selected = Some(name.clone());
            w.flash = None;
            if dir {
                st::go(s, id);
            }
        })
        .on_double_press(move |s: &mut AppState| {
            if !open_item.dir {
                st::open_item(s, &open_item, crate::backend::open::OpenAction::Open, false);
            }
        })
        .on_secondary_press(move |s: &mut AppState, at: PointerPress, tx: &mut Tx| {
            if st::take_swallow(s) {
                return;
            }
            sw_mut(s).selected = Some(menu_item.name.clone());
            menus::show_item_menu(s, menu_item.clone(), at, tx);
        })
        .on_hover_change(move |s: &mut AppState, inside, _| {
            let w = sw_mut(s);
            if inside {
                w.row_hover = Some(hover_name.clone());
            } else if w.row_hover.as_ref() == Some(&hover_name) {
                w.row_hover = None;
            }
        })
        .child(name_cell)
        .child(text(format_bytes(size)).font(fs(13.0)).color(p.text).w(C_SIZE - 24.0).align(Align::End))
        .child(share)
        .child(
            text(if dir { format_count(entry.files as usize) } else { String::new() })
                .font(fs(13.0))
                .color(p.text_muted)
                .w(C_FILES - 24.0)
                .align(Align::End),
        )
}

// -----------------------------------------------------------------------------------------
// The Files view (search)

/// A name with its matched characters marked, from code point positions.
pub(crate) fn marked_name(name: &str, matched: &[usize], p: Palette) -> El {
    let mut out = row().min_w(0.0).shrink().center_y().clip_rounded(0.0);
    if matched.is_empty() {
        return out.child(text(name.to_string()).font(fs(13.0)).color(p.text).truncate());
    }
    let mut run = String::new();
    let mut on = false;
    let flush = |out: El, run: &mut String, on: bool| -> El {
        if run.is_empty() {
            return out;
        }
        let t = std::mem::take(run);
        if on {
            out.child(el().radius(2.0).fill(p.accent_surface).child(text(t).font(fs_semi(13.0)).color(p.accent_text)))
        } else {
            out.child(text(t).font(fs(13.0)).color(p.text))
        }
    };
    for (i, c) in name.chars().enumerate() {
        let m = matched.contains(&i);
        if m != on {
            out = flush(out, &mut run, on);
            on = m;
        }
        run.push(c);
    }
    flush(out, &mut run, on)
}

fn ext_button_label(exts: &[String]) -> String {
    match exts {
        [] => "Any extension".into(),
        [one] => format!(".{one}"),
        [first, rest @ ..] => format!(".{first} +{}", rest.len()),
    }
}

fn ext_list(stw: &StorageWs, p: Palette) -> El {
    let mut list = col().w_full();
    let any = stw.exts.is_empty();
    list = list.child(
        row()
            .key("ext-any")
            .role("menuitemcheckbox")
            .checked(any)
            .w_full()
            .h(28.0)
            .px(12.0)
            .gap(9.0)
            .center_y()
            .hover(p.hover)
            .on_press(st::clear_exts)
            .child(check_box(any, p))
            .child(text("Any extension").font(fs(12.5)).color(p.text)),
    );
    for t in stw.types.iter().filter(|t| !t.ext.is_empty()).take(st::EXT_CHOICES) {
        let on = stw.exts.contains(&t.ext);
        let ext = t.ext.clone();
        list = list.child(
            row()
                .key(format!("ext-{}", t.ext))
                .role("menuitemcheckbox")
                .checked(on)
                .w_full()
                .h(28.0)
                .px(12.0)
                .gap(9.0)
                .center_y()
                .hover(p.hover)
                .on_press(move |s: &mut AppState| st::toggle_ext(s, &ext))
                .child(check_box(on, p))
                .child(text(format!(".{}", t.ext)).font(fs_medium(12.5)).color(p.text).w(110.0).truncate())
                .child(text(format_bytes(t.size.max(0) as u64)).font(fs(12.0)).color(p.text_muted).w(90.0).align(Align::End))
                .child(
                    text(format!("{} {}", format_count(t.files as usize), if t.files == 1 { "file" } else { "files" }))
                        .font(fs(12.0))
                        .color(p.text_muted)
                        .grow(1.0)
                        .align(Align::End),
                ),
        );
    }
    col()
        .key("ext-list")
        .w_full()
        .fill(p.surface)
        .child(list.scroll(ScrollSpec::default()).max_h(150.0))
        .child(rule(p))
}

fn check_box(on: bool, p: Palette) -> El {
    let mut c = el()
        .size(16.0, 16.0)
        .radius(4.0)
        .center()
        .fill(if on { p.accent } else { p.input_bg })
        .border(1.0, if on { p.accent } else { p.border_strong });
    if on {
        c = c.child(icons::check(12.0, p.accent_fg));
    }
    c
}

/// A checkbox that is partly on: a short bar in place of the tick.
fn check_box_mixed(p: Palette) -> El {
    el()
        .size(16.0, 16.0)
        .radius(4.0)
        .center()
        .fill(p.accent)
        .border(1.0, p.accent)
        .child(el().size(8.0, 2.0).radius(1.0).fill(p.accent_fg))
}

fn search_panel(s: &AppState, p: Palette) -> El {
    let stw = sw(s);
    let text_now = s.search_edit.text.trim().to_string();
    // The filters wrap onto a second line when they don't fit, as the page's `.files-bar`.
    let mut bar = files_bar(p).flex_wrap();
    if stw.ready() && st::drives_search_available() {
        let scope = stw.scope;
        bar = bar.child(
            segmented(p)
                .child(seg_btn("scope-scan", "This scan", scope == FindScope::Scan, p).on_press(|s: &mut AppState| drives_state::set_scope(s, FindScope::Scan)))
                .child(seg_btn("scope-drives", "All drives", scope == FindScope::Drives, p).on_press(|s: &mut AppState| drives_state::set_scope(s, FindScope::Drives))),
        );
    }
    let mut pills = row().gap(4.0).center_y();
    for (label, kind) in st::kind_filters() {
        let on = stw.kind == *kind && stw.exts.is_empty();
        pills = pills.child(pill(&format!("kind-{label}"), label, on, p).on_press(move |s: &mut AppState| st::set_kind(s, kind)));
    }
    bar = bar.child(pills);
    if s.machine_tab == MachineTab::Local && !stw.meta.demo && stw.insights.current.is_some() {
        bar = bar.child(btn_sm("search-advanced", None, "Advanced", false, p).on_press(tools::from_search));
    }
    bar = bar.child(
        row()
            .key("ext-filter")
            .role("button")
            .label("File extension")
            .checked(stw.ext_open)
            .h(26.0)
            .px(9.0)
            .gap(6.0)
            .center_y()
            .radius(6.0)
            .fill(p.surface)
            .border(1.0, if stw.exts.is_empty() { p.border_strong } else { p.accent_text })
            .hover(p.hover)
            .on_press(|s: &mut AppState| {
                let w = sw_mut(s);
                w.ext_open = !w.ext_open;
            })
            .child(text(ext_button_label(&stw.exts)).font(fs_medium(12.0)).color(if stw.exts.is_empty() { p.text } else { p.accent_text }))
            .child(icons::chev_right(12.0, p.text_faint)),
    );
    if !text_now.is_empty() {
        let best = stw.find_sort.is_empty();
        bar = bar.child(
            segmented(p)
                .child(seg_btn("sort-best", "Best match", best, p).on_press(|s: &mut AppState| st::set_find_sort(s, "")))
                .child(seg_btn("sort-size", "Largest", !best, p).on_press(|s: &mut AppState| st::set_find_sort(s, "size"))),
        );
    }
    // The count of what was found, as the Go page's `#found`.
    let found: El = if let Some(e) = &stw.search_error {
        text(e.clone()).font(fs(12.0)).color(p.error_fg).truncate()
    } else if stw.searching {
        text("Searching…").font(fs(12.0)).color(p.text_muted)
    } else if let Some(r) = &stw.search {
        let what = if stw.kind == "folders" { "folders" } else { "files" };
        let noun = if r.text.is_empty() { what } else if r.result.total == 1 { "match" } else { "matches" };
        let mut f = row().gap(4.0).center_y();
        if r.result.files && r.text.is_empty() {
            f = f.child(text("Largest files ·").font(fs(12.0)).color(p.text_muted));
        }
        f.key("found")
            .label(format!("Searched in {} ms", r.ms.round()))
            .child(text(format_count(r.result.total)).font(fs_semi(12.0)).color(p.text))
            .child(text(format!("{noun} ·")).font(fs(12.0)).color(p.text_muted))
            .child(text(format_bytes(r.result.total_size.max(0) as u64)).font(fs_semi(12.0)).color(p.text))
    } else {
        el()
    };
    // The count and Close keep to the right, also when the filters wrap.
    bar = bar.child(
        row()
            .grow(1.0)
            .justify_end()
            .gap(10.0)
            .center_y()
            .child(found)
            .child(close_btn("btn-search-close", p).on_press(st::exit_files)),
    );

    let has_text = !text_now.is_empty();
    let sort_mark = |sort: &str| -> Option<bool> {
        let current = if has_text { stw.find_sort } else { "size" };
        (current == sort).then_some(true)
    };
    let head = table_head(p)
        .gap(12.0)
        .child(th("th-hit-name", "Name", None, if has_text { sort_mark("") } else { None }, p).on_press(|s: &mut AppState| st::set_find_sort(s, "")))
        .child(th("th-hit-where", "Folder", Some(C_WHERE), None, p))
        .child(th("th-hit-size", "Size", Some(C_SIZE), sort_mark("size"), p).on_press(|s: &mut AppState| st::set_find_sort(s, "size")))
        .child(el().w(C_ACT));

    let mut list = col().w_full();
    if let Some(r) = &stw.search {
        let shown = r.result.hits.len();
        if shown > 0 {
            let mut ver_hash = std::collections::hash_map::DefaultHasher::new();
            (
                s.machine_tab as u8,
                r.scope == FindScope::Drives,
                r.result.total,
                r.result.total_size,
                shown,
                r.text.as_str(),
                r.result.hits.first().map(|h| (h.name.as_str(), h.size, h.parent)),
                stw.search_selected,
                stw.treemap.as_ref().map(|t| t.dark),
                p.cache_key(),
            )
                .hash(&mut ver_hash);
            let version = ver_hash.finish();
            list = list.child(
                col()
                    .w_full()
                    .growth(GrowthSpec::default())
                    .virtual_rows_version(version)
                    .virtual_overscan(0.5, 0.2)
                    .virtual_rows(
                        shown,
                        ROW_H,
                        |_: &AppState, i| Cow::Owned(st::hit_key(i)),
                        |s: &AppState, i| {
                            let stw = sw(s);
                            let Some(r) = &stw.search else { return el() };
                            let Some(h) = r.result.hits.get(i) else { return el() };
                            let p = s.current_palette();
                            let row = if r.scope == FindScope::Drives {
                                drives_bar::hit_row(stw, i, h, p)
                            } else {
                                hit_row(stw, i, h, stw.treemap.as_ref(), p)
                            };
                            col().w_full().h(ROW_H).child(row).child(rule(p))
                        },
                    ),
            );
        }
        if r.result.total > shown {
            list = list.child(more_row(
                format!("{} more not shown. Type more of the name to narrow the list.", format_count(r.result.total - shown)),
                None,
                None,
                p,
            ));
        }
        if r.result.hits.is_empty() {
            let msg = if r.scope == FindScope::Drives && s.drives_ui.busy {
                "Nothing found yet. The drives are still being indexed."
            } else if !r.text.is_empty() {
                "Nothing matches. Check the spelling, or choose All above."
            } else {
                "No files of this type."
            };
            list = list.child(more_row(msg.into(), None, None, p));
        }
    } else if let Some(e) = &stw.search_error {
        list = list.child(more_row(e.clone(), None, None, p));
    }

    let mut c = col().w_full().h_full().min_h(0.0).child(bar).child(rule(p));
    if let Some(drive_bar) = drives_bar::view(s, p) {
        c = c.child(drive_bar).child(rule(p));
    }
    if stw.ext_open {
        c = c.child(ext_list(stw, p));
    }
    c.child(head).child(rule(p)).child(list.key("hit-rows").scroll(ScrollSpec::default()).grow(1.0).min_h(0.0))
}

fn hit_row(stw: &StorageWs, i: usize, h: &Hit, tm: Option<&RenderedTreemap>, p: Palette) -> El {
    let item = ItemRef { parent: h.parent, name: h.name.clone(), dir: h.dir, id: h.id, size: h.size.max(0) as u64, nav: true };
    let selected = stw.search_selected == Some(i);
    let (open_t, menu_t, show_t) = (item.clone(), item.clone(), item.clone());
    let hover_key = (h.dir, h.name.clone(), h.parent);
    let show = icon_btn(&format!("hit-show-{i}"), &format!("Show in its folder: {}", h.name), icons::up(15.0, p.text_muted), 24.0, true, p)
        .on_press_tx(move |s: &mut AppState, tx: &mut Tx| {
            st::show_in_folder(s, &show_t);
            st::flush_scroll(s, tx);
        });
    row()
        .role("row")
        .label(h.name.clone())
        .w_full()
        .h(ROW_H - 1.0)
        .px(12.0)
        .gap(12.0)
        .center_y()
        .fill(row_fill(selected, false, p))
        .hover(p.hover)
        .on_press(move |s: &mut AppState| {
            sw_mut(s).search_selected = Some(i);
        })
        .on_double_press(move |s: &mut AppState| st::open_hit(s, &open_t))
        .on_secondary_press(move |s: &mut AppState, at: PointerPress, tx: &mut Tx| {
            if st::take_swallow(s) {
                return;
            }
            sw_mut(s).search_selected = Some(i);
            menus::show_item_menu(s, menu_t.clone(), at, tx);
        })
        .on_hover_change(move |s: &mut AppState, inside, _| {
            // Outline the result on the map when it is in the folder shown.
            let w = sw_mut(s);
            let here = w.view.as_ref().map(|v| v.id);
            let (dir, name, parent) = hover_key.clone();
            if inside && here == Some(parent) {
                w.row_hover = Some((dir, name));
            } else if !inside {
                w.row_hover = None;
            }
        })
        .child(
            row()
                .grow(1.0)
                .min_w(0.0)
                .gap(9.0)
                .center_y()
                .child(item_icon(h.dir, &h.name, tm, p))
                .child(marked_name(&h.name, &h.matched, p)),
        )
        .child(text(h.path.clone()).font(fs(12.0)).color(p.text_muted).w(C_WHERE).truncate_head())
        .child(text(format_bytes(h.size.max(0) as u64)).font(fs(13.0)).color(p.text).w(C_SIZE).align(Align::End))
        .child(row().w(C_ACT).justify_end().child(show))
}

// -----------------------------------------------------------------------------------------
// Clean up

fn clean_panel(s: &AppState, p: Palette) -> El {
    let Some(c) = &sw(s).clean else { return el() };
    let busy = c.busy();
    let items: &[CleanItem] = c.report.as_ref().map_or(&[], |r| r.items.as_slice());
    let (n_chosen, chosen): (usize, u64) = items.iter().filter(|i| i.selected).fold((0, 0), |(n, s), i| (n + 1, s + i.chosen().1));
    let all: u64 = items.iter().map(|i| i.size).sum();

    let chosen_text: El = if n_chosen > 0 {
        row()
            .gap(4.0)
            .center_y()
            .child(text(format_bytes(chosen)).font(fs_semi(12.0)).color(p.text))
            .child(text(format!("chosen of {}", format_bytes(all))).font(fs(12.0)).color(p.text_muted))
    } else if c.report.is_some() && all > 0 {
        text(format!("{} can be cleared", format_bytes(all))).font(fs(12.0)).color(p.text_muted)
    } else {
        el()
    };
    let go_on = n_chosen > 0 && !busy;
    let mut bar = files_bar(p)
        .child(
            row()
                .gap(7.0)
                .center_y()
                .child(icons::broom(16.0, p.text_faint))
                .child(text("Can be cleared").font(fs_semi(13.0)).color(p.text)),
        )
        .child(
            row()
                .gap(10.0)
                .center_y()
                .child(link("clean-all", "Recommended", !busy, p).on_press(st::clean_recommended))
                .child(link("clean-none", "None", !busy, p).on_press(st::clean_none)),
        )
        .child(el().grow(1.0))
        .child(chosen_text);
    if busy {
        bar = bar.child(btn_sm("btn-clean-stop", None, "Stop", false, p).on_press(st::clean_stop));
    }
    bar = bar
        .child(
            row()
                .key("btn-clean-go")
                .role("button")
                .label("Clear")
                .disabled(!go_on)
                .h(26.0)
                .px(9.0)
                .gap(6.0)
                .center_y()
                .radius(6.0)
                .fill(if go_on { p.error } else { p.surface })
                .border(1.0, if go_on { Color::TRANSPARENT } else { p.border })
                .on_press(move |s: &mut AppState| {
                    if go_on {
                        st::clean_ask_clear(s);
                    }
                })
                .child(icons::trash_can(14.0, if go_on { Color::WHITE } else { p.text_faint }))
                .child(
                    text(if n_chosen > 0 { format!("Clear {}", format_bytes(chosen)) } else { "Clear".into() })
                        .font(fs_semi(12.0))
                        .color(if go_on { Color::WHITE } else { p.text_faint }),
                ),
        )
        .child(close_btn("btn-clean-close", p).on_press(st::clean_exit));

    let empty_box = |title: Option<&str>, body: String| {
        let mut b = col().w_full().px(28.0).py(36.0).gap(8.0).items_center();
        if let Some(t) = title {
            b = b.child(text(t.to_string()).font(fs_semi(14.0)).color(p.text));
        }
        b.child(text(body).font(fs(13.0)).color(p.text_muted).wrap())
    };
    let mut list = col().w_full();
    match (&c.report, c.finding) {
        (_, true) => list = list.child(empty_box(None, "Looking for caches and build output…".into())),
        (None, false) => list = list.child(empty_box(None, c.error.clone().unwrap_or_default())),
        (Some(r), false) if r.items.is_empty() => {
            list = list.child(empty_box(
                Some("Nothing to clear"),
                format!("No caches or build output in this scan.{}", if r.home_in { "" } else { " Scan your user folder to check its caches too." }),
            ))
        }
        (Some(r), false) => {
            for w in &r.warnings {
                list = list.child(row().w_full().px(14.0).py(8.0).child(text(w.clone()).font(fs(12.0)).color(p.text_muted).wrap()));
            }
            for w in &r.docker_notes {
                let mut line = row().w_full().px(14.0).py(8.0).gap(10.0).center_y().child(
                    text(w.clone()).font(fs(12.0)).color(p.text_muted).wrap().grow(1.0).min_w(0.0),
                );
                if r.docker_down && w == cleanup::DOCKER_DOWN_NOTE {
                    line = if c.docker_starting {
                        line.child(text("Starting Docker…").font(fs(12.0)).color(p.text_muted))
                    } else {
                        line.child(link("clean-start-docker", "Start Docker", !busy, p).on_press(st::clean_start_docker))
                    };
                }
                list = list.child(line);
            }
            for g in &r.groups {
                list = list.child(
                    row()
                        .key(format!("clean-group-{}", g.group.label()))
                        .w_full()
                        .h(30.0)
                        .px(14.0)
                        .center_y()
                        .justify_between()
                        .fill(p.surface_raised)
                        .child(text(g.group.label()).font(fs_semi(12.0)).color(p.text_muted))
                        .child(text(format_bytes(g.size)).font(fs_semi(12.0)).color(p.text_muted)),
                );
                list = list.child(rule(p));
                for it in r.items.iter().filter(|i| i.group == g.group) {
                    list = list.child(clean_row(it, c.opened.contains(&it.id), busy, p)).child(rule(p));
                }
            }
        }
    }

    col()
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(bar)
        .child(rule(p))
        .child(list.key("clean-rows").scroll(ScrollSpec::default()).grow(1.0).min_h(0.0))
}

fn clean_row(it: &CleanItem, open: bool, busy: bool, p: Palette) -> El {
    let id = it.id.clone();
    let id_open = it.id.clone();
    let mut body = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(3.0)
        .child(
            row()
                .w_full()
                .gap(10.0)
                .center_y()
                .child(text(it.title.clone()).font(fs_semi(13.0)).color(p.text).grow(1.0).min_w(0.0).truncate())
                .child(text(format_bytes(it.size)).font(fs_semi(13.0)).color(p.text)),
        )
        .child(text(it.detail.clone()).font(fs(12.0)).color(p.text_muted).w_full().wrap());
    if let Some(w) = &it.warning {
        body = body.child(text(w.clone()).font(fs(12.0)).color(p.warning_fg).w_full().wrap());
    }
    if let Some(k) = &it.kept {
        body = body.child(text(k.clone()).font(fs(12.0)).color(p.text_muted).w_full().wrap());
    }
    if it.freed > 0 {
        let left = if it.size > 0 { format!("; {} is left.", format_bytes(it.size)) } else { ".".into() };
        body = body.child(text(format!("Freed {}{left}", format_bytes(it.freed))).font(fs(12.0)).color(p.text_muted));
    }
    for f in &it.failed {
        body = body.child(text(f.clone()).font(fs(12.0)).color(p.error_fg).w_full().wrap());
    }
    let partly = it.partly_chosen();
    if partly {
        let (n, size) = it.chosen();
        body = body.child(
            text(format!("{} of {} chosen, {}", format_count(n), format_count(it.count), format_bytes(size)))
                .font(fs(12.0))
                .color(p.text_muted),
        );
    }
    if open {
        // One box per path when there is more than one to choose between.
        let pick = it.targets.len() > 1;
        let mut paths = col().w_full().gap(2.0).pt(4.0);
        for (i, cp) in it.paths.iter().enumerate() {
            let mut line = row().w_full().gap(10.0).center_y();
            if pick {
                let on = it.selected && it.targets.get(i).is_some_and(|t| !t.skip);
                let id = it.id.clone();
                let mut tick = row()
                    .key(format!("clean-path-{}-{i}", it.id))
                    .role("checkbox")
                    .label(cp.path.clone())
                    .checked(on)
                    .px(2.0)
                    .py(2.0)
                    .radius(4.0)
                    .child(check_box(on, p));
                if !busy {
                    tick = tick.hover(p.hover).on_press(move |s: &mut AppState| st::clean_toggle_path(s, &id, i));
                }
                line = line.child(tick);
            }
            line = line
                .child(text(cp.path.clone()).font(fs(12.0)).color(p.text_muted).grow(1.0).min_w(0.0).truncate_head())
                .child(text(format_bytes(cp.size)).font(fs(12.0)).color(p.text_muted));
            if is_abs(&cp.path) {
                let id = it.id.clone();
                line = line.child(
                    link(&format!("clean-show-{}-{i}", it.id), "Show", true, p)
                        .label(format!("Show in {}", file_manager_name()))
                        .on_press(move |s: &mut AppState| st::clean_reveal(s, id.clone(), i)),
                );
            }
            paths = paths.child(line);
        }
        if it.more > 0 {
            let follow = if pick { ", chosen with the item" } else { "" };
            paths = paths.child(text(format!("and {} smaller{follow}", format_count(it.more))).font(fs(12.0)).color(p.text_muted));
        }
        body = body.child(paths);
    }
    let more = icon_btn(
        &format!("clean-more-{}", it.id),
        if open { "Hide where it is" } else { "Show where it is" },
        if open { icons::up(14.0, p.text_muted) } else { icons::chev_right(14.0, p.text_muted) },
        24.0,
        true,
        p,
    )
    .on_press(move |s: &mut AppState| st::clean_toggle_open(s, &id_open));
    let r = row().key(format!("clean-item-{}", it.id)).role("checkbox").label(it.title.clone());
    let r = if partly { r.checked_mixed() } else { r.checked(it.selected) };
    let mut r = r
        .w_full()
        .pl(14.0)
        .pr(10.0)
        .py(8.0)
        .gap(10.0)
        .fill(if it.selected { p.accent.mix(p.surface, 0.91) } else { Color::TRANSPARENT })
        .child(el().pt(2.0).child(if partly { check_box_mixed(p) } else { check_box(it.selected, p) }))
        .child(body)
        .child(more);
    if !busy {
        r = r.hover(p.hover).on_press(move |s: &mut AppState| st::clean_toggle(s, &id));
    }
    r
}

// -----------------------------------------------------------------------------------------
// Placeholders

fn welcome(p: Palette, panel_open: bool) -> El {
    let mut body = col()
        .w_full()
        .h_full()
        .center()
        .gap(10.0)
        .child(icons::drive(36.0, p.accent_text))
        .child(text("Scan a drive or folder").font(fs_semi(18.0)).color(p.text));
    if panel_open {
        body = body.child(text("Choose a location, then select Scan.").font(fs(13.0)).color(p.text_muted));
    } else {
        body = body.child(btn_sm("show-locations", Some(icons::panel(15.0, p.text)), "Choose location", false, p)
            .on_press(|state: &mut AppState| {
                state.settings.sidebar_open = true;
                state.save_prefs();
            }));
    }
    body
}

fn placeholder_box(s: &AppState, p: Palette) -> El {
    let ws = s.active_ws();
    let ph = ws.storage.placeholder.clone().unwrap_or(st::Placeholder { text: String::new(), done: true });
    let mut b = col().key("storage-placeholder").w_full().h_full().center().gap(10.0);
    if !ph.done {
        let snap = ws.scan_progress.as_ref().map(|p| p.snapshot_full());
        let pc = snap.as_ref().and_then(|sn| st::scan_status_text(sn, false).1);
        b = b.child(progress_bar(pc, 220.0, p));
        b = b.child(text(ph.text.clone()).font(fs_medium(14.0)).color(p.text));
        if let Some(sn) = &snap {
            b = b.child(text(st::scan_detail_text(sn)).font(fs(12.5)).color(p.text_muted));
            if !sn.current_path.is_empty() {
                b = b.child(text(sn.current_path.clone()).font(fs(11.5)).color(p.text_faint).max_w(520.0).truncate_head());
            }
        }
    } else {
        b = b.child(text(ph.text.clone()).font(fs(13.0)).color(p.text_muted));
    }
    b
}

/// A thin progress bar; `None` draws a bar of unknown length.
pub fn progress_bar(pc: Option<u32>, w: f32, p: Palette) -> El {
    let fill = match pc {
        Some(pc) => el().w(w * pc as f32 / 100.0).h_full().radius(2.0).fill(p.accent),
        None => el().w(w * 0.3).h_full().radius(2.0).fill(p.accent).ml(w * 0.35),
    };
    row().w(w).h(4.0).radius(2.0).fill(p.border).clip_rounded(2.0).child(fill)
}

fn panel(p: Palette) -> El {
    col().w_full().min_h(0.0).radius(9.0).fill(p.surface).border(1.0, p.border).clip_rounded(9.0)
}

// -----------------------------------------------------------------------------------------
// The map

fn treemap_section(s: &AppState, p: Palette) -> El {
    let stw = sw(s);
    let can_back = stw.view.is_some() && !stw.back.is_empty();
    let can_fwd = stw.view.is_some() && !stw.fwd.is_empty();
    let can_up = stw.view.as_ref().is_some_and(|v| v.trail.len() > 1);
    let nav_col = |on: bool| if on { p.text_muted } else { p.text_faint };

    let nav = row()
        .gap(2.0)
        .pr(10.0)
        .center_y()
        .border_sides([0.0, 1.0, 0.0, 0.0], p.border)
        .child(
            icon_btn("map-back", "Back (Alt+Left, Alt+click or the mouse's back button)", icons::chev_left(16.0, nav_col(can_back)), 24.0, can_back, p)
                .on_press(st::go_back),
        )
        .child(
            icon_btn("map-fwd", "Forward (Alt+Right, Alt+right-click or the mouse's forward button)", icons::chev_right(16.0, nav_col(can_fwd)), 24.0, can_fwd, p)
                .on_press(st::go_forward),
        )
        .child(icon_btn("map-up", "Up one folder (Backspace or Alt+Up)", icons::up(16.0, nav_col(can_up)), 24.0, can_up, p).on_press(st::go_up));
    let lead = row()
        .gap(10.0)
        .center_y()
        .child(nav)
        .child(row().gap(7.0).center_y().child(icons::map(16.0, p.text_faint)).child(text("Storage map").font(fs_semi(12.5)).color(p.text)));

    let mut legend = row().gap(12.0).center_y().shrink().min_w(0.0).clip_rounded(0.0);
    if let Some(tm) = &stw.treemap {
        for (lbl, rgb) in &tm.legend {
            legend = legend.child(
                row()
                    .gap(5.0)
                    .center_y()
                    .child(el().size(8.0, 8.0).radius(2.0).fill(rgb_color(*rgb)))
                    .child(text(lbl.clone()).font(fs(11.0).mono()).color(p.text_muted)),
            );
        }
    }

    let mut controls = row().center_y().gap(8.0);
    if stw.insights.comparison.is_some() {
        controls = controls.child(
            btn_sm("growth-map", None, "Growth", stw.insights.heat, p)
                .help("Overlay the largest folder changes since the selected baseline · orange grew, blue shrank")
                .on_press(|s: &mut AppState| {
                    let state = &mut sw_mut(s).insights;
                    state.heat = !state.heat;
                }),
        );
    }
    let names_on = s.settings.map_labels;
    let names = row()
        .key("map-names")
        .role("button")
        .label("Show folder and file names on the map")
        .checked(names_on)
        .h(24.0)
        .px(9.0)
        .center_y()
        .radius(6.0)
        .fill(if names_on { p.surface_overlay } else { Color::TRANSPARENT })
        .border(1.0, if names_on { p.border_strong } else { p.border })
        .hover(p.hover)
        .on_press(|s: &mut AppState| {
            s.settings.map_labels = !s.settings.map_labels;
            s.save_prefs();
            st::rerender_maps(s);
        })
        .child(text("Names").font(fs_medium(12.0)).color(if names_on { p.text } else { p.text_muted }));

    let head = row()
        .w_full()
        .min_h(40.0)
        .px(12.0)
        .py(7.0)
        .gap(16.0)
        .center_y()
        .justify_between()
        .child(lead)
        .child(legend)
        .child(controls.child(names));

    panel(p).grow(1.0).min_h(160.0).child(head).child(rule(p)).child(map_body(stw, p))
}

fn map_body(stw: &StorageWs, p: Palette) -> El {
    let mut canvas_box = el()
        .key("treemap-canvas")
        .role("img")
        .label("Storage map")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .fill(p.map_bg)
        .clip_soft(0.0)
        .on_layout(|s: &mut AppState, r: [f32; 4]| {
            let size = (r[2].round().max(4.0) as u32, r[3].round().max(4.0) as u32);
            let w = sw_mut(s);
            if w.map_size != size {
                w.map_size = size;
                st::rerender_active_map(s);
            }
        })
        .on_pointer_move_local(|s: &mut AppState, ev: PointerEvent, _| {
            let w = sw_mut(s);
            if let Some(tm) = &w.treemap {
                let lx = ev.x * (tm.width as f32 / ev.w.max(1.0));
                let ly = ev.y * (tm.height as f32 / ev.h.max(1.0));
                w.map_hover = tm.hit(lx, ly);
                w.map_pointer = (ev.x, ev.y);
            }
        })
        .on_hover_change(|s: &mut AppState, inside, _| {
            if !inside {
                sw_mut(s).map_hover = None;
            }
        })
        .on_press(|s: &mut AppState| {
            if st::take_swallow(s) {
                return;
            }
            let w = sw(s);
            let Some(l) = w.map_hover.and_then(|i| w.treemap.as_ref()?.leaves.get(i)) else { return };
            let (dir, file) = (l.dir_id, l.kind == LeafKind::File);
            st::map_click(s, dir, file);
        })
        .on_double_press(|s: &mut AppState| {
            let w = sw(s);
            let view_id = w.view_id;
            let target = w.map_hover.and_then(|i| w.treemap.as_ref()?.leaves.get(i)).and_then(|l| menus::leaf_ref(view_id, l));
            if let Some(t) = target {
                st::map_double_click(s, &t);
            }
        })
        .on_secondary_press(|s: &mut AppState, at: PointerPress, tx: &mut Tx| {
            if st::take_swallow(s) {
                return;
            }
            let w = sw(s);
            let view_id = w.view_id;
            let target = w.map_hover.and_then(|i| w.treemap.as_ref()?.leaves.get(i)).and_then(|l| menus::leaf_ref(view_id, l));
            if let Some(t) = target {
                menus::show_item_menu(s, t, at, tx);
            }
        });

    let Some(tm) = &stw.treemap else { return canvas_box };
    // Memoize the treemap bitmap and up to 80 label elements so pointer moves only
    // rebuild the lightweight hover border and tooltip.
    let base = rune::memo(
        "treemap-base",
        (tm.width, tm.height, tm.dark, tm.revision, p.cache_key()),
        || {
            let mut layer = el().w_full().h_full().child(el().w_full().h_full().pixels(&tm.pixels));
            if tm.leaves.is_empty() {
                layer = layer.child(
                    el().w_full().h_full().absolute(0.0, 0.0).center().child(
                        text("Nothing to draw in this folder.")
                            .font(fs(12.5))
                            .color(p.text_muted),
                    ),
                );
            }

            let band_text = if tm.dark {
                Color { r: 0.82, g: 0.83, b: 0.85, a: 1.0 }
            } else {
                Color { r: 0.012, g: 0.013, b: 0.015, a: 1.0 }
            };
            let shadow = Color { r: 0.0, g: 0.0, b: 0.0, a: 0.62 };
            for (i, l) in tm.labels.iter().take(80).enumerate() {
                let w = l.w.max(20.0);
                if l.is_file {
                    layer = layer.child(
                        text(l.text.clone())
                            .font(fs(11.0))
                            .color(shadow)
                            .w(w)
                            .truncate()
                            .absolute(l.x + 1.0, l.y + 1.0),
                    );
                }
                layer = layer.child(
                    text(l.text.clone())
                        .key(format!("tml-{i}"))
                        .font(fs(11.0))
                        .color(if l.is_file { Color::WHITE } else { band_text })
                        .w(w)
                        .truncate()
                        .absolute(l.x, l.y),
                );
            }
            layer
        },
    );
    canvas_box = canvas_box.child(base);

    if stw.insights.heat
        && let Some(comparison) = &stw.insights.comparison
        && let Some(view) = &stw.view
    {
        let trail: Vec<_> = view.trail.iter().map(|part| part.name.clone()).collect();
        let base = std::path::PathBuf::from(crate::backend::tree_store::join_path(&trail, true));
        let max = comparison.folders.rows.first().map_or(1., |f| f.delta().unsigned_abs() as f32);
        for change in &comparison.folders.rows {
            let path = std::path::Path::new(&change.path);
            let name = if path.parent() == Some(&base) {
                path.file_name().unwrap_or_default().to_string_lossy().into_owned()
            } else if trail.len() == 1 && !base.is_absolute() {
                change.path.clone()
            } else {
                continue;
            };
            if let Some(&[x, y, right, bottom]) = tm.tops.get(&(true, name)) {
                let a = 0.13 + 0.32 * (change.delta().unsigned_abs() as f32 / max).sqrt();
                let color = if change.delta() > 0 {
                    Color { r: 1., g: 0.36, b: 0., a }
                } else {
                    Color { r: 0.1, g: 0.5, b: 1., a }
                };
                canvas_box = canvas_box.child(el().size(right - x, bottom - y).absolute(x, y).fill(color));
            }
        }
    }

    // The outline: the block under the pointer, or the block of the hovered list row.
    let outline = stw
        .map_hover
        .and_then(|i| tm.leaves.get(i))
        .map(|l| [l.x0, l.y0, l.x1, l.y1])
        .or_else(|| stw.row_hover.as_ref().and_then(|k| tm.tops.get(k).copied()));
    if let Some([x0, y0, x1, y1]) = outline {
        canvas_box = canvas_box.child(el().size((x1 - x0).max(2.0), (y1 - y0).max(2.0)).border(2.0, Color::WHITE).absolute(x0, y0));
    }

    // The tooltip: name, path and size, kept inside the map.
    if let Some(l) = stw.map_hover.and_then(|i| tm.leaves.get(i)) {
        let (mx, my) = stw.map_pointer;
        let (bw, bh) = (tm.width as f32, tm.height as f32);
        let (tw, th) = (260.0_f32.min(bw - 8.0), 62.0);
        let x = if mx + 16.0 + tw > bw { (mx - tw - 12.0).max(4.0) } else { mx + 16.0 };
        let y = if my + 16.0 + th > bh { (my - th - 12.0).max(4.0) } else { my + 16.0 };
        let name = if l.kind == LeafKind::Dir { format!("{}/", l.name) } else { l.name.clone() };
        let path = if l.label.is_empty() { "/".to_string() } else { l.label.clone() };
        let meta = if tm.total > 0 {
            format!("{} · {} of this folder", format_bytes(l.size), pct(l.size, tm.total))
        } else {
            format_bytes(l.size)
        };
        canvas_box = canvas_box.child(
            col()
                .key("map-tip")
                .w(tw)
                .padding(8.0)
                .gap(2.0)
                .radius(7.0)
                .fill(p.surface_overlay)
                .border(1.0, p.border_strong)
                .shadow(4.0, 14.0, Color { r: 0.0, g: 0.0, b: 0.0, a: 0.25 })
                .absolute(x, y)
                .child(text(name).font(fs_semi(12.5)).color(p.text).truncate())
                .child(text(path).font(fs(11.5)).color(p.text_muted).truncate_head())
                .child(text(meta).font(fs(11.5)).color(p.text_muted)),
        );
    }
    canvas_box
}

// -----------------------------------------------------------------------------------------
// Toasts

pub(crate) fn toast_view(s: &AppState, p: Palette) -> Option<El> {
    let (msg, error, progress, sub, action, notice) = match &s.storage_ui.toast {
        Some(t) => (t.text.clone(), t.error, t.progress, t.sub.clone(), t.action.clone(), false),
        None => (s.notice.clone()?, true, None, None, None, true),
    };
    let mut line = row()
        .w_full()
        .gap(10.0)
        .center_y()
        .child(text(msg).font(fs(12.5)).color(if error { p.error_fg } else { p.text }).grow(1.0).min_w(0.0).wrap());
    if let Some((label, act)) = action {
        line = line.child(btn_sm("toast-act", None, &label, false, p).on_press(move |s: &mut AppState| st::toast_act(s, act)));
    }
    line = line.child(icon_btn("toast-close", "Dismiss", icons::x(14.0, p.text_muted), 24.0, true, p).on_press(move |s: &mut AppState| {
        if notice {
            s.notice = None;
        } else {
            st::hide_toast(s);
        }
    }));
    let mut card = col()
        .key("storage-toast")
        .role("status")
        .w(440.0)
        .padding(10.0)
        .gap(6.0)
        .radius(9.0)
        .fill(if error { p.error_surface.mix(p.surface_overlay, 0.5) } else { p.surface_overlay })
        .border(1.0, if error { p.error } else { p.border_strong })
        .shadow(8.0, 24.0, Color { r: 0.0, g: 0.0, b: 0.0, a: if p.dark { 0.45 } else { 0.14 } })
        .child(line);
    if let Some(pr) = progress {
        card = card.child(progress_bar(pr.map(|f| (f * 100.0).round() as u32), 418.0, p));
    }
    if let Some(sub) = sub {
        card = card.child(text(sub).font(fs(11.5)).color(p.text_muted).truncate_head());
    }
    Some(row().pin(Some(0.0), None, Some(0.0), Some(18.0)).justify_center().child(card))
}

// -----------------------------------------------------------------------------------------
// The view

pub fn view(s: &AppState, p: Palette, width: f32) -> El {
    let ws = s.active_ws();
    let stw = &ws.storage;
    if s.tools.open && s.machine_tab == MachineTab::Local {
        return tools::view(s, p);
    }
    let content = if stw.insights.open {
        insights::view(s, p)
    } else if stw.clean_on() {
        clean_panel(s, p)
    } else if stw.files_mode {
        search_panel(s, p)
    } else if stw.view.is_some() {
        folder_listing(s, p)
    } else if stw.placeholder.is_some() || ws.scanning {
        placeholder_box(s, p)
    } else if let Some(prompt) = crate::ui::server_view::scan_prompt(s, p) {
        prompt
    } else {
        welcome(p, s.settings.sidebar_open)
    };

    let mut root = col()
        .key("storage-root")
        .grow(1.0)
        .h_full()
        .min_h(0.0)
        .min_w(0.0)
        .px(16.0)
        .pb(14.0)
        .fill(p.canvas)
        .on_layout(|s: &mut AppState, r: [f32; 4]| {
            let w = sw_mut(s);
            if (w.storage_h - r[3]).abs() > 0.5 {
                w.storage_h = r[3];
            }
        })
        .on_any_press(|s: &mut AppState, btn: PointerButton, _p: PointerEvent, tx: &mut Tx| {
            let alt = tx.mods().alt;
            st::nav_press(s, btn, alt);
        })
        .child(toolbar(s, p, width));

    if stw.insights.open || !stw.ready() {
        // Before a scan the list area holds the welcome text or the scan's progress, and
        // there is no map.
        root = root.child(el().w_full().grow(1.0).min_h(0.0).child(content));
    } else {
        // The list takes the saved share of the space under the toolbar, as the page's --list.
        let avail = if stw.storage_h > 0.0 { stw.storage_h - TOOLBAR_H - 14.0 - SPLITTER_H } else { 700.0 };
        let list_h = (avail * s.settings.split.clamp(0.15, 0.85)).max(120.0);
        let splitter = row()
            .key("storage-splitter")
            .role("separator")
            .label("Resize list and map")
            .w_full()
            .h(SPLITTER_H)
            .center()
            .cursor(Cursor::ResizeRow)
            .on_drag(move |s: &mut AppState, d, _tx| {
                let w = sw(s);
                let avail = (w.storage_h - TOOLBAR_H - 14.0 - SPLITTER_H).max(1.0);
                if d.phase == Phase::Down {
                    d.data = s.settings.split;
                }
                s.settings.split = (d.data + d.dy / avail).clamp(0.15, 0.85);
                if d.phase == Phase::Up {
                    s.save_prefs();
                }
            })
            .child(el().w(36.0).h(3.0).radius(2.0).fill(p.border_strong));
        root = root.child(panel(p).h(list_h).child(content)).child(splitter).child(treemap_section(s, p));
    }
    if let Some(t) = toast_view(s, p) {
        root = root.child(t);
    }
    root
}

