//! The SSH server tab's views: the connection form in the side panel, the host key dialog
//! and the Storage view's prompt to scan a connected server. Ported from the Go page's
//! `#serverSection`, `#authSection`, the remote scan fields, `#trust` and `serverScanPrompt`.

use crate::theme::{self, Palette};
use crate::ui::server_state::{self as sv, AuthMethod};
use crate::ui::state::{AppState, MachineTab};
use crate::ui::{fs, fs_bold, fs_medium, h_div, icons};
use rune::{Color, El, Key, KeyEvent, TextEdit, Tx, col, el, row, text, text_input};

mod features;

pub(super) use features::profile_editor;

// -----------------------------------------------------------------------------------------
// The form

fn field_box(icon: Option<El>, input: El, p: Palette) -> El {
    let mut r = row().w_full().h(32.0).px(9.0).gap(8.0).center_y().radius(6.0).fill(p.input_bg).border(1.0, p.input);
    if let Some(i) = icon {
        r = r.child(i);
    }
    r.child(input)
}

fn label(text_: &str, opt: Option<&str>, p: Palette) -> El {
    let mut r = row().gap(6.0).center_y().child(text(text_.to_string()).font(fs(12.0)).color(p.text_muted));
    if let Some(o) = opt {
        r = r.child(text(o.to_string()).font(fs(11.0)).color(p.text_faint));
    }
    r
}

fn input(edit: &TextEdit, key: &str, a11y: &str, placeholder: &str, p: Palette, get: fn(&mut AppState) -> &mut TextEdit) -> El {
    plain_input(edit, key, a11y, placeholder, p, get)
        .on_submit(|s: &mut AppState, _| sv::connect(s))
}

fn plain_input(edit: &TextEdit, key: &str, a11y: &str, placeholder: &str, p: Palette, get: fn(&mut AppState) -> &mut TextEdit) -> El {
    text_input(edit, fs(12.0))
        .key(key.to_string())
        .label(a11y.to_string())
        .single_line()
        .w_full()
        .placeholder(placeholder.to_string(), p.text_faint)
        .color(p.text)
        .on_edit(get)
}

fn method_segment(method: AuthMethod, p: Palette, select: fn(&mut AppState, AuthMethod)) -> El {
    let mut seg = row().w_full().padding(2.0).gap(2.0).radius(7.0).fill(p.surface_raised).border(1.0, p.border);
    for m in AuthMethod::ALL {
        let on = method == m;
        seg = seg.child(
            row()
                .key(format!("ssh-method-{}", m.short_label()))
                .role("radio")
                .label(m.label())
                .checked(on)
                .focusable(true)
                .grow(1.0)
                .h(26.0)
                .center()
                .radius(5.0)
                .fill(if on { p.surface_overlay } else { Color::TRANSPARENT })
                .border(1.0, if on { p.border_strong } else { Color::TRANSPARENT })
                .hover(p.hover)
                .on_press(move |s: &mut AppState| select(s, m))
                .child(text(m.short_label()).font(if on { fs_medium(12.0) } else { fs(12.0) }).color(if on { p.text } else { p.text_muted })),
        );
    }
    seg
}

fn toggle(key: &str, title: &str, sub: &str, on: bool, p: Palette, f: fn(&mut AppState)) -> El {
    row()
        .key(key.to_string())
        .role("switch")
        .label(title.to_string())
        .checked(on)
        .focusable(true)
        .w_full()
        .gap(10.0)
        .on_press(f)
        .child(
            el().mt(1.0).size(28.0, 16.0).radius(8.0).fill(if on { p.accent } else { p.border_strong }).child(
                el().size(12.0, 12.0).radius(6.0).fill(p.accent_fg).absolute(if on { 14.0 } else { 2.0 }, 2.0),
            ),
        )
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(1.0)
                .child(text(title.to_string()).font(fs_medium(12.5)).color(p.text))
                .child(text(sub.to_string()).font(fs(11.0)).color(p.text_muted).w_full().wrap()),
        )
}

