//! Explorer power-tool dialogs and utilities:
//! - Built-in format converter modal
//! - "Who is using this?" file lock inspector modal
//! - Saved multi-tab & split-pane sessions modal
//! - Color tag picker modal
//! - Safe address-bar launcher commands (`cmd`, `powershell`, `wt`, `code .`, `~`, etc.)

use super::*;
use crate::backend::convert::{self, ConvertTarget};
use crate::backend::file_locks::{self, FileLockReport};
use crate::settings::ExplorerSession;
use crate::theme;
use crate::ui::fs_bold;
use rune::Color;
use std::process::Command;

pub(super) enum ToolDialog {
    Convert {
        inputs: Vec<PathBuf>,
        targets: Vec<ConvertTarget>,
        selected: usize,
        running: bool,
        error: Option<String>,
    },
    FileLocks {
        target: PathBuf,
        loading: bool,
        report: Option<FileLockReport>,
        error: Option<String>,
    },
    Sessions {
        name: TextEdit,
        error: Option<String>,
    },
    TagPicker {
        paths: Vec<String>,
        current: Option<String>,
    },
}

#[derive(Default)]
pub(super) struct ToolsState {
    pub dialog: Option<ToolDialog>,
    seq: u64,
}

impl ToolsState {
    pub(super) fn dialog_open(&self) -> bool {
        self.dialog.is_some()
    }

    pub(super) fn busy(&self) -> bool {
        matches!(self.dialog, Some(ToolDialog::Convert { running: true, .. }))
    }
}

/// Opens the built-in format converter modal for one or more local files.
pub(crate) fn open_convert_dialog(s: &mut AppState, inputs: Vec<PathBuf>) {
    if inputs.is_empty() {
        return;
    }
    let targets = convert::common_targets(&inputs);
    if targets.is_empty() {
        return storage::toast(
            s,
            "No built-in conversions are available for the selected file type(s).",
        );
    }
    s.explorer.tools.seq += 1;
    s.explorer.tools.dialog = Some(ToolDialog::Convert {
        inputs,
        targets,
        selected: 0,
        running: false,
        error: None,
    });
}

/// Opens the "Who is using this?" modal and inspects open handles for `target`.
pub(crate) fn open_file_locks(s: &mut AppState, target: PathBuf) {
    s.explorer.tools.seq += 1;
    let seq = s.explorer.tools.seq;
    let query_path = target.clone();
    s.explorer.tools.dialog = Some(ToolDialog::FileLocks {
        target,
        loading: true,
        report: None,
        error: None,
    });
    storage::bg(
        s,
        "file-locks",
        move || file_locks::find_file_locks(&query_path),
        move |s, result| {
            if s.explorer.tools.seq != seq {
                return;
            }
            if let Some(ToolDialog::FileLocks {
                loading,
                report,
                error,
                ..
            }) = &mut s.explorer.tools.dialog
            {
                *loading = false;
                match result {
                    Ok(rep) => {
                        *report = Some(rep);
                        *error = None;
                    }
                    Err(err) => {
                        *report = None;
                        *error = Some(err);
                    }
                }
            }
        },
    );
}

/// Re-runs the file-lock query if the "Who is using this?" dialog is currently open.
pub(crate) fn refresh_file_locks(s: &mut AppState) {
    let target = match &s.explorer.tools.dialog {
        Some(ToolDialog::FileLocks { target, .. }) => target.clone(),
        _ => return,
    };
    open_file_locks(s, target);
}

/// Opens the Saved Tab Sessions manager modal.
pub(crate) fn open_sessions_dialog(s: &mut AppState) {
    s.explorer.tools.seq += 1;
    s.explorer.tools.dialog = Some(ToolDialog::Sessions {
        name: TextEdit::default(),
        error: None,
    });
}

/// Opens the Color Tag picker modal for one or more local paths.
pub(super) fn open_tag_picker(s: &mut AppState, paths: Vec<String>) {
    if paths.is_empty() {
        return;
    }
    let first_tag = shelf::get_tag(s, &paths[0]).map(str::to_owned);
    let current = if paths
        .iter()
        .all(|p| shelf::get_tag(s, p).map(str::to_owned) == first_tag)
    {
        first_tag
    } else {
        None
    };
    s.explorer.tools.seq += 1;
    s.explorer.tools.dialog = Some(ToolDialog::TagPicker { paths, current });
}

