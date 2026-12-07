//! Top navigation bar with integrated window titlebar, brand mark, icon view switcher
//! (Activity, Storage, History, Events), appearance icon trigger, and sidebar toggle.

use crate::theme::Palette;
use crate::ui::icons;
use crate::ui::state::{AppState, ViewTab};
use crate::ui::{fs, fs_medium};
use rune::{ChromeInsets, Color, El, el, row, text};

fn nav_tab(label: &str, tab: ViewTab, active: bool, live: bool, icon: El, p: Palette) -> El {
    let key = format!("tab-{label}");
    let mut r = row()
        .key(key)
        .role("tab")
        .label(label)
        .checked(active)
        .focusable(true)
        .h(30.0)
        .px(11.0)
        .gap(7.0)
        .center_y()
        .radius(6.0)
        .fill(if active { p.surface_raised } else { Color::TRANSPARENT })
        .border(1.0, if active { p.border } else { Color::TRANSPARENT })
        .hover(p.hover)
        .on_press(move |s: &mut AppState| {
            s.active_tab = tab;
        })
        .child(icon)
        .child(
            text(label)
                .font(if active { fs_medium(12.5) } else { fs(12.5) })
                .color(if active { p.text } else { p.text_muted }),
        );
    if live {
        r = r.child(el().size(6.0, 6.0).radius(3.0).fill(p.success));
    }
    r
}

pub fn view(s: &AppState, p: Palette, insets: ChromeInsets) -> El {
    let ic_col = |active: bool| if active { p.text_muted } else { p.text_faint };
    let act_active = s.active_tab == ViewTab::Activity;
    let sto_active = s.active_tab == ViewTab::Storage;
    let his_active = s.active_tab == ViewTab::History;
    let evt_active = s.active_tab == ViewTab::Events;
    let live = s.active_ws().monitor_running;

    let tabs = row()
        .gap(2.0)
        .center_y()
        .child(nav_tab(
            "Activity",
            ViewTab::Activity,
            act_active,
            live,
            icons::pulse(15.0, ic_col(act_active)),
            p,
        ))
        .child(nav_tab(
            "Storage",
            ViewTab::Storage,
            sto_active,
            false,
            icons::drive(15.0, ic_col(sto_active)),
            p,
        ))
        .child(nav_tab(
            "History",
            ViewTab::History,
            his_active,
            false,
            icons::history(15.0, ic_col(his_active)),
            p,
        ))
        .child(nav_tab(
            "Events",
            ViewTab::Events,
            evt_active,
            false,
            icons::alert(15.0, ic_col(evt_active)),
            p,
        ));

    let theme_btn = row()
        .key("btn-appearance")
        .role("button")
        .label("Appearance")
        .focusable(true)
        .size(30.0, 30.0)
        .center()
        .radius(6.0)
        .fill(if s.appearance_open { p.hover } else { Color::TRANSPARENT })
        .hover(p.hover)
        .on_press(|s: &mut AppState| s.appearance_open = !s.appearance_open)
        .child(icons::theme(15.0, p.text_muted));

    let side_btn = row()
        .key("btn-sidebar")
        .role("button")
        .label("Toggle connection panel")
        .focusable(true)
        .size(30.0, 30.0)
        .center()
        .radius(6.0)
        .fill(Color::TRANSPARENT)
        .hover(p.hover)
        .on_press(|s: &mut AppState| {
            s.settings.sidebar_open = !s.settings.sidebar_open;
            s.save_prefs();
        })
        .child(icons::panel(15.0, p.text_muted));

    let mut bar = row()
        .w_full()
        .h(44.0)
        .gap(6.0)
        .center_y()
        .fill(p.chrome)
        .window_drag();

    if insets.leading > 0.0 {
        bar = bar.child(el().w(insets.leading));
    }

    bar = bar
        .child(
            row()
                .pl(14.0)
                .pr(10.0)
                .center_y()
                .label("KamkmDirStat")
                .child(icons::logo_mark()),
        )
        .child(tabs)
        .child(el().grow(1.0).h_full().window_drag())
        .child(
            row()
                .gap(2.0)
                .pr(if insets.trailing > 0.0 { 6.0 } else { 10.0 })
                .center_y()
                .child(theme_btn)
                .child(side_btn),
        );

    if insets.trailing > 0.0 {
        bar = bar.child(el().w(insets.trailing));
    }

    bar
}
