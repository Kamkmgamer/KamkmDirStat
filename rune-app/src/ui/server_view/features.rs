use super::{
    AppState, El, Key, KeyEvent, Palette, TextEdit, Tx, button, col, el, field_box, fs, fs_bold,
    label, method_segment, plain_input, row, sv, text, toggle,
};
use crate::ui::preferences;
use rune::{Mods, PopupItem, PopupMenu};

const PICKER_KEY: &str = "ssh-profile-picker";

pub fn profile_picker(p: Palette) -> El {
    el().key(PICKER_KEY)
        .role("button")
        .label("Saved SSH profiles")
        .help("Saved SSH profiles")
        .focusable(true)
        .size(30.0, 32.0)
        .center()
        .radius(6.0)
        .fill(p.input_bg)
        .border(1.0, p.input)
        .hover(p.hover)
        .child(text("▾").font(fs(16.0)).color(p.text_muted))
        .on_press_tx(|s: &mut AppState, tx| {
            let mut menu = PopupMenu::new();
            if !s.server.connecting
                && let Ok(saved) = s.server.profiles.saved()
                && !saved.is_empty()
            {
                for profile in saved {
                    let id = format!("profile:{}", profile.name);
                    let title = format!("{} ({})", profile.name, profile.endpoint());
                    menu = menu.item(PopupItem::new(id, title));
                }
                menu = menu.separator();
            }
            menu = menu.item(PopupItem::new("settings", "SSH settings…"));
            tx.popup_menu(menu, PICKER_KEY, |s: &mut AppState, picked, _| {
                if let Some(id) = picked {
                    if id == "settings" {
                        preferences::open_ssh(s);
                    } else if let Some(name) = id.strip_prefix("profile:") {
                        sv::profiles::select(s, name);
                    }
                }
            });
        })
}

fn active_suggestion(s: &AppState) -> Option<&sv::profiles::Profile> {
    let profile = s.server.profiles.suggestion(&s.ssh_host_edit.text)?;
    let entered = s.ssh_host_edit.text.trim();
    if s.server.profiles.is_selected(&profile.name)
        || profile.host.eq_ignore_ascii_case(entered)
    {
        return None;
    }
    Some(profile)
}

pub fn host_hint(s: &AppState, p: Palette) -> Option<El> {
    if !s.server.profiles.host_focused || s.server.connecting {
        return None;
    }
    let profile = active_suggestion(s)?;
    Some(
        text(format!("Tab to fill {}", profile.name))
            .key("ssh-host-suggestion")
            .role("status")
            .font(fs(11.0))
            .color(p.accent_text)
            .w_full()
            .truncate(),
    )
}

pub fn complete_host(s: &mut AppState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.key != Key::Tab || ev.mods != Mods::default() || s.server.connecting {
        return false;
    }
    let Some(name) = active_suggestion(s).map(|profile| profile.name.clone()) else {
        return false;
    };
    if !sv::profiles::select(s, &name) {
        return false;
    }
    tx.focus("input-ssh-port", true);
    true
}

fn draft(s: &mut AppState) -> &mut sv::profiles::Draft {
    s.server.profiles.draft.as_mut().unwrap()
}

pub(in crate::ui) fn profile_editor(s: &AppState, profile: &sv::profiles::Draft, p: Palette) -> El {
    let field = |title: &str, key: &str, placeholder: &str, edit: &TextEdit, get: fn(&mut AppState) -> &mut TextEdit| {
        col().gap(6.0).child(label(title, None, p)).child(field_box(
            None,
            plain_input(edit, key, title, placeholder, p, get),
            p,
        ))
    };
    let mut editor = col()
        .w_full()
        .gap(12.0)
        .child(
            text(if profile.original_name.is_some() {
                "Edit profile"
            } else {
                "Add profile"
            })
            .font(fs_bold(14.0))
            .color(p.text),
        )
        .child(
            field(
                "Profile name",
                "ssh-profile-name",
                "Build server",
                &profile.name,
                |s| &mut draft(s).name,
            )
            .w_full(),
        )
        .child(
            row()
                .w_full()
                .gap(10.0)
                .child(
                    field(
                        "Host",
                        "ssh-profile-host",
                        "SSH alias or hostname",
                        &profile.host,
                        |s| &mut draft(s).host,
                    )
                    .grow(1.0)
                    .min_w(0.0),
                )
                .child(
                    field(
                        "Port",
                        "ssh-profile-port",
                        "From config",
                        &profile.port,
                        |s| &mut draft(s).port,
                    )
                    .w(100.0),
                ),
        )
        .child(
            field(
                "Username",
                "ssh-profile-user",
                "From SSH config",
                &profile.user,
                |s| &mut draft(s).user,
            )
            .w_full(),
        )
        .child(
            col()
                .w_full()
                .gap(6.0)
                .child(label("Authentication", None, p))
                .child(method_segment(profile.method, p, |s, method| {
                    draft(s).method = method
                })),
        )
        .child(
            field(
                "Remote folder",
                "ssh-profile-folder",
                "/",
                &profile.folder,
                |s| &mut draft(s).folder,
            )
            .w_full(),
        )
        .child(toggle(
            "ssh-profile-xdev",
            "Stay on this file system",
            "Skip /proc, /sys and other mounts",
            profile.stay_on_fs,
            p,
            |s| {
                let draft = draft(s);
                draft.stay_on_fs = !draft.stay_on_fs;
            },
        ))
        .child(toggle(
            "ssh-profile-fast",
            "Fast server scan",
            "Keeps a 1 MB scanner in ~/.cache on Linux servers",
            profile.fast_helper,
            p,
            |s| {
                let draft = draft(s);
                draft.fast_helper = !draft.fast_helper;
            },
        ));
    if let Some(error) = &s.server.profiles.error {
        editor = editor.child(
            text(error.clone())
                .role("status")
                .font(fs(12.0))
                .color(p.error_fg)
                .w_full()
                .wrap(),
        );
    }
    let mut actions = row()
        .w_full()
        .gap(8.0)
        .child(
            button("ssh-profile-save", "Save profile", None, 1, p)
                .w(110.0)
                .on_press(sv::profiles::save),
        )
        .child(
            button("ssh-profile-cancel", "Cancel", None, 0, p)
                .w(76.0)
                .on_press(sv::profiles::cancel),
        );
    if profile.original_name.is_some() {
        actions = actions.child(
            button("ssh-profile-remove", "Remove", None, 2, p)
                .w(86.0)
                .on_press(sv::profiles::remove),
        );
    }
    editor.child(actions)
}