fn close(s: &mut AppState) {
    if s.explorer.tools.busy() {
        return;
    }
    s.explorer.tools.seq += 1;
    s.explorer.tools.dialog = None;
}

/// Expands `~` and common environment shortcuts in a local address bar input.
pub(super) fn expand_address_shortcuts(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return dirs::home_dir().map(|p| p.to_string_lossy().into_owned());
    }
    if let Some(rest) = trimmed.strip_prefix("~/").or_else(|| trimmed.strip_prefix("~\\")) {
        return dirs::home_dir().map(|p| p.join(rest).to_string_lossy().into_owned());
    }
    #[cfg(windows)]
    {
        let upper = trimmed.to_ascii_uppercase();
        for (token, var) in [
            ("%USERPROFILE%", "USERPROFILE"),
            ("%APPDATA%", "APPDATA"),
            ("%LOCALAPPDATA%", "LOCALAPPDATA"),
            ("%TEMP%", "TEMP"),
        ] {
            if upper == token {
                if let Ok(val) = std::env::var(var) {
                    return Some(val);
                }
            } else if upper.starts_with(&format!("{token}\\")) || upper.starts_with(&format!("{token}/")) {
                if let Ok(val) = std::env::var(var) {
                    let suffix = &trimmed[token.len() + 1..];
                    return Some(PathBuf::from(val).join(suffix).to_string_lossy().into_owned());
                }
            }
        }
    }
    None
}

/// Runs a safe allow-listed shell/editor launcher command typed in the local Explorer address bar.
/// Returns `true` if the text matched an address bar command.
pub(super) fn try_run_address_command(s: &mut AppState, raw: &str) -> bool {
    if s.machine_tab != MachineTab::Local {
        return false;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || Path::new(trimmed).is_absolute() {
        return false;
    }
    // Reject shell metacharacters so only direct launchers run.
    if trimmed.contains(['|', '&', ';', '>', '<', '`', '$', '\n', '\r']) {
        return false;
    }
    let cwd = PathBuf::from(s.explorer.path());
    if !cwd.is_dir() {
        return false;
    }

    let mut parts = trimmed.split_whitespace();
    let Some(cmd_word) = parts.next() else {
        return false;
    };
    let rest: Vec<&str> = parts.collect();
    let lower = cmd_word.to_ascii_lowercase();

    let (program, args, label): (&str, Vec<String>, &str) = match lower.as_str() {
        #[cfg(windows)]
        "cmd" if rest.is_empty() => ("cmd.exe", vec!["/K".into()], "Command Prompt"),
        #[cfg(windows)]
        "powershell" if rest.is_empty() => ("powershell.exe", vec!["-NoExit".into()], "PowerShell"),
        #[cfg(windows)]
        "pwsh" if rest.is_empty() => ("pwsh", vec!["-NoExit".into()], "PowerShell 7"),
        #[cfg(windows)]
        "wt" if rest.is_empty() => (
            "wt.exe",
            vec!["-d".into(), cwd.to_string_lossy().into_owned()],
            "Windows Terminal",
        ),
        #[cfg(windows)]
        "explorer" if rest.is_empty() || rest == ["."] => (
            "explorer.exe",
            vec![cwd.to_string_lossy().into_owned()],
            "File Explorer",
        ),
        #[cfg(windows)]
        "notepad" if rest.len() <= 1 => (
            "notepad.exe",
            rest.into_iter().map(str::to_owned).collect(),
            "Notepad",
        ),
        "code" if rest.is_empty() || rest == ["."] => (
            if cfg!(windows) { "code.cmd" } else { "code" },
            vec![".".into()],
            "VS Code",
        ),
        #[cfg(target_os = "macos")]
        "terminal" if rest.is_empty() => (
            "open",
            vec!["-a".into(), "Terminal".into(), cwd.to_string_lossy().into_owned()],
            "Terminal",
        ),
        #[cfg(target_os = "linux")]
        "terminal" | "bash" | "zsh" if rest.is_empty() => (
            "x-terminal-emulator",
            Vec::new(),
            "Terminal",
        ),
        _ => return false,
    };

    s.explorer.editing_address = false;
    s.explorer.address = TextEdit::new(s.explorer.path().to_owned());

    if cfg!(test) || rune::is_headless() {
        storage::toast(s, format!("Launched {label} in {}.", cwd.display()));
        return true;
    }

    let mut command = Command::new(program);
    command.current_dir(&cwd).args(&args);
    match command.spawn() {
        Ok(_) => storage::toast(s, format!("Opened {label} in {}.", cwd.display())),
        Err(err) => storage::toast_error(s, format!("Could not start {label}: {err}")),
    }
    true
}

fn run_conversion(s: &mut AppState) {
    let (inputs, target) = match &mut s.explorer.tools.dialog {
        Some(ToolDialog::Convert {
            inputs,
            targets,
            selected,
            running,
            error,
        }) => {
            if *running {
                return;
            }
            let Some(&target) = targets.get(*selected) else {
                return;
            };
            *running = true;
            *error = None;
            (inputs.clone(), target)
        }
        _ => return,
    };

    let seq = s.explorer.tools.seq;
    storage::bg(
        s,
        "file-convert",
        move || -> Result<Vec<PathBuf>, String> {
            let mut created = Vec::with_capacity(inputs.len());
            for src in &inputs {
                let out = convert::convert_file(src, target)?;
                created.push(out);
            }
            Ok(created)
        },
        move |s, result| {
            if s.explorer.tools.seq != seq {
                return;
            }
            match result {
                Ok(created) => {
                    s.explorer.tools.dialog = None;
                    if s.active_tab == ViewTab::Explorer
                        && s.machine_tab == MachineTab::Local
                        && s.explorer.target == Some((MachineTab::Local, true))
                    {
                        load(s, false);
                    }
                    let msg = if created.len() == 1 {
                        let name = created[0]
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| created[0].display().to_string());
                        format!("Converted to {name}.")
                    } else {
                        format!("Converted {} files.", created.len())
                    };
                    storage::toast(s, msg);
                }
                Err(err) => {
                    if let Some(ToolDialog::Convert { running, error, .. }) =
                        &mut s.explorer.tools.dialog
                    {
                        *running = false;
                        *error = Some(err);
                    }
                }
            }
        },
    );
}

