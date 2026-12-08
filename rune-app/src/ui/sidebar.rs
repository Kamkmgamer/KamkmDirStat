//! Left connection & scan panel: This PC (grouped drives + folder) and SSH server tabs.

use crate::backend::drives;
use crate::format::format_bytes;
use crate::theme::Palette;
use crate::ui::icons;
use crate::ui::storage_state;
use crate::ui::state::{AppState, MachineTab};
use crate::ui::{fs, fs_bold, fs_medium, h_div};
use rune::{Color, El, ScrollSpec, col, el, row, text, text_input};

fn machine_segment(s: &AppState, p: Palette) -> El {
    let local_active = s.machine_tab == MachineTab::Local;
    let seg_btn = |label: &str, tab: MachineTab, active: bool, icon: El| {
        row()
            .key(format!("machine-{label}"))
            .role("tab")
            .checked(active)
            .focusable(true)
            .grow(1.0)
            .h(28.0)
            .gap(7.0)
            .center()
            .radius(6.0)
            .fill(if active { p.surface_overlay } else { Color::TRANSPARENT })
            .border(1.0, if active { p.border_strong } else { Color::TRANSPARENT })
            .hover(p.hover)
            .on_press(move |s: &mut AppState| s.machine_tab = tab)
            .child(icon)
            .child(
                text(label)
                    .font(if active { fs_medium(12.5) } else { fs(12.5) })
                    .color(if active { p.text } else { p.text_muted }),
            )
    };

    row()
        .w_full()
        .padding(2.0)
        .gap(2.0)
        .radius(8.0)
        .fill(p.surface_raised)
        .border(1.0, p.border)
        .child(seg_btn(
            "This PC",
            MachineTab::Local,
            local_active,
            icons::pc(15.0, if local_active { p.text } else { p.text_muted }),
        ))
        .child(seg_btn(
            "SSH server",
            MachineTab::Remote,
            !local_active,
            icons::server(15.0, if !local_active { p.text } else { p.text_muted }),
        ))
}

fn action_btn(key: &str, label: &str, icon: Option<El>, primary: bool, danger: bool, p: Palette) -> El {
    let bg = if danger {
        p.error
    } else if primary {
        p.accent
    } else {
        p.surface
    };
    let fg = if danger || primary { p.accent_fg } else { p.text };
    let mut r = row()
        .key(key.to_string())
        .role("button")
        .label(label)
        .focusable(true)
        .w_full()
        .h(34.0)
        .gap(7.0)
        .center()
        .radius(6.0)
        .fill(bg)
        .border(1.0, if primary || danger { Color::TRANSPARENT } else { p.border_strong })
        .hover(if primary { p.accent_hover } else { p.hover });
    if let Some(ic) = icon {
        r = r.child(ic);
    }
    r.child(
        text(label)
            .font(if primary { fs_bold(12.5) } else { fs_medium(12.5) })
            .color(fg),
    )
}

