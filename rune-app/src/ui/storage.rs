//! Storage workspace, laid out like the original page: a toolbar with the folder path, its
//! totals, search, Clean up and Clear; the folder list in a panel; a splitter; and the cushion
//! treemap in a second panel with folder navigation, the type legend and the Names toggle.

use crate::backend::delete;
use crate::backend::search::{SearchKind, SearchSort};
use crate::format::{format_bytes, format_count, format_pct};
use crate::theme::Palette;
use crate::ui::icons;
use crate::ui::state::{AppState, ConfirmAction, MachineTab};
use crate::ui::treemap::{file_color, rgb_color};
use crate::ui::{fs, fs_medium};
use rune::{
    Align, Color, Cursor, El, Phase, PointerPress, PopupItem, PopupMenu, ScrollSpec, TextStyle,
    Tx, col, el, row, text, text_input,
};

const ROW_H: f32 = 32.0;
const C_SIZE: f32 = 104.0;
const C_SHARE: f32 = 180.0;
const C_FILES: f32 = 96.0;
const TOOLBAR_H: f32 = 74.0;
const SPLITTER_H: f32 = 10.0;

const fn fs_semi(size: f32) -> TextStyle {
    TextStyle::new(size, 600.0)
}

/// A bottom border line inside a row-based table.
fn rule(p: Palette) -> El {
    el().w_full().h(1.0).fill(p.border)
}

/// A square icon button: `.icon-btn` (30 px) or `.icon-btn.sm` (24 px).
fn icon_btn(key: &str, label: &str, icon: El, size: f32, enabled: bool, p: Palette) -> El {
    let b = row()
        .key(key.to_string())
        .role("button")
        .label(label)
        .focusable(true)
        .size(size, size)
        .center()
        .radius(6.0)
        .child(icon);
    if enabled { b.hover(p.hover) } else { b.layer_opacity(0.35) }
}

/// `.btn.sm`: a bordered 26 px button with an optional icon.
fn btn_sm(key: &str, icon: Option<El>, label: &str, active: bool, p: Palette) -> El {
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
        .child(
            text(label)
                .font(fs_medium(12.0))
                .color(if active { p.accent_text } else { p.text_muted }),
        )
}