fn button(key: &str, label_: &str, icon: Option<El>, kind: u8, p: Palette) -> El {
    // kind: 0 plain, 1 primary, 2 danger
    let (bg, fg, border) = match kind {
        1 => (p.accent, p.accent_fg, Color::TRANSPARENT),
        2 => (p.error, p.accent_fg, Color::TRANSPARENT),
        _ => (p.surface, p.text, p.border_strong),
    };
    let mut r = row()
        .key(key.to_string())
        .role("button")
        .label(label_.to_string())
        .focusable(true)
        .w_full()
        .h(34.0)
        .px(10.0)
        .gap(7.0)
        .center()
        .radius(6.0)
        .fill(bg)
        .border(1.0, border)
        .hover(if kind == 1 { p.accent_hover } else { p.hover });
    if let Some(i) = icon {
        r = r.child(i);
    }
    r.child(text(label_.to_string()).font(if kind == 1 { fs_bold(12.5) } else { fs_medium(12.5) }).color(fg).truncate())
}

/// The SSH server part of the side panel.
pub fn panel(s: &AppState, p: Palette) -> El {
    let f = &s.server;
    let host_input = input(&s.ssh_host_edit, "input-ssh-host", "Host", "SSH alias or hostname", p, |s| {
        s.server.profiles.clear_selected();
        &mut s.ssh_host_edit
    })
        .on_focus_change(|s: &mut AppState, focused, _| s.server.profiles.host_focused = focused)
        .on_key_preview(features::complete_host);
    let host = row()
        .w_full()
        .gap(6.0)
        .child(
            el().grow(1.0).min_w(0.0).child(field_box(
                Some(icons::server(15.0, p.text_faint)),
                host_input,
                p,
            )),
        )
        .child(el().w(55.0).child(field_box(None, input(&f.port_edit, "input-ssh-port", "Port override", "Port", p, |s| {
            s.server.profiles.clear_selected();
            &mut s.server.port_edit
        }), p)))
        .child(features::profile_picker(p));

    let mut host_field = col().w_full().gap(6.0).child(label("Host", None, p)).child(host);
    if let Some(hint) = features::host_hint(s, p) {
        host_field = host_field.child(hint);
    }

    let server = col()
        .w_full()
        .gap(10.0)
        .child(text("Server").font(fs_bold(12.0)).color(p.text))
        .child(host_field)
        .child(
            col().w_full().gap(6.0).child(label("Username", Some("optional"), p)).child(field_box(
                Some(icons::pc(15.0, p.text_faint)),
                input(&s.ssh_user_edit, "input-ssh-user", "Username", "From SSH config", p, |s| {
                    s.server.profiles.clear_selected();
                    &mut s.ssh_user_edit
                }),
                p,
            )),
        );

    let mut auth = col()
        .w_full()
        .gap(10.0)
        .child(text("Authentication").font(fs_bold(12.0)).color(p.text))
        .child(col().w_full().gap(6.0).child(label("Method", None, p)).child(method_segment(f.method, p, sv::set_method)));
    match f.method {
        AuthMethod::Auto => {
            auth = auth.child(
                text("Keys in the SSH agent and unencrypted IdentityFile keys from your SSH config.")
                    .font(fs(11.0))
                    .color(p.text_faint)
                    .w_full()
                    .wrap(),
            );
        }
        AuthMethod::Password => {
            auth = auth.child(
                col().w_full().gap(6.0).child(label("Password", None, p)).child(field_box(
                    None,
                    input(&f.password_edit, "input-ssh-password", "Password", "", p, |s| &mut s.server.password_edit).secure(),
                    p,
                )),
            );
        }
        AuthMethod::Key => {
            let ph = if cfg!(windows) { "C:\\Users\\you\\.ssh\\id_ed25519" } else { "~/.ssh/id_ed25519" };
            auth = auth
                .child(col().w_full().gap(6.0).child(label("Private key file", None, p)).child(field_box(
                    None,
                    input(&f.key_file_edit, "input-ssh-key", "Private key file", ph, p, |s| &mut s.server.key_file_edit),
                    p,
                )))
                .child(col().w_full().gap(6.0).child(label("Passphrase", Some("if encrypted"), p)).child(field_box(
                    None,
                    input(&f.passphrase_edit, "input-ssh-passphrase", "Passphrase", "", p, |s| &mut s.server.passphrase_edit).secure(),
                    p,
                )));
        }
    }

    let scan = col()
        .w_full()
        .gap(10.0)
        .child(text("Scan").font(fs_bold(12.0)).color(p.text))
        .child(col().w_full().gap(6.0).child(label("Remote folder", None, p)).child(field_box(
            Some(icons::folder(15.0, p.text_faint)),
            input(&s.ssh_path_edit, "input-ssh-path", "Remote folder", "/", p, |s| &mut s.ssh_path_edit),
            p,
        )))
        .child(toggle("ssh-xdev", "Stay on this file system", "Skip /proc, /sys and other mounts", s.ssh.stay_on_fs, p, |s| {
            s.ssh.stay_on_fs = !s.ssh.stay_on_fs
        }))
        .child(toggle("ssh-fast", "Fast server scan", "Keeps a 1 MB scanner in ~/.cache on Linux servers", s.ssh.fast_helper, p, |s| {
            s.ssh.fast_helper = !s.ssh.fast_helper
        }));

    let mut actions = col().w_full().gap(8.0);
    if f.connecting && f.trust.is_none() {
        actions = actions
            .child(button("btn-ssh-connect", "Connecting…", Some(icons::scan(15.0, p.text_faint)), 0, p).layer_opacity(0.6))
            .child(button("btn-ssh-cancel", "Cancel", None, 0, p).on_press(sv::cancel_connect));
    } else if !f.scan_active && !f.transfers.active() {
        actions = actions.child(
            button("btn-ssh-connect", "Connect", Some(icons::scan(15.0, p.accent_fg)), 1, p).on_press(|s: &mut AppState| sv::connect(s)),
        );
    }
    if f.scan_active && s.remote.scanning {
        actions = actions.child(button("btn-cancel-remote", "Cancel scan", None, 2, p).on_press(sv::cancel_scan));
    } else if f.connected && !f.connecting {
        let label_ = format!("Scan files on {}", f.who);
        actions = actions.child(button("btn-scan-remote", &label_, Some(icons::scan(15.0, p.text_muted)), 0, p).on_press(sv::scan));
    }

    let mut panel = col().w_full().gap(12.);
    if f.connected && sv::switchable(s) {
        panel = panel.child(
            row()
                .gap(5.)
                .w_full()
                .child(button("ssh-add", "Add server", None, 0, p).on_press(sv::park))
                .child(button("ssh-disconnect", "Disconnect", None, 0, p).on_press(sv::disconnect)),
        );
    }
    if !f.parked.is_empty() {
        panel = panel.child(text("Other connections").font(fs_bold(12.)).color(p.text));
        for (i, parked) in f.parked.iter().enumerate() {
            let status = parked.machine.monitor_status();
            let info = if status.running {
                status
                    .sample
                    .map(|m| format!("CPU {:.0}% · {} memory", m.cpu_pct, crate::format::format_bytes(m.mem_used)))
                    .unwrap_or_else(|| "Waiting for metrics".into())
            } else {
                "Monitor stopped".into()
            };
            panel = panel
                .child(
                    row()
                        .gap(6.)
                        .center_y()
                        .child(
                            button(&format!("server-switch-{i}"), &parked.label, None, 0, p)
                                .grow(1.)
                                .min_w(0.)
                                .disabled(!sv::switchable(s))
                                .on_press(move |s: &mut AppState| sv::resume(s, i)),
                        )
                        .child(
                            button(&format!("server-close-{i}"), "×", None, 0, p)
                                .help("Disconnect this server")
                                .on_press(move |s: &mut AppState| sv::close_parked(s, i)),
                        ),
                )
                .child(text(info).font(fs(11.5)).color(p.text_muted));
        }
    }
    panel = panel.child(server).child(auth).child(scan).child(actions);
    if let Some(m) = &f.machine {
        let key = m.status().machine;
        let scans: Vec<_> =
            f.history.iter().filter(|r| r.machine == key && r.path == f.scan_opts.path).take(8).collect();
        if !scans.is_empty() {
            panel = panel.child(text("Scan history · this session").font(fs_bold(12.)).color(p.text));
        }
        for (i, r) in scans.iter().enumerate() {
            let change = if r.incomplete {
                " · incomplete".to_string()
            } else if let Some(old) = scans.get(i + 1).filter(|o| !o.incomplete && o.mode == r.mode) {
                let delta = r.size.saturating_sub(old.size);
                format!(
                    " · {}{}",
                    if delta >= 0 { "+" } else { "−" },
                    crate::format::format_bytes(delta.unsigned_abs())
                )
            } else {
                String::new()
            };
            panel = panel.child(
                text(format!(
                    "{} · {}{}",
                    crate::ui::history_state::date_time_label(r.at),
                    crate::format::format_bytes(r.size.max(0) as u64),
                    change
                ))
                .font(fs(11.))
                .color(p.text_muted)
                .wrap(),
            );
        }
    }
    if let Some(transfers) = features::transfers(s, p) {
        panel = panel.child(transfers);
    }
    panel
}

