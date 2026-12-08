//! The Storage view's confirmation dialog, as `#confirm` in the Go page: a title, a text,
//! a box naming what is affected (the file, the items to clear) and Cancel / confirm.

use crate::theme::{self, Palette};
use crate::ui::state::AppState;
use crate::ui::storage_state::{self as st, StorageConfirm};
use crate::ui::{fs, fs_bold, fs_medium, h_div, icons};
use rune::{Color, El, ScrollSpec, col, el, row, text};

fn backdrop(child: El, p: Palette) -> El {
    let mut c = if p.dark { Color::BLACK } else { theme::hex_color("#18181e") };
    c.a = if p.dark { 0.58 } else { 0.28 };
    el().w_full().h_full().absolute(0.0, 0.0).center().fill(c).child(child)
}

/// The dialog, or `None` when nothing is being asked.
pub fn view(s: &AppState, p: Palette) -> Option<El> {
    let c: &StorageConfirm = s.storage_ui.confirm.as_ref()?;
    let shield = el()
        .size(34.0, 34.0)
        .center()
        .radius(9.0)
        .fill(p.error_surface)
        .child(icons::shield_alert(19.0, p.error_fg));
    let mut body = col()
        .w_full()
        .pt(20.0)
        .px(20.0)
        .pb(18.0)
        .gap(12.0)
        .child(shield)
        .child(text(c.title.clone()).font(fs_medium(16.0)).color(p.text).w_full().wrap());
    if !c.text.is_empty() {
        body = body.child(text(c.text.clone()).font(fs(13.0)).color(p.text_muted).w_full().wrap());
    }
    if !c.detail.is_empty() {
        let mut lines = col().w_full().gap(2.0);
        for line in c.detail.lines().take(40) {
            lines = lines.child(text(line.to_string()).font(fs(12.0).mono()).color(p.text).w_full().wrap());
        }
        body = body.child(
            col()
                .key("storage-confirm-detail")
                .w_full()
                .gap(4.0)
                .padding(10.0)
                .radius(7.0)
                .fill(p.surface)
                .border(1.0, p.border)
                .child(text(c.detail_label.clone()).font(fs(11.5)).color(p.text_muted))
                .child(lines.scroll(ScrollSpec::default()).max_h(160.0)),
        );
    }
    let shadow = Color { r: 0.0, g: 0.0, b: 0.0, a: if p.dark { 0.5 } else { 0.14 } };
    let ok = c.ok.clone();
    let panel = col()
        .key("storage-confirm")
        .role("alertdialog")
        .label(c.title.clone())
        .w(460.0)
        .radius(12.0)
        .fill(p.surface_overlay)
        .border(1.0, p.border_strong)
        .shadow(18.0, 48.0, shadow)
        .clip_rounded(12.0)
        .on_press(|_: &mut AppState| {})
        .child(body)
        .child(h_div(p.border))
        .child(
            row()
                .w_full()
                .px(20.0)
                .py(12.0)
                .justify_end()
                .gap(8.0)
                .fill(p.surface)
                .child(
                    row()
                        .key("storage-confirm-cancel")
                        .role("button")
                        .label("Cancel")
                        .focusable(true)
                        .h(30.0)
                        .px(12.0)
                        .center()
                        .radius(6.0)
                        .fill(p.surface)
                        .border(1.0, p.border_strong)
                        .hover(p.hover)
                        .on_press(st::confirm_cancel)
                        .child(text("Cancel").font(fs_medium(12.5)).color(p.text)),
                )
                .child(
                    row()
                        .key("storage-confirm-ok")
                        .role("button")
                        .label(ok.clone())
                        .focusable(true)
                        .h(30.0)
                        .px(12.0)
                        .center()
                        .radius(6.0)
                        .fill(p.error)
                        .on_press(st::confirm_ok)
                        .child(text(ok).font(fs_bold(12.5)).color(Color::WHITE)),
                ),
        );
    Some(backdrop(panel, p).on_press(st::confirm_cancel).on_escape(|s: &mut AppState, _| st::confirm_cancel(s)))
}