/// `.segmented`: a small group of mutually exclusive choices.
fn segmented(items: Vec<(String, String, bool)>, p: Palette) -> El {
    let mut seg = row()
        .gap(2.0)
        .padding(2.0)
        .radius(7.0)
        .fill(p.surface_raised)
        .border(1.0, p.border);
    for (key, label, on) in items {
        let mut b = row()
            .key(key)
            .h(22.0)
            .px(9.0)
            .center_y()
            .radius(4.0)
            .child(
                text(label)
                    .font(fs_medium(12.0))
                    .color(if on { p.text } else { p.text_muted }),
            );
        if on {
            b = b.fill(p.surface_overlay).border(1.0, p.border_strong);
        }
        seg = seg.child(b);
    }
    seg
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

fn go_to(s: &mut AppState, id: usize) {
    let pal = s.current_palette();
    let lbl = s.settings.map_labels;
    s.active_ws_mut().navigate_to(id, pal, lbl);
}

fn run_query(s: &mut AppState) {
    let q = s.search_edit.text.clone();
    let ws = s.active_ws_mut();
    ws.search_query = q;
    ws.search_open = true;
    ws.cleanup_open = false;
    ws.run_search();
}

fn toolbar(s: &AppState, p: Palette) -> El {
    let ws = s.active_ws();
    let local = s.machine_tab == MachineTab::Local;
    let title_font = fs_semi(16.0);

    let mut crumbs = row().gap(1.0).center_y().min_h(26.0).min_w(0.0).shrink();
    let mut at_root = true;
    if let Some(v) = &ws.current_view {
        at_root = v.trail.len() <= 1;
        let n = v.trail.len();
        for (i, c) in v.trail.iter().enumerate() {
            let last = i + 1 == n;
            if i > 0 {
                crumbs = crumbs.child(el().px(1.0).child(icons::chev_right(12.0, p.text_faint)));
            }
            let mut part = row().gap(6.0).px(5.0).py(2.0).center_y().radius(4.0).min_w(0.0);
            if i == 0 {
                let ic = if local { icons::drive(16.0, p.text_faint) } else { icons::server(16.0, p.text_faint) };
                part = part.child(ic);
            }
            part = part.child(
                text(c.name.clone())
                    .font(title_font)
                    .color(if last { p.text } else { p.text_muted })
                    .truncate(),
            );
            if !last {
                let cid = c.id;
                part = part
                    .key(format!("crumb-{cid}"))
                    .hover(p.hover)
                    .on_press(move |s: &mut AppState| go_to(s, cid));
            }
            crumbs = crumbs.child(part);
        }
    } else {
        crumbs = crumbs.child(el().px(5.0).child(text("No scan yet").font(title_font).color(p.text)));
    }

    let mut sub = row().gap(14.0).center_y().pl(5.0).mt(2.0);
    if let Some(v) = &ws.current_view {
        let stat = |b: String, rest: &str| {
            row()
                .gap(4.0)
                .center_y()
                .child(text(b).font(fs_semi(12.0)).color(p.text))
                .child(text(rest.to_string()).font(fs(12.0)).color(p.text_muted))
        };
        sub = sub
            .child(stat(format_bytes(v.size), "total"))
            .child(stat(format_count(v.items), "items"))
            .child(stat(format_count(v.files), "files"));
        if v.incomplete {
            sub = sub.child(text("Some folders could not be read").font(fs(12.0)).color(p.warning_fg));
        }
    } else {
        sub = sub.child(
            text("Pick drives or a server on the left.").font(fs(12.0)).color(p.text_muted),
        );
    }

    let mut right = row().gap(8.0).center_y();
    if ws.tree.is_some() {
        // The search field: a real input while the Files view is open, otherwise a button
        // that opens it.
        let field = if ws.search_open {
            row()
                .w(340.0)
                .h(30.0)
                .pl(9.0)
                .pr(8.0)
                .gap(7.0)
                .center_y()
                .radius(6.0)
                .fill(p.input_bg)
                .border(1.0, p.accent_text)
                .child(icons::search(15.0, p.text_faint))
                .child(
                    text_input(&s.search_edit, fs(13.0))
                        .key("input-search")
                        .label("Search files and folders in this scan")
                        .single_line()
                        .grow(1.0)
                        .min_w(0.0)
                        .placeholder("Search files and folders", p.text_faint)
                        .color(p.text)
                        .on_edit(|s: &mut AppState| &mut s.search_edit)
                        .on_submit(|s: &mut AppState, _| run_query(s)),
                )
        } else {
            row()
                .key("btn-search-toggle")
                .role("button")
                .label("Search files and folders in this scan")
                .focusable(true)
                .w(340.0)
                .h(30.0)
                .pl(9.0)
                .pr(8.0)
                .gap(7.0)
                .center_y()
                .radius(6.0)
                .fill(p.input_bg)
                .border(1.0, p.input)
                .cursor(Cursor::Text)
                .on_press(run_query)
                .child(icons::search(15.0, p.text_faint))
                .child(
                    text(if s.search_edit.text.is_empty() {
                        "Search files and folders".to_string()
                    } else {
                        s.search_edit.text.clone()
                    })
                    .font(fs(13.0))
                    .color(if s.search_edit.text.is_empty() { p.text_faint } else { p.text })
                    .grow(1.0)
                    .truncate(),
                )
                .child(kbd("Ctrl F", p))
        };
        right = right.child(field);
        // Up is hidden at the top folder, but stays in the tree (at zero width) so it is
        // pressable the moment a folder is opened.
        let up = icon_btn("btn-up", "Up one folder", icons::up(16.0, p.text_muted), 30.0, true, p);
        right = right.child(if at_root {
            up.w(0.0).ml(-8.0).clip_rounded(0.0).layer_opacity(0.0)
        } else {
            up.on_press(|s: &mut AppState| {
                let pal = s.current_palette();
                let lbl = s.settings.map_labels;
                s.active_ws_mut().go_up(pal, lbl);
            })
        });
        if local {
            right = right.child(
                btn_sm("btn-cleanup", Some(icons::broom(15.0, p.text)), "Clean up", ws.cleanup_open, p)
                    .on_press(|s: &mut AppState| {
                        if s.local.cleanup_open {
                            s.local.cleanup_open = false;
                        } else {
                            s.open_cleanup();
                        }
                    }),
            );
        }
        right = right.child(
            icon_btn("btn-clear-scan", "Clear results", icons::x(16.0, p.text_muted), 30.0, true, p)
                .on_press(|s: &mut AppState| {
                    let ws = s.active_ws_mut();
                    ws.tree = None;
                    ws.current_view = None;
                    ws.treemap = None;
                    ws.search_open = false;
                    ws.cleanup_open = false;
                }),
        );
    }

    row()
        .w_full()
        .pt(14.0)
        .pb(12.0)
        .gap(8.0)
        .center_y()
        .child(col().grow(1.0).min_w(0.0).child(crumbs).child(sub))
        .child(right)
}

/// `.files-bar`: the strip at the top of the list panel in the Files and Clean up views.
fn files_bar(p: Palette) -> El {
    row()
        .w_full()
        .px(10.0)
        .py(8.0)
        .gap(10.0)
        .center_y()
        .fill(p.surface_raised)
}

fn close_btn(key: &str, p: Palette) -> El {
    icon_btn(key, "Back to folders", icons::x(16.0, p.text_muted), 24.0, true, p)
}

fn search_panel(s: &AppState, p: Palette) -> El {
    let ws = s.active_ws();
    let kinds = [
        ("All", SearchKind::All),
        ("Folders", SearchKind::Folders),
        ("Images", SearchKind::Images),
        ("Videos", SearchKind::Videos),
        ("Audio", SearchKind::Audio),
        ("Documents", SearchKind::Documents),
        ("Archives", SearchKind::Archives),
    ];
    let mut pills = row().gap(4.0).center_y();
    for (lbl, k) in kinds {
        pills = pills.child(pill(&format!("kind-{lbl}"), lbl, ws.search_kind == k, p).on_press(
            move |s: &mut AppState| {
                let ws = s.active_ws_mut();
                ws.search_kind = k;
                ws.run_search();
            },
        ));
    }
    let best = ws.search_sort == SearchSort::BestMatch;
    let sorts = segmented(
        vec![
            ("sort-best".into(), "Best match".into(), best),
            ("sort-size".into(), "Largest".into(), !best),
        ],
        p,
    )
    .key("search-sort")
    .on_press(|s: &mut AppState| {
        let ws = s.active_ws_mut();
        ws.search_sort = match ws.search_sort {
            SearchSort::BestMatch => SearchSort::Largest,
            SearchSort::Largest => SearchSort::BestMatch,
        };
        ws.run_search();
    });

    let found = ws.search_result.as_ref().map(|r| {
        row()
            .gap(4.0)
            .center_y()
            .child(text(format_count(r.total_matched)).font(fs_semi(12.0)).color(p.text))
            .child(text("found").font(fs(12.0)).color(p.text_muted))
    });

    let mut bar = files_bar(p).child(pills).child(sorts).child(el().grow(1.0));
    if let Some(f) = found {
        bar = bar.child(f);
    }
    bar = bar.child(close_btn("btn-search-close", p).on_press(|s: &mut AppState| {
        s.active_ws_mut().search_open = false;
    }));

    let head = row()
        .w_full()
        .h(ROW_H)
        .px(12.0)
        .gap(12.0)
        .center_y()
        .fill(p.surface_raised)
        .child(text("Name").font(fs_medium(12.0)).color(p.text_muted).grow(1.0))
        .child(text("Folder").font(fs_medium(12.0)).color(p.text_muted).w(300.0))
        .child(text("Size").font(fs_medium(12.0)).color(p.text_muted).w(C_SIZE).align(Align::End));

    let tm = ws.treemap.as_ref();
    let mut list = col().w_full();
    if let Some(res) = &ws.search_result {
        for (i, hit) in res.hits.iter().take(200).enumerate() {
            let parent_id = hit.parent_id;
            let hit_id = hit.id;
            let is_dir = hit.is_dir;
            let full_path = hit.full_path.clone();
            let ic = if is_dir {
                icons::folder(16.0, p.text_faint)
            } else {
                el().size(16.0, 16.0).center().child(
                    el().size(9.0, 9.0).radius(2.0).fill(file_color(tm, &hit.name)),
                )
            };
            let where_ = std::path::Path::new(&hit.full_path)
                .parent()
                .map(|x| x.to_string_lossy().into_owned())
                .unwrap_or_default();
            list = list
                .child(
                    row()
                        .key(format!("hit-{i}-{}", hit.id))
                        .w_full()
                        .h(ROW_H - 1.0)
                        .px(12.0)
                        .gap(12.0)
                        .center_y()
                        .hover(p.hover)
                        .on_press(move |s: &mut AppState| {
                            let target = if is_dir { hit_id } else { parent_id };
                            s.active_ws_mut().search_open = false;
                            go_to(s, target);
                        })
                        .on_double_press(move |s: &mut AppState| {
                            if let Err(e) = delete::open_path(&full_path) {
                                s.notice = Some(e);
                            }
                        })
                        .child(
                            row()
                                .grow(1.0)
                                .min_w(0.0)
                                .gap(9.0)
                                .center_y()
                                .child(ic)
                                .child(text(hit.name.clone()).font(fs(13.0)).color(p.text).truncate()),
                        )
                        .child(text(where_).font(fs(12.0)).color(p.text_muted).w(300.0).truncate())
                        .child(
                            text(format_bytes(hit.size))
                                .font(fs(13.0))
                                .color(p.text)
                                .w(C_SIZE)
                                .align(Align::End),
                        ),
                )
                .child(rule(p));
        }
    }

    col()
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(bar)
        .child(rule(p))
        .child(head)
        .child(rule(p))
        .child(list.scroll(ScrollSpec::default()).grow(1.0).min_h(0.0))
}

fn cleanup_panel(s: &AppState, p: Palette) -> El {
    let items = &s.local.cleanup_items;
    let selected_size: u64 = items.iter().filter(|i| i.selected).map(|i| i.size).sum();
    let selected_count: usize = items.iter().filter(|i| i.selected).count();
    let link = |key: &str, label: &str| {
        text(label.to_string()).key(key.to_string()).font(fs(12.0)).color(p.accent_text)
    };

    let go_on = selected_count > 0;
    let bar = files_bar(p)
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
                .child(link("clean-all", "Recommended").on_press(|s: &mut AppState| {
                    for it in &mut s.local.cleanup_items {
                        it.selected = it.warning.is_none();
                    }
                }))
                .child(link("clean-none", "None").on_press(|s: &mut AppState| {
                    for it in &mut s.local.cleanup_items {
                        it.selected = false;
                    }
                })),
        )
        .child(el().grow(1.0))
        .child(
            text(if go_on {
                format!("{selected_count} chosen · {}", format_bytes(selected_size))
            } else {
                format!("{} found", items.len())
            })
            .font(fs(12.0))
            .color(p.text_muted),
        )
        .child(
            row()
                .key("btn-clean-go")
                .h(26.0)
                .px(9.0)
                .center_y()
                .radius(6.0)
                .fill(if go_on { p.error } else { p.surface })
                .border(1.0, if go_on { Color::TRANSPARENT } else { p.border })
                .on_press(move |s: &mut AppState| {
                    if selected_count > 0 {
                        s.confirm = Some(ConfirmAction::ExecuteCleanup {
                            total_size: selected_size,
                            count: selected_count,
                        });
                    }
                })
                .child(
                    text("Clear")
                        .font(fs_semi(12.0))
                        .color(if go_on { Color::WHITE } else { p.text_faint }),
                ),
        )
        .child(close_btn("btn-clean-close", p).on_press(|s: &mut AppState| {
            s.local.cleanup_open = false;
        }));

    let mut list = col().w_full();
    if items.is_empty() {
        list = list.child(
            col()
                .w_full()
                .px(28.0)
                .py(36.0)
                .gap(8.0)
                .child(text("Nothing to clear").font(fs_semi(14.0)).color(p.text))
                .child(
                    text("No dependency folders, build output, caches or old installers were found in this scan.")
                        .font(fs(13.0))
                        .color(p.text_muted),
                ),
        );
    } else {
        for (idx, it) in items.iter().enumerate() {
            let mut check = el()
                .size(16.0, 16.0)
                .radius(4.0)
                .center()
                .fill(if it.selected { p.accent } else { p.input_bg })
                .border(1.0, if it.selected { p.accent } else { p.border_strong });
            if it.selected {
                check = check.child(icons::check(12.0, p.accent_fg));
            }
            let mut body = col()
                .grow(1.0)
                .min_w(0.0)
                .gap(3.0)
                .child(text(it.title.clone()).font(fs_semi(13.0)).color(p.text).truncate())
                .child(
                    text(format!("{} · {} locations · {}", it.group.label(), it.targets.len(), it.detail))
                        .font(fs(12.0))
                        .color(p.text_muted)
                        .truncate(),
                );
            if let Some(w) = &it.warning {
                body = body.child(text(w.clone()).font(fs(12.0)).color(p.warning_fg).truncate());
            }
            list = list
                .child(
                    row()
                        .key(format!("clean-item-{idx}"))
                        .w_full()
                        .pl(14.0)
                        .pr(12.0)
                        .py(8.0)
                        .gap(10.0)
                        .fill(if it.selected { p.accent.mix(p.surface, 0.91) } else { Color::TRANSPARENT })
                        .hover(p.hover)
                        .on_press(move |s: &mut AppState| {
                            if let Some(item) = s.local.cleanup_items.get_mut(idx) {
                                item.selected = !item.selected;
                            }
                        })
                        .child(el().pt(2.0).child(check))
                        .child(body)
                        .child(text(format_bytes(it.size)).font(fs_semi(13.0)).color(p.text)),
                )
                .child(rule(p));
        }
    }

    col()
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(bar)
        .child(rule(p))
        .child(list.scroll(ScrollSpec::default()).grow(1.0).min_h(0.0))
}