fn end_locking_process(s: &mut AppState, pid: u32, name: String, force: bool) {
    if let Some(proc_sample) = s
        .local
        .monitor_sample
        .as_ref()
        .and_then(|sample| sample.processes.iter().find(|p| p.pid == pid))
        .cloned()
    {
        s.ask_end_process(&proc_sample, force);
    } else {
        s.confirm = Some(crate::ui::state::ConfirmAction::EndProcess { pid, name, force });
    }
}

fn save_current_session(s: &mut AppState) {
    let raw_name = match &s.explorer.tools.dialog {
        Some(ToolDialog::Sessions { name, .. }) => name.text.trim().to_owned(),
        _ => return,
    };
    if raw_name.is_empty() {
        if let Some(ToolDialog::Sessions { error, .. }) = &mut s.explorer.tools.dialog {
            *error = Some("Enter a name for this tab session.".into());
        }
        return;
    }
    let tabs: Vec<String> = s
        .explorer
        .local
        .items
        .iter()
        .map(|t| t.path.clone())
        .filter(|p| Path::new(p).is_absolute())
        .collect();
    if tabs.is_empty() {
        if let Some(ToolDialog::Sessions { error, .. }) = &mut s.explorer.tools.dialog {
            *error = Some("Open at least one local folder tab first.".into());
        }
        return;
    }
    let active = s.explorer.local.active.min(tabs.len() - 1);
    let split = s
        .explorer
        .pane
        .path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());
    let session = ExplorerSession {
        name: raw_name.clone(),
        tabs,
        active,
        split,
    };
    if let Some(existing) = s
        .settings
        .explorer_sessions
        .iter_mut()
        .find(|item| item.name.eq_ignore_ascii_case(&raw_name))
    {
        *existing = session;
    } else {
        if s.settings.explorer_sessions.len() >= 32 {
            s.settings.explorer_sessions.remove(0);
        }
        s.settings.explorer_sessions.push(session);
    }
    s.save_prefs();
    if let Some(ToolDialog::Sessions { name, error }) = &mut s.explorer.tools.dialog {
        *name = TextEdit::default();
        *error = None;
    }
    storage::toast(s, format!("Saved tab session \u{201c}{raw_name}\u{201d}."));
}