/// The status box under the server form: the scan's bar and the status lines.
pub fn status_box(s: &AppState, p: Palette) -> El {
    let st = &s.server.status;
    let mut b = col().key("ssh-status").role("status").w_full().gap(6.0);
    if s.server.scan_active && s.remote.scanning {
        b = b.child(crate::ui::storage::progress_bar(sv::scanning_pc(s), 264.0, p));
    }
    let color = if st.error { p.error_fg } else { p.text_muted };
    let text_ = if st.text.is_empty() { "Ready".to_string() } else { st.text.clone() };
    let mut lines = text_.lines();
    if let Some(first) = lines.next() {
        b = b.child(text(first.to_string()).font(if st.busy { fs_medium(12.5) } else { fs(12.5) }).color(if st.busy { p.text } else { color }).w_full().wrap());
    }
    for l in lines {
        b = b.child(text(l.to_string()).font(fs(11.5)).color(color).w_full().wrap());
    }
    if s.server.scan_active
        && s.remote.scanning
        && let Some(cur) = s.remote.scan_progress.as_ref().map(|p| p.current_path()).filter(|c| !c.is_empty())
    {
        b = b.child(text(cur).font(fs(11.0)).color(p.text_faint).w_full().truncate_head());
    }
    b
}

// -----------------------------------------------------------------------------------------
// The host key dialog

