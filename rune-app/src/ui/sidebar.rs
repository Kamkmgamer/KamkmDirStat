//! Left connection & scan panel: This PC (grouped drives + folder) and SSH server tabs.

use crate::backend::drives;
use crate::format::format_bytes;
use crate::theme::Palette;
use crate::ui::icons;
use crate::ui::storage_state;
use crate::ui::state::{AppState, MachineTab, ViewTab};
use crate::ui::{fs, fs_bold, fs_medium, h_div};
use rune::{Color, El, ScrollSpec, col, el, row, text, text_input};

pub(super) fn select_machine(s: &mut AppState, tab: MachineTab) {
    if s.machine_tab == tab {
        return;
    }
    s.machine_tab = tab;
    storage_state::ensure_active_map(s);
    if s.history_machine.is_none() && matches!(s.active_tab, ViewTab::History | ViewTab::Events) {
        s.refresh_history_source();
    }
    s.settings.last_target = if tab == MachineTab::Remote { "remote" } else { "local" }.into();
    s.save_prefs();
}

pub(super) fn machine_segment(s: &AppState, p: Palette) -> El {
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
            .on_press(move |s: &mut AppState| select_machine(s, tab))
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
            crate::backend::scanner::local_root_name(),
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

/// The kind shown after a drive's name (Go: `renderDrives`); fixed drives show none.
fn kind_label(kind: drives::DriveKind) -> Option<&'static str> {
    match kind {
        drives::DriveKind::Fixed => None,
        drives::DriveKind::Removable => Some("Removable"),
        drives::DriveKind::Network => Some("Network"),
        drives::DriveKind::Optical => Some("Disc"),
        drives::DriveKind::Ram => Some("RAM disk"),
        drives::DriveKind::Boot => Some("Boot"),
    }
}

/// A drive row's tooltip, as the Go page's title: path, file system, free space and use.
fn drive_help(d: &drives::DriveInfo) -> String {
    let used = d.total.saturating_sub(d.free);
    let pct = if d.total > 0 { format!("{:.1}%", 100.0 * used as f64 / d.total as f64) } else { "0.0%".into() };
    let fs_name = if d.fs.is_empty() { "unknown file system" } else { d.fs.as_str() };
    format!("{} · {} · {} free of {} · {} used", d.path, fs_name, format_bytes(d.free), format_bytes(d.total), pct)
}

/// The folder field's example path for this platform (Go: `localFolder.placeholder`).
fn folder_placeholder() -> &'static str {
    if cfg!(windows) {
        "C:\\Users\\you\\Downloads"
    } else if cfg!(target_os = "macos") {
        "/Users/you/Downloads"
    } else {
        "/home/you/Downloads"
    }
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
                        .key("drives-all")
                        .py(3.0)
                        .role("button")
                        .focusable(true)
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
                        .key("drives-none")
                        .py(3.0)
                        .role("button")
                        .focusable(true)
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
                        .key("drives-refresh")
                        .py(3.0)
                        .role("button")
                        .focusable(true)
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
        let title_for_label = title.clone();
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
        if let Some(kind) = kind_label(d.kind) {
            name_row = name_row.child(text(kind).font(fs(11.0)).color(p.text_faint));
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
            .role("checkbox")
            .label(title_for_label)
            .checked(d.selected)
            .focusable(true)
            .help(drive_help(d))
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

    if s.drives.is_empty() {
        drive_rows = drive_rows.child(
            text("No drives found. Enter a folder below instead.").font(fs(12.0)).color(p.text_muted).w_full().wrap().px(12.0).py(10.0),
        );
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
                        .placeholder(folder_placeholder(), p.text_faint)
                        .color(p.text)
                        .on_edit(|s: &mut AppState| &mut s.local_folder_edit)
                        // Enter scans, as submitting the Go page's form does.
                        .on_submit(|s: &mut AppState, _| {
                            if !s.local.scanning {
                                s.start_local_scan();
                            }
                        }),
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

/// The SSH server form (see `server_view`).
fn remote_panel(s: &AppState, p: Palette) -> El {
    crate::ui::server_view::panel(s, p)
}

pub fn view(s: &AppState, p: Palette) -> El {
    if s.active_tab == ViewTab::Explorer && s.machine_tab == MachineTab::Local {
        return col().h_full().padding(16.0).gap(16.0).fill(p.chrome)
            .child(machine_segment(s, p)).child(super::explorer::places(s, p));
    }
    let ws = s.active_ws();
    // Status in plain text, without a coloured dot.
    let (status_msg, status_col) = if let Some(err) = &ws.scan_error {
        (err.clone(), p.error_fg)
    } else if ws.scanning || !ws.scan_status.is_empty() {
        (ws.scan_status.clone(), p.text_muted)
    } else {
        ("Ready".to_string(), p.text_muted)
    };

    let status_row = row().w_full().child(text(status_msg).font(fs(12.5)).color(status_col).w_full().wrap());

    let top = col()
        .w_full()
        .gap(18.0)
        .child(machine_segment(s, p))
        .child(match s.machine_tab {
            MachineTab::Local => local_panel(s, p),
            MachineTab::Remote => remote_panel(s, p),
        })
        .child(match s.machine_tab {
            MachineTab::Local => status_row,
            MachineTab::Remote => crate::ui::server_view::status_box(s, p),
        });

    col()
        .h_full()
        .min_h(0.0)
        .padding(16.0)
        .gap(16.0)
        .fill(p.chrome)
        .child(top.scroll(ScrollSpec::default()).grow(1.0).min_h(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_kinds_and_tooltip_use_the_go_wording() {
        assert_eq!(kind_label(drives::DriveKind::Fixed), None);
        assert_eq!(kind_label(drives::DriveKind::Optical), Some("Disc"));
        assert_eq!(kind_label(drives::DriveKind::Ram), Some("RAM disk"));
        let d = drives::DriveInfo {
            path: "D:\\".into(),
            label: String::new(),
            fs: String::new(),
            kind: drives::DriveKind::Network,
            total: 1000,
            used: 250,
            free: 750,
            selected: false,
        };
        let help = drive_help(&d);
        assert!(help.starts_with(r"D:\ · unknown file system · "), "{help}");
        assert!(help.ends_with(" · 25.0% used"), "{help}");
    }
}