pub fn transfers(s: &AppState, p: Palette) -> Option<El> {
    let transfers = &s.server.transfers;
    let ready = sv::transfers::ready(s);
    if !transfers.enabled {
        return ready.then(|| {
            button(
                "ssh-transfer-settings",
                "SFTP file transfer settings",
                None,
                0,
                p,
            )
            .on_press(preferences::open_ssh)
        });
    }
    let mut section = col().w_full().gap(8.0).child(
        text(format!("Files on {}", s.server.who))
            .w_full()
            .truncate()
            .font(fs_bold(12.0))
            .color(p.text),
    );
    section = section
        .child(label("Remote file or folder path", None, p))
        .child(field_box(
            None,
            plain_input(
                &transfers.remote_path,
                "ssh-transfer-path",
                "Remote file path",
                "/path/to/file",
                p,
                |s| &mut s.server.transfers.remote_path,
            ),
            p,
        ));
    let mut upload = button("ssh-upload-file", "Upload…", None, 0, p)
        .grow(1.0)
        .min_w(0.0);
    let mut download = button("ssh-download-file", "Download…", None, 0, p)
        .grow(1.0)
        .min_w(0.0);
    if ready && !transfers.active() {
        upload = upload.on_press_tx(|s: &mut AppState, tx| sv::transfers::pick(s, tx, true));
        download = download.on_press_tx(|s: &mut AppState, tx| sv::transfers::pick(s, tx, false));
    } else {
        upload = upload.layer_opacity(0.6);
        download = download.layer_opacity(0.6);
    }
    section = section.child(row().w_full().gap(6.0).child(upload).child(download));
    if ready && !transfers.active() {
        section=section.child(row().gap(5.).flex_wrap()
            .child(button("ssh-put-dir","Upload folder",None,0,p).on_press_tx(|s:&mut AppState,tx|sv::transfers::pick_item(s,tx,true,true)))
            .child(button("ssh-get-dir","Download folder",None,0,p).on_press_tx(|s:&mut AppState,tx|sv::transfers::pick_item(s,tx,false,true)))
            .child(button("ssh-mkdir","Create remote folder",None,0,p).on_press(sv::transfers::mkdir)))
            .child(text("Folder transfers merge contents. Run again to resume. Identical files are skipped, conflicts stop the transfer.").font(fs(11.5)).color(p.text_muted).wrap())
            .child(el().w_full().padding(9.).border(1.,p.border).radius(6.)
                .child(text("Drop a file or folder here to upload into the entered remote folder").font(fs(12.)).color(p.accent_text).wrap())
                .key("ssh-drop-upload")
                .on_drop_files(|s:&mut AppState,files,_|sv::transfers::dropped(s,files)))
            .child(el().key("ssh-drop-download").w_full().padding(9.).border(1.,p.border).radius(6.)
                .child(text("Drop a local folder here to download the remote item into it").font(fs(12.)).color(p.accent_text).wrap())
                .on_drop_files(|s:&mut AppState,files,_|sv::transfers::drop_destination(s,files)));
    }
    if !ready && !transfers.active() {
        section = section.child(
            text("Reconnect to transfer files.")
                .font(fs(11.5))
                .color(p.error_fg)
                .w_full()
                .wrap(),
        );
    }
    if transfers.status.busy {
        section = section
            .child(crate::ui::storage::progress_bar(
                transfers.progress,
                200.0,
                p,
            ))
            .child(
                button("ssh-cancel-file", "Cancel transfer", None, 0, p)
                    .on_press(sv::transfers::cancel),
            );
    }
    let status = &transfers.status;
    if !status.text.is_empty() {
        section = section.child(
            text(status.text.clone())
                .key("ssh-transfer-status")
                .role("status")
                .font(fs(11.5))
                .color(if status.error {
                    p.error_fg
                } else {
                    p.text_muted
                })
                .w_full()
                .wrap_anywhere(),
        );
    }
    Some(section)
}