fn restore_session(s: &mut AppState, idx: usize) {
    let Some(session) = s.settings.explorer_sessions.get(idx).cloned() else {
        return;
    };
    let valid_tabs: Vec<Tab> = session
        .tabs
        .iter()
        .filter(|p| Path::new(p).is_absolute() && !p.contains('\0'))
        .map(|path| Tab {
            path: path.clone(),
            ..Default::default()
        })
        .collect();
    if valid_tabs.is_empty() {
        return storage::toast_error(s, "This saved session has no valid local folder paths.");
    }
    s.explorer.tools.dialog = None;
    s.machine_tab = MachineTab::Local;
    s.set_tab(ViewTab::Explorer);
    let b = &mut s.explorer;
    b.target = Some((MachineTab::Local, true));
    b.local.items = valid_tabs;
    b.local.active = session.active.min(b.local.items.len() - 1);
    load(s, true);
    if let Some(split_path) = session.split.filter(|p| Path::new(p).is_absolute()) {
        split::open(s, PathBuf::from(split_path));
    } else {
        split::close(s);
    }
    storage::toast(s, format!("Restored tab session \u{201c}{}\u{201d}.", session.name));
}

fn delete_session(s: &mut AppState, idx: usize) {
    if idx < s.settings.explorer_sessions.len() {
        let removed = s.settings.explorer_sessions.remove(idx);
        s.save_prefs();
        storage::toast(s, format!("Deleted session \u{201c}{}\u{201d}.", removed.name));
    }
}

fn modal_shell(key: &'static str, width: f32, body: El, p: Palette) -> El {
    let mut dim = if p.dark { Color::BLACK } else { theme::hex_color("#18181e") };
    dim.a = if p.dark { 0.56 } else { 0.28 };
    let shadow = Color {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: if p.dark { 0.48 } else { 0.14 },
    };
    let panel = col()
        .key(key)
        .role("dialog")
        .w(width)
        .radius(12.0)
        .fill(p.surface_overlay)
        .border(1.0, p.border_strong)
        .shadow(18.0, 48.0, shadow)
        .clip_rounded(12.0)
        .on_press(|_: &mut AppState| {})
        .child(body);
    el().w_full()
        .h_full()
        .absolute(0.0, 0.0)
        .center()
        .fill(dim)
        .on_press(close)
        .on_escape(|s: &mut AppState, _| close(s))
        .child(panel)
}

fn primary_btn(key: &str, label: &str, enabled: bool, p: Palette, on_press: impl Fn(&mut AppState) + 'static) -> El {
    let mut b = row()
        .key(key.to_owned())
        .role("button")
        .label(label.to_owned())
        .focusable(enabled)
        .disabled(!enabled)
        .h(30.0)
        .px(14.0)
        .center()
        .radius(6.0)
        .child(
            text(label.to_owned())
                .font(fs_bold(12.5))
                .color(if enabled { p.accent_fg } else { p.text_faint }),
        );
    if enabled {
        b = b.fill(p.accent).hover(p.accent_hover).on_press(on_press);
    } else {
        b = b.fill(p.surface_raised).border(1.0, p.border);
    }
    b
}

fn secondary_btn(key: &str, label: &str, enabled: bool, p: Palette, on_press: impl Fn(&mut AppState) + 'static) -> El {
    let mut b = row()
        .key(key.to_owned())
        .role("button")
        .label(label.to_owned())
        .focusable(enabled)
        .disabled(!enabled)
        .h(30.0)
        .px(12.0)
        .center()
        .radius(6.0)
        .fill(if enabled { p.surface } else { p.surface_raised })
        .border(1.0, if enabled { p.border_strong } else { p.border })
        .child(
            text(label.to_owned())
                .font(fs_medium(12.5))
                .color(if enabled { p.text } else { p.text_faint }),
        );
    if enabled {
        b = b.hover(p.hover).on_press(on_press);
    }
    b
}