fn local_panel(s: &AppState, p: Palette) -> El {
    let header = row()
        .w_full()
        .justify_between()
        .center_y()
        .child(text("Drives").font(fs_bold(12.0)).color(p.text))
        .child(
            row()
                .gap(10.0)
                .child(
                    text("All")
                        .font(fs(12.0))
                        .color(p.accent_text)
                        .on_press(|s: &mut AppState| {
                            for d in &mut s.drives {
                                d.selected = true;
                            }
                        }),
                )
                .child(
                    text("None")
                        .font(fs(12.0))
                        .color(p.accent_text)
                        .on_press(|s: &mut AppState| {
                            for d in &mut s.drives {
                                d.selected = false;
                            }
                        }),
                )
                .child(
                    text("Refresh")
                        .font(fs(12.0))
                        .color(p.accent_text)
                        .on_press(|s: &mut AppState| s.refresh_drives()),
                ),
        );

    let mut drive_rows = col().w_full();
    for (idx, d) in s.drives.iter().enumerate() {
        if idx > 0 {
            drive_rows = drive_rows.child(h_div(p.border));
        }
        let used_frac = if d.total > 0 {
            (d.used as f32 / d.total as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let short_path = d.path.trim_end_matches('\\');
        let title = if d.label.is_empty() {
            short_path.to_string()
        } else {
            format!("{short_path} {}", d.label)
        };
        let free_text = format!("{} free", format_bytes(d.free));
        let (free_col, bar_col) = if used_frac >= 0.95 {
            (p.error_fg, p.error)
        } else if used_frac >= 0.90 {
            (p.warning_fg, p.warning)
        } else {
            (p.text_muted, p.chart1)
        };

        let mut check = el()
            .size(16.0, 16.0)
            .radius(4.0)
            .center()
            .fill(if d.selected { p.accent } else { p.input_bg })
            .border(1.0, if d.selected { p.accent } else { p.border_strong });
        if d.selected {
            check = check.child(icons::check(12.0, p.accent_fg));
        }

        let mut name_row = row().gap(6.0).center_y().grow(1.0).min_w(0.0).child(
            text(title)
                .font(fs_bold(12.5))
                .color(p.text)
                .truncate(),
        );
        if matches!(d.kind, drives::DriveKind::Removable) {
            name_row = name_row.child(text("Removable").font(fs(11.0)).color(p.text_faint));
        }

        let bar = row()
            .w_full()
            .h(4.0)
            .radius(2.0)
            .fill(p.border)
            .clip_rounded(2.0)
            .child(el().grow(used_frac.max(0.001)).h_full().radius(2.0).fill(bar_col))
            .child(el().grow((1.0 - used_frac).max(0.001)).h_full());

        let item = row()
            .key(format!("drive-{idx}"))
            .w_full()
            .px(12.0)
            .py(9.0)
            .gap(10.0)
            .hover(p.hover)
            .on_press(move |s: &mut AppState| {
                if let Some(drv) = s.drives.get_mut(idx) {
                    drv.selected = !drv.selected;
                }
            })
            .child(el().pt(1.0).child(check))
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(6.0)
                    .child(
                        row()
                            .w_full()
                            .gap(8.0)
                            .center_y()
                            .child(name_row)
                            .child(text(free_text).font(fs(11.5)).color(free_col)),
                    )
                    .child(bar),
            );
        drive_rows = drive_rows.child(item);
    }

    let drives_card = col()
        .w_full()
        .radius(9.0)
        .fill(p.surface)
        .border(1.0, p.border)
        .clip_rounded(9.0)
        .child(drive_rows);

    let folder_section = col()
        .w_full()
        .gap(6.0)
        .child(text("Or one folder").font(fs(12.0)).color(p.text_muted))
        .child(
            row()
                .w_full()
                .h(32.0)
                .px(9.0)
                .gap(8.0)
                .center_y()
                .radius(6.0)
                .fill(p.input_bg)
                .border(1.0, p.input)
                .child(icons::folder(15.0, p.text_faint))
                .child(
                    text_input(&s.local_folder_edit, fs(12.0))
                        .key("input-local-folder")
                        .label("Folder path to scan")
                        .single_line()
                        .w_full()
                        .placeholder("C:\\Users\\you\\Downloads", p.text_faint)
                        .color(p.text)
                        .on_edit(|s: &mut AppState| &mut s.local_folder_edit),
                ),
        );

    let mut actions = col().w_full().gap(8.0);
    if s.local.scanning {
        // The scan's progress: a bar (sized by the drives' used space when known), the
        // counts and the folder being read, as the Go page's scan card.
        if let Some(snap) = s.local.scan_progress.as_ref().map(|p| p.snapshot_full()) {
            let (status, pc) = storage_state::scan_status_text(&snap, s.local.storage.cancelling);
            let mut prog = col()
                .key("local-scan-progress")
                .w_full()
                .gap(6.0)
                .child(crate::ui::storage::progress_bar(pc, 264.0, p))
                // The first line of the status ("Scanning · 40%"); the counts follow in full.
                .child(text(status.lines().next().unwrap_or_default().to_string()).font(fs_medium(12.0)).color(p.text))
                .child(text(storage_state::scan_detail_text(&snap)).font(fs(11.5)).color(p.text_muted).w_full().wrap());
            if !snap.current_path.is_empty() {
                prog = prog.child(text(snap.current_path.clone()).font(fs(11.0)).color(p.text_faint).w_full().truncate_head());
            }
            actions = actions.child(prog);
        }
        actions = actions.child(
            action_btn("btn-cancel-local", "Cancel scan", None, false, true, p)
                .on_press(|s: &mut AppState| s.cancel_active_scan()),
        );
    } else {
        actions = actions.child(
            action_btn(
                "btn-scan-local",
                "Scan",
                Some(icons::scan(15.0, p.accent_fg)),
                true,
                false,
                p,
            )
            .on_press(|s: &mut AppState| {
                s.start_local_scan();
            }),
        );
    }

    if cfg!(windows) && !s.is_elevated {
        actions = actions.child(
            action_btn(
                "btn-elevate",
                "Restart as administrator",
                Some(icons::shield(15.0, p.text_muted)),
                false,
                false,
                p,
            )
            .on_press(storage_state::ask_restart_admin),
        );
    }

    col()
        .w_full()
        .gap(14.0)
        .child(col().w_full().gap(8.0).child(header).child(drives_card))
        .child(folder_section)
        .child(actions)
}

fn remote_panel(s: &AppState, p: Palette) -> El {
    let field_box = |label: &str, icon: El, input: El| {
        col()
            .w_full()
            .gap(6.0)
            .child(text(label).font(fs(12.0)).color(p.text_muted))
            .child(
                row()
                    .w_full()
                    .h(32.0)
                    .px(9.0)
                    .gap(8.0)
                    .center_y()
                    .radius(6.0)
                    .fill(p.input_bg)
                    .border(1.0, p.input)
                    .child(icon)
                    .child(input),
            )
    };

    let host_input = text_input(&s.ssh_host_edit, fs(12.0))
        .key("input-ssh-host")
        .label("SSH host")
        .single_line()
        .w_full()
        .placeholder("SSH alias or hostname", p.text_faint)
        .color(p.text)
        .on_edit(|s: &mut AppState| &mut s.ssh_host_edit);
    let user_input = text_input(&s.ssh_user_edit, fs(12.0))
        .key("input-ssh-user")
        .label("SSH username")
        .single_line()
        .w_full()
        .placeholder("From ~/.ssh/config", p.text_faint)
        .color(p.text)
        .on_edit(|s: &mut AppState| &mut s.ssh_user_edit);
    let path_input = text_input(&s.ssh_path_edit, fs(12.0))
        .key("input-ssh-path")
        .label("Remote folder path")
        .single_line()
        .w_full()
        .placeholder("/", p.text_faint)
        .color(p.text)
        .on_edit(|s: &mut AppState| &mut s.ssh_path_edit);

    let toggle = |key: &str, label: &str, sub: &str, on: bool, on_click: fn(&mut AppState)| {
        row()
            .key(key.to_string())
            .w_full()
            .gap(10.0)
            .on_press(on_click)
            .child(
                el().size(28.0, 16.0)
                    .radius(8.0)
                    .fill(if on { p.accent } else { p.border_strong })
                    .child(
                        el().size(12.0, 12.0)
                            .radius(6.0)
                            .fill(p.accent_fg)
                            .absolute(if on { 14.0 } else { 2.0 }, 2.0),
                    ),
            )
            .child(
                col()
                    .grow(1.0)
                    .gap(1.0)
                    .child(text(label).font(fs_medium(12.5)).color(p.text))
                    .child(text(sub).font(fs(11.0)).color(p.text_muted)),
            )
    };

    let mut actions = col().w_full().gap(8.0);
    if s.remote.scanning {
        actions = actions.child(
            action_btn("btn-cancel-remote", "Cancel scan", None, false, true, p)
                .on_press(|s: &mut AppState| s.cancel_active_scan()),
        );
    } else {
        actions = actions.child(
            action_btn(
                "btn-scan-remote",
                "Connect & scan files",
                Some(icons::scan(15.0, p.accent_fg)),
                true,
                false,
                p,
            )
            .on_press(|s: &mut AppState| s.start_remote_scan(true)),
        );
    }
    actions = actions.child(
        action_btn(
            "btn-mon-remote",
            if s.remote.monitor_running {
                "Stop server monitor"
            } else {
                "Monitor server activity"
            },
            Some(icons::pulse(15.0, p.text_muted)),
            false,
            false,
            p,
        )
        .on_press(|s: &mut AppState| {
            if s.remote.monitor_running {
                s.remote.monitor_running = false;
            } else {
                s.start_remote_monitor();
            }
        }),
    );

    col()
        .w_full()
        .gap(12.0)
        .child(text("Server").font(fs_bold(12.0)).color(p.text))
        .child(field_box("Host", icons::server(15.0, p.text_faint), host_input))
        .child(field_box("Username (optional)", icons::pc(15.0, p.text_faint), user_input))
        .child(field_box("Remote folder", icons::folder(15.0, p.text_faint), path_input))
        .child(toggle(
            "ssh-xdev",
            "Stay on this file system",
            "Skip /proc, /sys and other mounts",
            s.ssh.stay_on_fs,
            |s| s.ssh.stay_on_fs = !s.ssh.stay_on_fs,
        ))
        .child(toggle(
            "ssh-fast",
            "Fast server scan",
            "Uses native helper or GNU find over SSH",
            s.ssh.fast_helper,
            |s| s.ssh.fast_helper = !s.ssh.fast_helper,
        ))
        .child(actions)
}

pub fn view(s: &AppState, p: Palette) -> El {
    let ws = s.active_ws();
    let (dot_col, status_msg, status_col) = if let Some(err) = &ws.scan_error {
        (p.error, err.clone(), p.error_fg)
    } else if ws.scanning {
        (p.accent_text, ws.scan_status.clone(), p.text_muted)
    } else if !ws.scan_status.is_empty() {
        (p.success, ws.scan_status.clone(), p.text_muted)
    } else {
        (p.success, "Ready".to_string(), p.text_muted)
    };

    let status_row = row()
        .w_full()
        .gap(9.0)
        .center_y()
        .child(el().size(7.0, 7.0).radius(3.5).fill(dot_col))
        .child(text(status_msg).font(fs(12.5)).color(status_col));

    let privacy = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(icons::lock(14.0, p.text_faint))
        .child(
            text("Nothing is uploaded or remembered")
                .font(fs(11.5))
                .color(p.text_faint),
        );

    let top = col()
        .w_full()
        .gap(18.0)
        .child(machine_segment(s, p))
        .child(match s.machine_tab {
            MachineTab::Local => local_panel(s, p),
            MachineTab::Remote => remote_panel(s, p),
        })
        .child(status_row);

    col()
        .w(296.0)
        .h_full()
        .min_h(0.0)
        .padding(16.0)
        .gap(16.0)
        .fill(p.chrome)
        .child(top.scroll(ScrollSpec::default()).grow(1.0).min_h(0.0))
        .child(privacy)
}