fn backdrop(child: El, p: Palette) -> El {
    let mut c = if p.dark { Color::BLACK } else { theme::hex_color("#18181e") };
    c.a = if p.dark { 0.58 } else { 0.28 };
    el().w_full().h_full().absolute(0.0, 0.0).center().fill(c).child(child)
}

fn kv(k: &str, v: String, p: Palette) -> El {
    row()
        .w_full()
        .gap(10.0)
        .child(el().w(78.0).child(text(k.to_string()).font(fs(12.0)).color(p.text_muted)))
        .child(text(v).font(fs(12.0).mono()).color(p.text).grow(1.0).min_w(0.0).wrap())
}

fn dialog_btn(key: &str, label_: &str, kind: u8, p: Palette) -> El {
    let (bg, fg, border) = match kind {
        1 => (p.accent, p.accent_fg, Color::TRANSPARENT),
        2 => (p.error, Color::WHITE, Color::TRANSPARENT),
        _ => (p.surface, p.text, p.border_strong),
    };
    row()
        .key(key.to_string())
        .role("button")
        .label(label_.to_string())
        .focusable(true)
        .h(30.0)
        .px(12.0)
        .center()
        .radius(6.0)
        .fill(bg)
        .border(1.0, border)
        .hover(if kind == 1 { p.accent_hover } else { p.hover })
        .child(text(label_.to_string()).font(if kind == 0 { fs_medium(12.5) } else { fs_bold(12.5) }).color(fg))
}