/// The right-click menu of a list row, as in the original's context menu.
fn entry_menu(is_dir: bool, local: bool) -> PopupMenu {
    let mut m = PopupMenu::new();
    if is_dir {
        m = m.item(PopupItem::new("open-here", "Open in map"));
    }
    if local {
        m = m
            .item(PopupItem::new("open", "Open"))
            .item(PopupItem::new("reveal", "Show in folder"))
            .separator()
            .item(PopupItem::new("trash", "Move to Recycle Bin"));
    }
    m
}

fn folder_listing(s: &AppState, p: Palette) -> El {
    let ws = s.active_ws();
    let Some(v) = &ws.current_view else {
        return col()
            .w_full()
            .h_full()
            .center()
            .gap(10.0)
            .child(text("See what is filling your drives").font(fs_semi(18.0)).color(p.text))
            .child(text("Pick drives or a server on the left.").font(fs(13.0)).color(p.text_muted));
    };

    let th = |label: &str, w: Option<f32>, sorted: bool| {
        let t = text(if sorted { format!("{label} ▾") } else { label.to_string() })
            .font(fs_medium(12.0))
            .color(if sorted { p.text } else { p.text_muted });
        match w {
            Some(w) => t.w(w).align(Align::End),
            None => t.grow(1.0),
        }
    };
    let head = row()
        .w_full()
        .h(ROW_H)
        .px(12.0)
        .gap(24.0)
        .center_y()
        .fill(p.surface_raised)
        .child(th("Name", None, false))
        .child(th("Size", Some(C_SIZE - 24.0), true))
        .child(th("Share", Some(C_SHARE - 24.0), false))
        .child(th("Files", Some(C_FILES - 24.0), false));

    let total = v.size.max(1);
    let local = s.machine_tab == MachineTab::Local;
    let tm = ws.treemap.as_ref();
    let mut rows = col().w_full();
    for entry in &v.entries {
        let frac = (entry.size as f32 / total as f32).clamp(0.0, 1.0);
        let eid = entry.id;
        let is_dir = entry.is_dir;
        let epath = entry.full_path.clone();
        let menu_path = entry.full_path.clone();
        let menu_name = entry.name.clone();
        let esize = entry.size;

        let ic = if is_dir {
            icons::folder(16.0, p.text_faint)
        } else {
            el().size(16.0, 16.0)
                .center()
                .child(el().size(9.0, 9.0).radius(2.0).fill(file_color(tm, &entry.name)))
        };
        let share = row()
            .w(C_SHARE - 24.0)
            .gap(10.0)
            .center_y()
            .child(
                text(format_pct(entry.size, total))
                    .font(fs(13.0))
                    .color(p.text_muted)
                    .grow(1.0)
                    .align(Align::End),
            )
            .child(
                row()
                    .w(84.0)
                    .h(4.0)
                    .radius(2.0)
                    .fill(p.border)
                    .clip_rounded(2.0)
                    .child(
                        el().w((frac * 84.0).max(if entry.size > 0 { 2.0 } else { 0.0 }))
                            .h_full()
                            .radius(2.0)
                            .fill(p.accent_text),
                    ),
            );

        rows = rows
            .child(
                row()
                    .key(format!("entry-{eid}"))
                    .w_full()
                    .h(ROW_H - 1.0)
                    .px(12.0)
                    .gap(24.0)
                    .center_y()
                    .hover(p.hover)
                    .on_press(move |s: &mut AppState| {
                        if is_dir {
                            go_to(s, eid);
                        }
                    })
                    .on_double_press(move |s: &mut AppState| {
                        if !is_dir && s.machine_tab == MachineTab::Local {
                            if let Err(e) = delete::open_path(&epath) {
                                s.notice = Some(e);
                            }
                        }
                    })
                    .on_secondary_press(move |_: &mut AppState, at: PointerPress, tx: &mut Tx| {
                        let path = menu_path.clone();
                        let name = menu_name.clone();
                        tx.popup_menu(entry_menu(is_dir, local), at, move |s: &mut AppState, picked, _| {
                            match picked {
                                Some("open-here") => go_to(s, eid),
                                Some("open") => {
                                    if let Err(e) = delete::open_path(&path) {
                                        s.notice = Some(e);
                                    }
                                }
                                Some("reveal") => {
                                    if let Err(e) = delete::reveal_in_file_manager(&path) {
                                        s.notice = Some(e);
                                    }
                                }
                                Some("trash") => {
                                    s.confirm = Some(ConfirmAction::DeleteTrash {
                                        node_id: eid,
                                        name: name.clone(),
                                        path: path.clone(),
                                        size: esize,
                                    });
                                }
                                _ => {}
                            }
                        });
                    })
                    .child(
                        row()
                            .grow(1.0)
                            .min_w(0.0)
                            .gap(9.0)
                            .center_y()
                            .child(ic)
                            .child(text(entry.name.clone()).font(fs(13.0)).color(p.text).truncate()),
                    )
                    .child(
                        text(format_bytes(entry.size))
                            .font(fs(13.0))
                            .color(p.text)
                            .w(C_SIZE - 24.0)
                            .align(Align::End),
                    )
                    .child(share)
                    .child(
                        text(if is_dir { format_count(entry.files) } else { String::new() })
                            .font(fs(13.0))
                            .color(p.text_muted)
                            .w(C_FILES - 24.0)
                            .align(Align::End),
                    ),
            )
            .child(rule(p));
    }

    if v.more_count > 0 {
        rows = rows.child(
            row().w_full().h(ROW_H).px(12.0).center_y().child(
                text(format!(
                    "{} smaller items ({})",
                    format_count(v.more_count),
                    format_bytes(v.more_size)
                ))
                .font(TextStyle::new(13.0, 400.0).italic())
                .color(p.text_muted),
            ),
        );
    }

    col()
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(head)
        .child(rule(p))
        .child(rows.scroll(ScrollSpec::default()).grow(1.0).min_h(0.0))
}

