//! The confirmation dialog for monitor actions (End, Force end, Free cache), with the process
//! details and, when the account needs it, a sudo password field used for that one action
//! (the original's `#confirm` form with `#sudoField`). Also the toast in the window's corner.

use crate::theme::{self, Palette};
use crate::ui::activity_state::MonitorConfirm;
use crate::ui::state::AppState;
use crate::ui::{fs, fs_bold, fs_medium, h_div, icons};
use rune::{Color, El, ScrollSpec, col, el, row, text, text_input};

fn backdrop(child: El, p: Palette) -> El {
    let mut c = if p.dark { Color::BLACK } else { theme::hex_color("#18181e") };
    c.a = if p.dark { 0.58 } else { 0.28 };
    el().w_full().h_full().absolute(0.0, 0.0).center().fill(c).child(child)
}

fn btn(key: &str, label: &str, primary: bool, p: Palette) -> El {
    let b = row()
        .key(key.to_string())
        .role("button")
        .label(label)
        .focusable(true)
        .h(30.0)
        .px(12.0)
        .center()
        .radius(6.0);
    if primary {
        b.fill(p.error).hover(p.error_fg).child(text(label).font(fs_bold(12.5)).color(Color::WHITE))
    } else {
        b.border(1.0, p.border_strong).hover(p.hover).child(text(label).font(fs_medium(12.5)).color(p.text))
    }
}

pub fn view(s: &AppState, c: &MonitorConfirm, p: Palette, (width, height): (f32, f32)) -> El {
    let shield = el().size(34.0, 34.0).center().radius(9.0).fill(p.error_surface).child(icons::shield_alert(19.0, p.error_fg));
    let mut body = col()
        .w_full()
        .pt(20.0)
        .px(20.0)
        .pb(18.0)
        .gap(12.0)
        .child(shield)
        .child(text(c.title.clone()).font(fs_medium(16.0)).color(p.text).w_full().wrap_anywhere())
        .child(text(c.text.clone()).font(fs(13.0)).color(p.text_muted).w_full().wrap_anywhere());
    if let Some(detail) = &c.detail {
        body = body.child(
            col()
                .key("monitor-confirm-detail")
                .w_full()
                .gap(4.0)
                .padding(10.0)
                .radius(6.0)
                .fill(p.surface_raised)
                .border(1.0, p.border)
                .child(text(c.detail_label).font(fs_medium(11.5)).color(p.text_faint))
                .child(
                    col().key("monitor-detail-scroll").w_full().max_h(160.0).scroll(ScrollSpec::default())
                        .child(text(detail.clone()).key("monitor-detail-text").font(fs(12.0))
                            .color(p.text).w_full().wrap_anywhere().selectable(true)),
                ),
        );
    }
    if c.password {
        body = body.child(
            col()
                .key("sudo-field")
                .w_full()
                .gap(6.0)
                .child(text(c.password_label.clone()).font(fs_medium(12.0)).color(p.text).w_full().wrap_anywhere())
                .child(
                    row().w_full().h(30.0).px(8.0).center_y().radius(6.0).fill(p.input_bg).border(1.0, p.input).child(
                        text_input(&s.act.password, fs(12.5))
                            .key("sudo-password")
                            .label(c.password_label.clone())
                            .single_line()
                            .secure()
                            .w_full()
                            .color(p.text)
                            .on_edit(|s: &mut AppState| &mut s.act.password)
                            .on_submit(|s: &mut AppState, _| s.confirm_monitor_action()),
                    ),
                )
                .child(text("Used for this action only; not saved.").font(fs(11.5)).color(p.text_faint).w_full().wrap()),
        );
    }
    let shadow = Color { r: 0.0, g: 0.0, b: 0.0, a: if p.dark { 0.5 } else { 0.14 } };
    let panel = col()
        .key("monitor-confirm")
        .role("alertdialog")
        .w((width - 24.0).clamp(1.0, 470.0))
        .radius(12.0)
        .fill(p.surface_overlay)
        .border(1.0, p.border_strong)
        .shadow(18.0, 48.0, shadow)
        .clip_rounded(12.0)
        .on_press(|_: &mut AppState| {})
        // Keep the action bar visible even on short windows with a password prompt.
        .child(col().key("monitor-confirm-body").w_full().max_h((height - 80.0).max(1.0))
            .scroll(ScrollSpec::default()).child(body))
        .child(h_div(p.border))
        .child(
            row()
                .w_full()
                .px(20.0)
                .py(12.0)
                .justify_end()
                .gap(8.0)
                .fill(p.surface)
                .child(btn("monitor-confirm-cancel", "Cancel", false, p).on_press(|s: &mut AppState| s.cancel_monitor_confirm()))
                .child(btn("monitor-confirm-ok", c.ok_label, true, p).on_press(|s: &mut AppState| s.confirm_monitor_action())),
        );
    backdrop(panel, p)
        .key("monitor-confirm-backdrop")
        .on_press(|s: &mut AppState| s.cancel_monitor_confirm())
        .on_escape(|s: &mut AppState, _| s.cancel_monitor_confirm())
}

/// The toast: a title, an optional second line and a close button, bottom right.
pub fn toast(s: &AppState, p: Palette) -> Option<El> {
    let t = s.hist.toast.as_ref()?;
    let mut lines = col().grow(1.0).min_w(0.0).gap(2.0).child(
        text(t.title.clone()).font(fs_medium(12.5)).color(if t.error { p.error_fg } else { p.text }).w_full().wrap(),
    );
    if !t.sub.is_empty() {
        lines = lines.child(text(t.sub.clone()).font(fs(11.5)).color(p.text_muted).w_full().wrap());
    }
    let shadow = Color { r: 0.0, g: 0.0, b: 0.0, a: if p.dark { 0.45 } else { 0.14 } };
    let card = row()
        .key("toast")
        .role("status")
        .w(360.0)
        .pl(14.0)
        .pr(6.0)
        .py(10.0)
        .gap(8.0)
        .radius(9.0)
        .fill(p.surface_overlay)
        .border(1.0, if t.error { p.error } else { p.border_strong })
        .shadow(8.0, 24.0, shadow)
        .child(lines)
        .child(
            row()
                .key("toast-close")
                .role("button")
                .label("Dismiss")
                .focusable(true)
                .size(24.0, 24.0)
                .center()
                .radius(5.0)
                .hover(p.hover)
                .on_press(|s: &mut AppState| s.hist.toast = None)
                .child(icons::x(13.0, p.text_muted)),
        );
    // A full-window layer that lets presses through everywhere but the card.
    Some(col().absolute(0.0, 0.0).w_full().h_full().justify_end().items_end().pr(16.0).pb(40.0).child(card))
}