/// The host key question, as the Go page's `#trust`: a new key, or a strong warning for a
/// changed one. Cancel is first and focused, as in Go.
pub fn trust_dialog(s: &AppState, p: Palette) -> Option<El> {
    let t = s.server.trust.as_ref()?;
    let changed = t.changed();
    let (shield_bg, shield_fg) = if changed { (p.error_surface, p.error_fg) } else { (p.surface_raised, p.accent_text) };
    let shield = el().size(34.0, 34.0).center().radius(9.0).fill(shield_bg).child(if changed {
        icons::shield_alert(19.0, shield_fg)
    } else {
        icons::shield(19.0, shield_fg)
    });
    let mut facts = col()
        .key("trust-facts")
        .w_full()
        .gap(6.0)
        .padding(10.0)
        .radius(7.0)
        .fill(p.surface)
        .border(1.0, if changed { p.error } else { p.border })
        .child(kv("Server", t.target.clone(), p));
    if !t.check.key_type.is_empty() {
        facts = facts.child(kv("Key type", t.check.key_type.clone(), p));
    }
    // The fingerprint has no spaces to wrap at, so it gets a line of its own.
    facts = facts.child(
        col()
            .w_full()
            .gap(3.0)
            .child(text("Fingerprint").font(fs(12.0)).color(p.text_muted))
            .child(text(t.check.fingerprint.clone()).key("trust-fingerprint").font(fs(11.5).mono()).color(p.text).w_full().truncate()),
    );
    let mut body = col()
        .w_full()
        .pt(20.0)
        .px(20.0)
        .pb(18.0)
        .gap(12.0)
        .child(shield)
        .child(text(t.title()).key("trust-title").font(fs_medium(16.0)).color(if changed { p.error_fg } else { p.text }).w_full().wrap())
        .child(text(t.text()).font(fs(13.0)).color(p.text_muted).w_full().wrap())
        .child(facts);
    if changed {
        body = body.child(
            text("Compare the fingerprint with the one the server's administrator gives you before trusting it.")
                .font(fs(12.0))
                .color(p.text_muted)
                .w_full()
                .wrap(),
        );
    }
    let shadow = Color { r: 0.0, g: 0.0, b: 0.0, a: if p.dark { 0.5 } else { 0.14 } };
    let foot = row()
        .w_full()
        .px(20.0)
        .py(12.0)
        .justify_end()
        .gap(8.0)
        .fill(p.surface)
        .child(dialog_btn("trust-reject", "Cancel", 0, p).on_press(sv::reject))
        .child(dialog_btn("trust-once", "Trust once", 0, p).on_press(|s: &mut AppState| sv::trust(s, false)))
        .child(dialog_btn("trust-always", "Always trust", if changed { 2 } else { 1 }, p).on_press(|s: &mut AppState| sv::trust(s, true)));
    let panel = col()
        .key("trust-dialog")
        .role("alertdialog")
        .label(t.title())
        .w(480.0)
        .radius(12.0)
        .fill(p.surface_overlay)
        .border(1.0, if changed { p.error } else { p.border_strong })
        .shadow(18.0, 48.0, shadow)
        .clip_rounded(12.0)
        .on_press(|_: &mut AppState| {})
        .child(body)
        .child(h_div(p.border))
        .child(foot);
    Some(backdrop(panel, p).on_escape(|s: &mut AppState, _| sv::reject(s)))
}

/// Escape in the host key dialog cancels; other shortcuts wait while it is open.
pub fn on_key_capture(s: &mut AppState, ev: &KeyEvent, _tx: &mut Tx) -> bool {
    if s.server.trust.is_none() {
        return false;
    }
    if ev.key == Key::Escape {
        sv::reject(s);
        return true;
    }
    ev.mods.cmd
}

// -----------------------------------------------------------------------------------------
// The Storage view before a scan

/// "Monitoring user@host" under the heading while a connected server is not yet scanned.
pub fn monitoring_line(s: &AppState) -> Option<String> {
    (s.machine_tab == MachineTab::Remote && s.server.connected && !s.server.scan_active).then(|| format!("Monitoring {}", s.server.who))
}

/// Go's `serverScanPrompt`: the Storage view of a connected server that has not been
/// scanned.
pub fn scan_prompt(s: &AppState, p: Palette) -> Option<El> {
    if s.machine_tab != MachineTab::Remote || !s.server.connected || s.server.scan_active || s.remote.storage.ready() {
        return None;
    }
    let who = &s.server.who;
    let path = if s.server.scan_opts.path.is_empty() { "/" } else { s.server.scan_opts.path.as_str() };
    Some(
        col()
            .key("server-scan-prompt")
            .w_full()
            .h_full()
            .center()
            .gap(10.0)
            .child(text(format!("Files on {who} have not been scanned")).font(fs_medium(17.0)).color(p.text))
            .child(
                text(format!(
                    "Scanning reads every folder under {path} on the server, which can take a while on large disks. Monitoring keeps running meanwhile."
                ))
                .font(fs(13.0))
                .color(p.text_muted)
                .max_w(460.0)
                .wrap(),
            )
            .child(
                row()
                    .key("btn-scan-inline")
                    .role("button")
                    .label("Scan files")
                    .focusable(true)
                    .mt(6.0)
                    .h(32.0)
                    .px(14.0)
                    .gap(7.0)
                    .center()
                    .radius(6.0)
                    .fill(p.accent)
                    .hover(p.accent_hover)
                    .on_press(sv::scan)
                    .child(icons::scan(15.0, p.accent_fg))
                    .child(text("Scan files").font(fs_bold(12.5)).color(p.accent_fg)),
            ),
    )
}