fn panel(p: Palette) -> El {
    col()
        .w_full()
        .min_h(0.0)
        .radius(9.0)
        .fill(p.surface)
        .border(1.0, p.border)
        .clip_rounded(9.0)
}

fn treemap_section(s: &AppState, p: Palette) -> El {
    let ws = s.active_ws();
    let can_back = !ws.nav_back.is_empty();
    let can_fwd = !ws.nav_forward.is_empty();
    let can_up = ws.current_view.as_ref().is_some_and(|v| v.trail.len() > 1);
    let nav_col = |on: bool| if on { p.text_muted } else { p.text_faint };

    let nav = row()
        .gap(2.0)
        .pr(10.0)
        .center_y()
        .border_sides([0.0, 1.0, 0.0, 0.0], p.border)
        .child(
            icon_btn("map-back", "Back", icons::chev_left(16.0, nav_col(can_back)), 24.0, can_back, p)
                .on_press(|s: &mut AppState| {
                    let pal = s.current_palette();
                    let lbl = s.settings.map_labels;
                    s.active_ws_mut().go_back(pal, lbl);
                }),
        )
        .child(
            icon_btn("map-fwd", "Forward", icons::chev_right(16.0, nav_col(can_fwd)), 24.0, can_fwd, p)
                .on_press(|s: &mut AppState| {
                    let pal = s.current_palette();
                    let lbl = s.settings.map_labels;
                    s.active_ws_mut().go_forward(pal, lbl);
                }),
        )
        .child(
            icon_btn("map-up", "Up one folder", icons::up(16.0, nav_col(can_up)), 24.0, can_up, p)
                .on_press(|s: &mut AppState| {
                    let pal = s.current_palette();
                    let lbl = s.settings.map_labels;
                    s.active_ws_mut().go_up(pal, lbl);
                }),
        );
    let lead = row()
        .gap(10.0)
        .center_y()
        .child(nav)
        .child(
            row()
                .gap(7.0)
                .center_y()
                .child(icons::map(16.0, p.text_faint))
                .child(text("Storage map").font(fs_semi(12.5)).color(p.text)),
        );

    let mut legend = row().gap(12.0).center_y().shrink().min_w(0.0).clip_rounded(0.0);
    if let Some(tm) = &ws.treemap {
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
            { let d = s.last_system_dark.get(); s.rerender_treemaps(d); }
        })
        .child(
            text("Names")
                .font(fs_medium(12.0))
                .color(if names_on { p.text } else { p.text_muted }),
        );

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
        .child(names);

    let map_body = if let Some(tm) = &ws.treemap {
        let mut canvas_box = el()
            .key("treemap-canvas")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .fill(p.map_bg)
            .clip_soft(0.0)
            .on_layout(|s: &mut AppState, r: [f32; 4]| {
                let size = (r[2].round().max(4.0) as u32, r[3].round().max(4.0) as u32);
                let ws = s.active_ws_mut();
                if ws.map_size != size {
                    ws.map_size = size;
                    { let d = s.last_system_dark.get(); s.rerender_treemaps(d); }
                }
            })
            .on_pointer_move_local(|s: &mut AppState, ev, _| {
                let ws = s.active_ws_mut();
                if let Some(tm) = &ws.treemap {
                    let lx = ev.x * (tm.width as f32 / ev.w.max(1.0));
                    let ly = ev.y * (tm.height as f32 / ev.h.max(1.0));
                    let found = tm.leaves.iter().rposition(|leaf| {
                        lx >= leaf.x0 && lx < leaf.x1 && ly >= leaf.y0 && ly < leaf.y1
                    });
                    ws.treemap_hover = found;
                }
            })
            .on_press(|s: &mut AppState| {
                let target = s
                    .active_ws()
                    .treemap_hover
                    .and_then(|i| s.active_ws().treemap.as_ref()?.leaves.get(i))
                    .map(|l| l.dir_id);
                if let Some(dir_id) = target {
                    go_to(s, dir_id);
                }
            })
            .child(el().w_full().h_full().pixels(&tm.pixels));

        let band_text = if p.dark {
            Color { r: 0.82, g: 0.83, b: 0.85, a: 1.0 }
        } else {
            Color { r: 0.012, g: 0.013, b: 0.015, a: 1.0 }
        };
        let shadow = Color { r: 0.0, g: 0.0, b: 0.0, a: 0.62 };
        for (i, l) in tm.labels.iter().take(80).enumerate() {
            let w = l.w.max(20.0);
            if l.is_file {
                canvas_box = canvas_box.child(
                    text(l.text.clone())
                        .font(fs(11.0))
                        .color(shadow)
                        .w(w)
                        .truncate()
                        .absolute(l.x + 1.0, l.y + 1.0),
                );
            }
            canvas_box = canvas_box.child(
                text(l.text.clone())
                    .key(format!("tml-{i}"))
                    .font(fs(11.0))
                    .color(if l.is_file { Color::WHITE } else { band_text })
                    .w(w)
                    .truncate()
                    .absolute(l.x, l.y),
            );
        }
        if let Some(hidx) = ws.treemap_hover {
            if let Some(leaf) = tm.leaves.get(hidx) {
                canvas_box = canvas_box.child(
                    el().size((leaf.x1 - leaf.x0).max(2.0), (leaf.y1 - leaf.y0).max(2.0))
                        .border(2.0, Color::WHITE)
                        .absolute(leaf.x0, leaf.y0),
                );
            }
        }
        canvas_box
    } else {
        el().w_full().grow(1.0).fill(p.map_bg)
    };

    panel(p).grow(1.0).min_h(160.0).child(head).child(rule(p)).child(map_body)
}