pub(super) fn dialog_view(s: &AppState, p: Palette) -> Option<El> {
    let dialog = s.explorer.tools.dialog.as_ref()?;
    match dialog {
        ToolDialog::Convert {
            inputs,
            targets,
            selected,
            running,
            error,
        } => {
            let subtitle = if inputs.len() == 1 {
                inputs[0]
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| inputs[0].display().to_string())
            } else {
                format!("{} selected files", inputs.len())
            };
            let mut list = col().w_full().gap(4.0).max_h(260.0).scroll(ScrollSpec::default());
            for (idx, target) in targets.iter().enumerate() {
                let active = idx == *selected;
                list = list.child(
                    row()
                        .key(format!("convert-opt-{idx}"))
                        .role("radio")
                        .label(target.label())
                        .checked(active)
                        .focusable(!*running)
                        .w_full()
                        .h(34.0)
                        .px(10.0)
                        .gap(8.0)
                        .center_y()
                        .radius(6.0)
                        .fill(if active { p.accent_surface } else { p.surface })
                        .border(1.0, if active { p.accent_text } else { p.border })
                        .hover(p.hover)
                        .on_press(move |s: &mut AppState| {
                            if let Some(ToolDialog::Convert { selected, running, .. }) =
                                &mut s.explorer.tools.dialog
                            {
                                if !*running {
                                    *selected = idx;
                                }
                            }
                        })
                        .child(
                            text(target.label())
                                .font(fs_medium(12.5))
                                .color(p.text)
                                .grow(1.0)
                                .min_w(0.0)
                                .truncate(),
                        )
                        .child(
                            text(target.category())
                                .font(fs(11.0))
                                .color(p.text_muted),
                        ),
                );
            }
            let mut content = col()
                .w_full()
                .padding(18.0)
                .gap(12.0)
                .child(
                    row()
                        .w_full()
                        .gap(10.0)
                        .center_y()
                        .child(icons::swap(18.0, p.accent_text))
                        .child(
                            col()
                                .grow(1.0)
                                .min_w(0.0)
                                .gap(2.0)
                                .child(text("Convert file format").font(fs_bold(15.0)).color(p.text))
                                .child(text(subtitle).font(fs(12.0)).color(p.text_muted).truncate()),
                        )
                        .child(tool("Close", icons::close_x(14.0, p.text_muted), p).on_press(close)),
                )
                .child(list)
                .child(
                    text("Output is saved beside the original file without overwriting existing files.")
                        .font(fs(11.5))
                        .color(p.text_faint)
                        .wrap(),
                );
            if let Some(err) = error {
                content = content.child(
                    text(err.clone())
                        .font(fs(12.0))
                        .color(p.error_fg)
                        .w_full()
                        .wrap(),
                );
            }
            let footer = row()
                .w_full()
                .px(18.0)
                .py(12.0)
                .justify_end()
                .gap(8.0)
                .fill(p.surface)
                .child(secondary_btn("convert-cancel", "Cancel", !*running, p, close))
                .child(primary_btn(
                    "convert-go",
                    if *running { "Converting…" } else { "Convert" },
                    !*running,
                    p,
                    run_conversion,
                ));
            Some(modal_shell(
                "convert-dialog",
                470.0,
                col().w_full().child(content).child(h_div(p.border)).child(footer),
                p,
            ))
        }
        ToolDialog::FileLocks {
            target,
            loading,
            report,
            error,
        } => {
            let target_str = target.to_string_lossy().into_owned();
            let refresh_target = target.clone();
            let mut body_list = col().w_full().gap(6.0).max_h(280.0).scroll(ScrollSpec::default());
            if *loading {
                body_list = body_list.child(
                    text("Checking open handles and processes…")
                        .font(fs(12.5))
                        .color(p.text_muted)
                        .padding(10.0),
                );
            } else if let Some(err) = error {
                body_list = body_list.child(
                    text(err.clone())
                        .font(fs(12.5))
                        .color(p.error_fg)
                        .padding(10.0)
                        .wrap(),
                );
            } else if let Some(rep) = report {
                if rep.locks.is_empty() {
                    body_list = body_list.child(
                        row()
                            .w_full()
                            .padding(12.0)
                            .gap(8.0)
                            .center_y()
                            .radius(7.0)
                            .fill(p.surface)
                            .border(1.0, p.border)
                            .child(icons::check(16.0, p.accent_text))
                            .child(
                                text("No running process is currently holding an open lock on this path.")
                                    .font(fs(12.5))
                                    .color(p.text)
                                    .grow(1.0)
                                    .wrap(),
                            ),
                    );
                } else {
                    for entry in &rep.locks {
                        let pid = entry.pid;
                        let name = entry.name.clone();
                        let name_force = entry.name.clone();
                        let protected = entry.is_self || entry.app_type == "Critical system";
                        let mut r = row()
                            .key(format!("lock-pid-{pid}"))
                            .w_full()
                            .px(10.0)
                            .py(8.0)
                            .gap(8.0)
                            .center_y()
                            .radius(7.0)
                            .fill(p.surface)
                            .border(1.0, p.border)
                            .child(
                                col()
                                    .grow(1.0)
                                    .min_w(0.0)
                                    .gap(2.0)
                                    .child(
                                        row()
                                            .gap(8.0)
                                            .center_y()
                                            .child(
                                                text(entry.name.clone())
                                                    .font(fs_medium(12.5))
                                                    .color(p.text)
                                                    .truncate(),
                                            )
                                            .child(
                                                text(format!("PID {pid}"))
                                                    .font(fs(11.5).mono())
                                                    .color(p.text_muted),
                                            ),
                                    )
                                    .child(
                                        text(format!("{} · {}", entry.app_type, entry.detail))
                                            .font(fs(11.5))
                                            .color(p.text_faint)
                                            .truncate(),
                                    ),
                            );
                        if protected {
                            r = r.child(
                                text(if entry.is_self { "This app" } else { "Protected" })
                                    .font(fs(11.5))
                                    .color(p.text_faint),
                            );
                        } else {
                            r = r
                                .child(secondary_btn(
                                    &format!("lock-end-{pid}"),
                                    "End",
                                    true,
                                    p,
                                    move |s| end_locking_process(s, pid, name.clone(), false),
                                ))
                                .child(
                                    row()
                                        .key(format!("lock-force-{pid}"))
                                        .role("button")
                                        .label("Force end")
                                        .focusable(true)
                                        .h(30.0)
                                        .px(10.0)
                                        .center()
                                        .radius(6.0)
                                        .hover(p.error_surface)
                                        .on_press(move |s: &mut AppState| {
                                            end_locking_process(s, pid, name_force.clone(), true);
                                        })
                                        .child(text("Force").font(fs_medium(12.0)).color(p.error_fg)),
                                );
                        }
                        body_list = body_list.child(r);
                    }
                }
                if rep.scanned_files > 1 {
                    body_list = body_list.child(
                        text(format!(
                            "Checked {} file(s) inside {}.",
                            format_count(rep.scanned_files),
                            rep.target.display()
                        ))
                        .font(fs(11.5))
                        .color(p.text_faint)
                        .pt(4.0)
                        .wrap(),
                    );
                }
                if let Some(note) = &rep.note {
                    body_list = body_list.child(
                        text(note.clone())
                            .font(fs(11.5))
                            .color(p.text_faint)
                            .pt(4.0)
                            .wrap(),
                    );
                }
            }
            let content = col()
                .w_full()
                .padding(18.0)
                .gap(12.0)
                .child(
                    row()
                        .w_full()
                        .gap(10.0)
                        .center_y()
                        .child(icons::lock(18.0, p.accent_text))
                        .child(
                            col()
                                .grow(1.0)
                                .min_w(0.0)
                                .gap(2.0)
                                .child(text("Who is using this?").font(fs_bold(15.0)).color(p.text))
                                .child(
                                    text(target_str.clone())
                                        .font(fs(11.5))
                                        .color(p.text_muted)
                                        .help(target_str)
                                        .truncate(),
                                ),
                        )
                        .child(tool("Close", icons::close_x(14.0, p.text_muted), p).on_press(close)),
                )
                .child(body_list);
            let footer = row()
                .w_full()
                .px(18.0)
                .py(12.0)
                .justify_end()
                .gap(8.0)
                .fill(p.surface)
                .child(secondary_btn(
                    "locks-refresh",
                    "Refresh",
                    !*loading,
                    p,
                    move |s| open_file_locks(s, refresh_target.clone()),
                ))
                .child(primary_btn("locks-close", "Done", true, p, close));
            Some(modal_shell(
                "file-locks-dialog",
                540.0,
                col().w_full().child(content).child(h_div(p.border)).child(footer),
                p,
            ))
        }
        ToolDialog::Sessions { name, error } => {
            let tab_count = s.explorer.local.items.len();
            let split_note = if s.explorer.pane.path.is_some() {
                " + split pane"
            } else {
                ""
            };
            let mut list = col().w_full().gap(6.0).max_h(240.0).scroll(ScrollSpec::default());
            if s.settings.explorer_sessions.is_empty() {
                list = list.child(
                    text("No saved tab sessions yet. Save your current tabs above to reopen them in one click.")
                        .font(fs(12.0))
                        .color(p.text_muted)
                        .padding(8.0)
                        .wrap(),
                );
            } else {
                for (idx, sess) in s.settings.explorer_sessions.iter().enumerate() {
                    let meta = format!(
                        "{} tab(s){}",
                        sess.tabs.len(),
                        if sess.split.is_some() { " · Split pane" } else { "" }
                    );
                    list = list.child(
                        row()
                            .key(format!("session-row-{idx}"))
                            .w_full()
                            .px(10.0)
                            .py(8.0)
                            .gap(8.0)
                            .center_y()
                            .radius(7.0)
                            .fill(p.surface)
                            .border(1.0, p.border)
                            .child(
                                col()
                                    .grow(1.0)
                                    .min_w(0.0)
                                    .gap(2.0)
                                    .child(text(sess.name.clone()).font(fs_medium(12.5)).color(p.text).truncate())
                                    .child(text(meta).font(fs(11.5)).color(p.text_muted)),
                            )
                            .child(primary_btn(
                                &format!("session-restore-{idx}"),
                                "Restore",
                                true,
                                p,
                                move |s| restore_session(s, idx),
                            ))
                            .child(
                                tool("Delete session", icons::trash_can(14.0, p.error_fg), p)
                                    .key(format!("session-delete-{idx}"))
                                    .on_press(move |s: &mut AppState| delete_session(s, idx)),
                            ),
                    );
                }
            }
            let input_row = row()
                .w_full()
                .gap(8.0)
                .center_y()
                .child(
                    row()
                        .grow(1.0)
                        .min_w(0.0)
                        .h(32.0)
                        .px(10.0)
                        .center_y()
                        .radius(6.0)
                        .fill(p.input_bg)
                        .border(1.0, p.input)
                        .child(
                            text_input(name, fs(13.0))
                                .key("session-name-input")
                                .label("Session name")
                                .single_line()
                                .w_full()
                                .placeholder("Session name (e.g. Work, Media)…", p.text_faint)
                                .color(p.text)
                                .on_edit(|s: &mut AppState| {
                                    if let Some(ToolDialog::Sessions { name, error }) =
                                        &mut s.explorer.tools.dialog
                                    {
                                        *error = None;
                                        name
                                    } else {
                                        &mut s.explorer.name
                                    }
                                })
                                .on_submit(|s: &mut AppState, _| save_current_session(s)),
                        ),
                )
                .child(primary_btn(
                    "session-save",
                    "Save current",
                    tab_count > 0,
                    p,
                    save_current_session,
                ));
            let mut content = col()
                .w_full()
                .padding(18.0)
                .gap(12.0)
                .child(
                    row()
                        .w_full()
                        .gap(10.0)
                        .center_y()
                        .child(icons::bookmark(18.0, p.accent_text))
                        .child(
                            col()
                                .grow(1.0)
                                .min_w(0.0)
                                .gap(2.0)
                                .child(text("Explorer tab sessions").font(fs_bold(15.0)).color(p.text))
                                .child(
                                    text(format!("Current workspace: {tab_count} local tab(s){split_note}"))
                                        .font(fs(12.0))
                                        .color(p.text_muted),
                                ),
                        )
                        .child(tool("Close", icons::close_x(14.0, p.text_muted), p).on_press(close)),
                )
                .child(input_row);
            if let Some(err) = error {
                content = content.child(text(err.clone()).font(fs(12.0)).color(p.error_fg).wrap());
            }
            content = content.child(h_div(p.border)).child(list);
            let footer = row()
                .w_full()
                .px(18.0)
                .py(12.0)
                .justify_end()
                .fill(p.surface)
                .child(secondary_btn("sessions-close", "Close", true, p, close));
            Some(modal_shell(
                "sessions-dialog",
                500.0,
                col().w_full().child(content).child(h_div(p.border)).child(footer),
                p,
            ))
        }
        ToolDialog::TagPicker { paths, current } => {
            let mut swatches = row().w_full().gap(8.0).flex_wrap();
            let custom = s.settings.storage_tools.tag_colors.keys()
                .filter(|name| shelf::tag_info(name).is_none())
                .map(|name| (name.as_str(), name.as_str()));
            for (tid, label) in shelf::TAGS.iter().map(|&(id, label, _)| (id, label)).chain(custom) {
                let active = current.as_deref() == Some(tid);
                let color = shelf::tag_color(s, tid);
                let tid = tid.to_owned();
                swatches = swatches.child(
                    row()
                        .key(format!("tag-pick-{tid}"))
                        .role("button")
                        .label(label.to_owned())
                        .focusable(true)
                        .h(34.0)
                        .px(12.0)
                        .gap(8.0)
                        .center_y()
                        .radius(7.0)
                        .fill(if active { p.accent_surface } else { p.surface })
                        .border(if active { 2.0 } else { 1.0 }, if active { color } else { p.border })
                        .hover(p.hover)
                        .on_press(move |s: &mut AppState| {
                            if let Some(ToolDialog::TagPicker { paths, .. }) =
                                s.explorer.tools.dialog.take()
                            {
                                shelf::set_tag(s, &paths, Some(&tid));
                            }
                        })
                        .child(el().size(10.0, 10.0).radius(5.0).fill(color))
                        .child(text(label.to_owned()).max_w(260.).truncate().font(fs_medium(12.5)).color(p.text)),
                );
            }
            let content = col()
                .w_full()
                .padding(18.0)
                .gap(12.0)
                .child(
                    row()
                        .w_full()
                        .gap(10.0)
                        .center_y()
                        .child(icons::tag(17.0, p.accent_text))
                        .child(
                            col()
                                .grow(1.0)
                                .min_w(0.0)
                                .gap(2.0)
                                .child(text("Color tag").font(fs_bold(15.0)).color(p.text))
                                .child(
                                    text(format!(
                                        "{} item(s) selected · filter anytime with tag:<color>",
                                        paths.len()
                                    ))
                                    .font(fs(11.5))
                                    .color(p.text_muted),
                                ),
                        )
                        .child(tool("Close", icons::close_x(14.0, p.text_muted), p).on_press(close)),
                )
                .child(swatches.max_h(210.0).scroll(rune::ScrollSpec::default()));
            let footer = row()
                .w_full()
                .px(18.0)
                .py(12.0)
                .justify_between()
                .fill(p.surface)
                .child(secondary_btn("tag-clear", "Clear tag", true, p, |s| {
                    if let Some(ToolDialog::TagPicker { paths, .. }) =
                        s.explorer.tools.dialog.take()
                    {
                        shelf::set_tag(s, &paths, None);
                    }
                }))
                .child(secondary_btn("tag-cancel", "Cancel", true, p, close));
            Some(modal_shell(
                "tag-picker-dialog",
                420.0,
                col().w_full().child(content).child(h_div(p.border)).child(footer),
                p,
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_save_restore_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();

        let mut s = AppState::default();
        browse_hit(&mut s, a.to_str().unwrap(), true);
        split::open(&mut s, b.clone());
        open_sessions_dialog(&mut s);
        if let Some(ToolDialog::Sessions { name, .. }) = &mut s.explorer.tools.dialog {
            *name = TextEdit::new("Workspace A");
        }
        save_current_session(&mut s);
        assert_eq!(s.settings.explorer_sessions.len(), 1);
        assert_eq!(s.settings.explorer_sessions[0].name, "Workspace A");
        assert_eq!(
            s.settings.explorer_sessions[0].split.as_deref(),
            Some(b.to_string_lossy().as_ref())
        );

        split::close(&mut s);
        restore_session(&mut s, 0);
        assert_eq!(s.explorer.path(), a.to_string_lossy());
        assert_eq!(s.explorer.pane.path.as_deref(), Some(b.as_path()));

        delete_session(&mut s, 0);
        assert!(s.settings.explorer_sessions.is_empty());
    }

    #[test]
    fn address_shortcuts_and_safe_commands() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = AppState::default();
        browse_hit(&mut s, dir.path().to_str().unwrap(), true);
        assert!(expand_address_shortcuts("~").is_some());
        assert!(try_run_address_command(&mut s, "code ."));
        assert!(!try_run_address_command(&mut s, "code . && whoami"));
        assert!(!try_run_address_command(&mut s, "not-a-valid-command"));
    }
}
