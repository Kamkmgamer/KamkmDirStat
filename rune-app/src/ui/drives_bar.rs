//! The every-drive parts of the Files view: the bar under the filters, which says how each
//! drive's index is doing and holds the indexer's buttons (Go: `#driveBar`), and the result
//! rows of a drive search. State and logic are in `drives_state`.
//!
//! Each drive is stated in plain text ("C: live", "D: indexing · 318,442"), with its details in
//! a tooltip, as Go's chip titles have them.

use crate::backend::open::file_manager_name;
use crate::backend::search::Hit;
use crate::format::format_bytes;
use crate::theme::Palette;
use crate::ui::drives_state as ds;
use crate::ui::icons;
use crate::ui::state::AppState;
use crate::ui::storage::{C_ACT, C_SIZE, C_WHERE, ROW_H, btn_sm, icon_btn, item_icon, marked_name, row_fill};
use crate::ui::storage_state::{FindScope, StorageWs, sw, sw_mut};
use crate::ui::{fs, fs_medium};
use rune::{Align, Color, El, PointerPress, Tx, col, row, text};

/// The bar, while the Files view searches every drive.
pub fn view(s: &AppState, p: Palette) -> Option<El> {
    let w = sw(s);
    if !w.files_mode || w.scope != FindScope::Drives || !ds::available() {
        return None;
    }
    let now = chrono::Utc::now().timestamp_millis();
    let mut drives = row().gap(14.0).center_y().min_w(0.0);
    let mut hint = String::new();
    let mut buttons = row().gap(6.0).center_y();
    match &s.drives_ui.status {
        Some(st) if !st.drives.is_empty() => {
            for d in &st.drives {
                let name = ds::drive_name(d);
                let error = d.state == "error";
                let refreshable = ds::can_refresh_drive(d);
                let root = d.root.clone();
                let mut item = row()
                    .key(format!("drive:{name}"))
                    .label(ds::drive_details(d))
                    .help(ds::drive_details(d))
                    .gap(5.0)
                    .px(4.0)
                    .h(22.0)
                    .center_y()
                    .radius(4.0)
                    .child(text(name.clone()).font(fs_medium(12.0)).color(p.text))
                    .child(text(ds::drive_note(d, now)).font(fs(12.0)).color(if error { p.error_fg } else { p.text_muted }));
                if refreshable {
                    item = item
                        .role("button")
                        .help(format!("{} · click to read its folders again", ds::drive_details(d)))
                        .focusable(true)
                        .hover(p.hover)
                        .on_press(move |s: &mut AppState| ds::refresh_drive(s, &root));
                }
                drives = drives.child(item);
            }
            hint = ds::hint(st);
            if ds::can_refresh(st) {
                buttons = buttons.child(
                    btn_sm("drive-refresh", None, "Refresh", false, p)
                        .help("Read the folders of drives without a live index again")
                        .on_press(ds::refresh_all),
                );
            }
            if ds::offers_admin(st) {
                buttons = buttons.child(btn_sm("drive-admin", None, "Restart as administrator", false, p).on_press(ds::ask_admin));
            }
            if ds::offers_service(st) {
                buttons = buttons.child(btn_sm("drive-service", None, ds::service_label(st), false, p).on_press(ds::ask_service));
            }
            if ds::offers_remove(st) {
                buttons = buttons.child(
                    row()
                        .key("drive-remove")
                        .role("button")
                        .label("Remove background indexer")
                        .focusable(true)
                        .h(26.0)
                        .px(9.0)
                        .center_y()
                        .radius(6.0)
                        .hover(p.hover)
                        .on_press(ds::ask_remove)
                        .child(text("Remove background indexer").font(fs_medium(12.0)).color(p.text_muted)),
                );
            }
        }
        _ => {
            drives = drives.child(text("Looking for drives…").font(fs(12.0)).color(p.text_muted));
        }
    }
    let mut left = col().grow(1.0).min_w(0.0).gap(3.0).child(drives);
    if !hint.is_empty() {
        left = left.child(text(hint.clone()).font(fs(11.5)).color(p.text_faint).truncate().help_when_truncated(hint));
    }
    Some(
        row()
            .key("drive-bar")
            .w_full()
            .px(10.0)
            .py(7.0)
            .gap(12.0)
            .center_y()
            .fill(p.surface_raised)
            .child(left)
            .child(buttons),
    )
}

/// A result of a drive search (Go: `renderHits` with `drives`). A drive index does not add
/// up folders, so their size is not shown; there is no map to outline.
pub fn hit_row(stw: &StorageWs, i: usize, h: &Hit, p: Palette) -> El {
    let selected = stw.search_selected == Some(i);
    let show_label = format!("Show in {}", file_manager_name());
    let show = icon_btn(&format!("hit-show-{i}"), &format!("{show_label}: {}", h.name), icons::search(14.0, p.text_muted), 24.0, true, p)
        .on_press(move |s: &mut AppState| ds::reveal(s, i));
    let size = if h.dir { String::new() } else { format_bytes(h.size.max(0) as u64) };
    row()
        .key(crate::ui::storage_state::hit_key(i))
        .role("row")
        .label(h.name.clone())
        .w_full()
        .h(ROW_H - 1.0)
        .px(12.0)
        .gap(12.0)
        .center_y()
        .fill(if selected { row_fill(true, false, p) } else { Color::TRANSPARENT })
        .hover(p.hover)
        .on_press(move |s: &mut AppState| sw_mut(s).search_selected = Some(i))
        .on_double_press(move |s: &mut AppState| {
            sw_mut(s).search_selected = Some(i);
            ds::open_selected(s);
        })
        .on_secondary_press(move |s: &mut AppState, at: PointerPress, tx: &mut Tx| ds::show_menu(s, i, at, tx))
        .child(
            row()
                .grow(1.0)
                .min_w(0.0)
                .gap(9.0)
                .center_y()
                .child(item_icon(h.dir, &h.name, None, p))
                .child(marked_name(&h.name, &h.matched, p)),
        )
        .child(text(h.path.clone()).font(fs(12.0)).color(p.text_muted).w(C_WHERE).truncate_head())
        .child(text(size).font(fs(13.0)).color(p.text).w(C_SIZE).align(Align::End))
        .child(row().w(C_ACT).justify_end().child(show))
}