pub fn view(s: &AppState, p: Palette) -> El {
    let ws = s.active_ws();
    let content = if ws.cleanup_open {
        cleanup_panel(s, p)
    } else if ws.search_open {
        search_panel(s, p)
    } else {
        folder_listing(s, p)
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
            let ws = s.active_ws_mut();
            if (ws.storage_h - r[3]).abs() > 0.5 {
                ws.storage_h = r[3];
            }
        })
        .child(toolbar(s, p));

    if ws.tree.is_none() {
        // Before a scan the list area holds the welcome text and there is no map.
        return root.child(el().w_full().grow(1.0).min_h(0.0).child(content));
    }

    // The list takes the saved share of the space under the toolbar, as the page's --list.
    let avail = if ws.storage_h > 0.0 { ws.storage_h - TOOLBAR_H - 14.0 - SPLITTER_H } else { 700.0 };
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
            let ws = s.active_ws();
            let avail = (ws.storage_h - TOOLBAR_H - 14.0 - SPLITTER_H).max(1.0);
            if d.phase == Phase::Down {
                d.data = s.settings.split;
            }
            let split = (d.data + d.dy / avail).clamp(0.15, 0.85);
            s.settings.split = split;
            if d.phase == Phase::Up {
                s.save_prefs();
            }
        })
        .child(el().w(36.0).h(3.0).radius(2.0).fill(p.border_strong));

    root = root
        .child(panel(p).h(list_h).child(content))
        .child(splitter)
        .child(treemap_section(s, p));
    root
}
