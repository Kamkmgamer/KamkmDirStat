use super::*;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    NewFolder,
    Cut,
    Copy,
    Paste,
    Rename,
    Delete,
    Analyze,
}

impl Action {
    fn control(self) -> (&'static str, &'static str, fn(f32, rune::Color) -> El) {
        match self {
            Self::NewFolder => (
                "browse-new-folder",
                "New folder (Ctrl+Shift+N)",
                icons::plus,
            ),
            Self::Cut => ("browse-cut", "Cut (Ctrl+X)", icons::cut),
            Self::Copy => ("browse-copy", "Copy (Ctrl+C)", icons::copy),
            Self::Paste => ("browse-paste", "Paste (Ctrl+V)", icons::paste),
            Self::Rename => ("browse-rename", "Rename (F2)", icons::pen),
            Self::Delete => ("browse-delete", "Move to trash (Delete)", icons::trash_can),
            Self::Analyze => ("browse-analyze", "Analyze folder in Storage", icons::scan),
        }
    }

    fn success(self) -> &'static str {
        match self {
            Self::NewFolder => "Folder created",
            Self::Cut => "Cut",
            Self::Copy => "Copied",
            Self::Paste => "Pasted",
            Self::Rename => "Renamed",
            Self::Delete => "Moved to trash",
            Self::Analyze => "Scan started",
        }
    }

    fn failure(self) -> &'static str {
        match self {
            Self::NewFolder => "Folder creation failed",
            Self::Cut => "Cut failed",
            Self::Copy => "Copy failed",
            Self::Paste => "Paste stopped",
            Self::Rename => "Rename stopped",
            Self::Delete => "Could not move to trash",
            Self::Analyze => "Scan failed",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tone {
    Pending,
    Notice,
    Success,
    Error,
}

pub(super) struct Feedback {
    action: Action,
    machine: MachineTab,
    title: &'static str,
    detail: String,
    tone: Tone,
    expires: Instant,
}

fn show(s: &mut AppState, action: Action, title: &'static str, detail: String, tone: Tone) {
    s.explorer.feedback = Some(Feedback {
        action,
        machine: if action == Action::Analyze {
            s.machine_tab
        } else {
            MachineTab::Local
        },
        title,
        detail,
        tone,
        expires: Instant::now() + Duration::from_secs(if tone == Tone::Error { 8 } else { 3 }),
    });
}

pub(super) fn result(s: &mut AppState, action: Action, result: &Result<String, String>) {
    match result {
        Ok(message) => show(s, action, action.success(), message.clone(), Tone::Success),
        Err(error) => show(s, action, action.failure(), error.clone(), Tone::Error),
    }
}

pub(super) fn notice(s: &mut AppState, action: Action, title: &'static str, detail: &str) {
    show(s, action, title, detail.to_owned(), Tone::Notice);
}

pub(super) fn poll(browser: &mut Explorer, tx: &mut Tx) -> bool {
    let Some(feedback) = &browser.feedback else {
        return false;
    };
    let wait = feedback.expires.saturating_duration_since(Instant::now());
    if wait.is_zero() {
        browser.feedback = None;
        true
    } else {
        tx.wake_after(wait);
        false
    }
}

fn feedback(s: &AppState) -> Option<&Feedback> {
    s.explorer
        .feedback
        .as_ref()
        .filter(|feedback| feedback.machine == s.machine_tab)
}

pub(super) fn searching_drives(s: &AppState) -> bool {
    let storage = storage::sw(s);
    storage.scope == storage::FindScope::Drives
        && storage.files_mode
        && storage.searching
        && storage.search_text == s.explorer.filter.text
}

fn scan_active(s: &AppState) -> bool {
    match s.machine_tab {
        MachineTab::Local => s.local.scanning,
        MachineTab::Remote => s.server.scan_active,
    }
}

fn pending(s: &AppState, action: Action) -> Option<&'static str> {
    if action == Action::Analyze && scan_active(s) {
        Some("View scan")
    } else if s.explorer.job_action == Some(action) {
        Some(match action {
            Action::NewFolder => "Creating…",
            Action::Paste => "Pasting…",
            Action::Rename => "Renaming…",
            _ => "Moving to trash…",
        })
    } else if action == Action::Delete
        && s.storage_ui.confirm.as_ref().is_some_and(|confirm| {
            matches!(&confirm.action, storage::PendingAction::RecycleLive(_))
        })
    {
        Some("Confirm move")
    } else {
        transfers::toolbar_status(&s.explorer, action)
    }
}

fn control(s: &AppState, p: Palette, action: Action, caption: &str, disabled: Option<&str>) -> El {
    let (key, label, icon) = action.control();
    let feedback = feedback(s).filter(|feedback| feedback.action == action);
    let pending = pending(s, action);
    let tone = pending
        .map(|_| Tone::Pending)
        .or_else(|| feedback.map(|feedback| feedback.tone));
    let caption = pending
        .or_else(|| feedback.map(|feedback| feedback.title))
        .unwrap_or(caption);
    let help = pending
        .filter(|_| action == Action::Analyze)
        .map(|_| "Open scan progress in Storage")
        .or_else(|| feedback.map(|feedback| feedback.detail.as_str()))
        .or(disabled)
        .unwrap_or(label);
    let ink = match tone {
        Some(Tone::Error) => p.error_fg,
        Some(_) => p.accent_text,
        None if disabled.is_some() => p.text_faint,
        None => p.text,
    };
    let icon = match tone {
        Some(Tone::Success) => icons::check,
        Some(Tone::Error) => icons::x,
        _ => icon,
    };
    let mut control = row()
        .key(key)
        .role("button")
        .label(if tone.is_some() {
            format!("{label}, {caption}")
        } else {
            label.to_owned()
        })
        .help(help.to_owned())
        .focusable(disabled.is_none())
        .disabled(disabled.is_some())
        .h(30.0)
        .px(7.0)
        .gap(5.0)
        .center()
        .radius(5.0)
        .hover(p.hover)
        .child(icon(16.0, ink));
    if tone.is_some_and(|tone| tone != Tone::Error) {
        control = control.fill(p.accent_surface);
    }
    if !caption.is_empty() {
        let mut label = text(caption.to_owned())
            .font(fs(12.0))
            .color(ink)
            .truncate();
        if tone.is_some() {
            label = label.key(format!("{key}-feedback")).role("status");
        }
        control = control.child(label);
    }
    control
}

fn naming_form(browser: &Explorer, kind: Prompt, p: Palette) -> El {
    let multi = kind == Prompt::Rename && browser.selected.len() > 1;
    let title = if kind == Prompt::Folder {
        "Create folder"
    } else {
        "Rename"
    };
    let input_label = if kind == Prompt::Folder {
        "Folder name"
    } else if multi {
        "Name pattern"
    } else {
        "New name"
    };
    let controls = toolbar(p)
        .child(field(
            &browser.name,
            "browse-name",
            input_label,
            p,
            |s| {
                s.explorer.prompt_error = None;
                &mut s.explorer.name
            },
            submit,
        ))
        .child(button(title, p, submit).key("browse-name-submit"))
        .child(button("Cancel", p, |s| s.explorer.prompt = None));
    let mut body = col().w_full().min_w(0.0).child(controls);
    if let Some(error) = &browser.prompt_error {
        body = body.child(error_line("browse-name-error", error, p));
    }
    if multi {
        body = body.child(rename::preview(browser, p));
    }
    body
}

fn error_line(key: &'static str, message: &str, p: Palette) -> El {
    row()
        .w_full()
        .min_w(0.0)
        .px(10.0)
        .py(4.0)
        .gap(7.0)
        .center_y()
        .fill(p.surface)
        .child(icons::x(14.0, p.error_fg))
        .child(
            text(message.to_owned())
                .key(key)
                .role("status")
                .font(fs(12.0))
                .color(p.error_fg)
                .grow(1.0)
                .min_w(0.0)
                .wrap_anywhere(),
        )
}

pub(super) fn view(s: &AppState, p: Palette, width: f32) -> El {
    let browser = &s.explorer;
    if let Some(kind) = browser.prompt {
        return naming_form(browser, kind, p);
    }
    let mut tools = row()
        .key("browse-action-strip")
        .scroll_x()
        .grow(1.0)
        .min_w(0.0)
        .center_y()
        .gap(2.0);
    let unavailable = if browser.loading {
        Some("Wait for this folder to load")
    } else {
        browser.error.as_ref().map(|_| "This folder is unavailable")
    };
    let needs_selection = unavailable.or_else(|| {
        browser
            .selected
            .is_empty()
            .then_some("Select one or more items")
    });
    let blocked = (browser.busy || transfers::busy(browser) || archive::busy(s))
        .then_some("Wait for the current operation to finish");
    let single = browser.selected.len() == 1;
    let divider = || el().w(1.0).h(18.0).fill(p.border);
    if s.machine_tab == MachineTab::Local {
        let naming = |action, caption, kind, disabled| {
            control(s, p, action, caption, disabled).on_press_tx(move |s: &mut AppState, tx| {
                prompt(s, kind);
                tx.focus_when_shown("browse-name", true);
            })
        };
        let split = browser.pane.path.is_some();
        let split_label = if split {
            "Close second pane (F6)"
        } else {
            "Open second pane (F6)"
        };
        let mut pane = tool(
            split_label,
            icons::panel(16.0, if split { p.accent_text } else { p.text }),
            p,
        )
        .key("browse-split")
        .checked(split)
        .on_press(split::toggle);
        if split {
            pane = pane.fill(p.accent_surface);
            if width >= 540.0 {
                pane = pane
                    .w(77.0)
                    .gap(5.0)
                    .child(text("Split on").font(fs(12.0)).color(p.accent_text));
            }
        }
        let can_paste = native_clipboard(s) || browser.clipboard.is_some();
        let paste_disabled = unavailable
            .or_else(|| {
                browser
                    .busy
                    .then_some("Wait for the current operation to finish")
            })
            .or_else(|| (!can_paste).then_some("Cut or copy files to paste"));
        tools = tools
            .child(naming(
                Action::NewFolder,
                if width < 390.0 { "" } else { "New folder" },
                Prompt::Folder,
                unavailable.or(blocked),
            ))
            .child(pane)
            .child(divider())
            .child(
                control(s, p, Action::Cut, "", needs_selection)
                    .on_press(|s: &mut AppState| clipboard(s, true)),
            )
            .child(
                control(s, p, Action::Copy, "", needs_selection)
                    .on_press(|s: &mut AppState| clipboard(s, false)),
            )
            .child(control(s, p, Action::Paste, "", paste_disabled).on_press(paste))
            .child(naming(
                Action::Rename,
                "",
                Prompt::Rename,
                needs_selection.or(blocked),
            ))
            .child(
                control(s, p, Action::Delete, "", needs_selection.or(blocked))
                    .on_press(ask_recycle),
            )
            .child(divider());
    } else if single && !browser.entry(*browser.selected.first().unwrap()).dir {
        tools = tools.child(button("Download copy", p, download));
    }
    let two_local_files = s.machine_tab == MachineTab::Local
        && browser.selected.len() == 2
        && browser.selected.iter().all(|&i| !browser.entry(i).dir);
    let can_preview = (single || two_local_files) && unavailable.is_none();
    tools = tools.child(
        tool(
            if two_local_files {
                "Compare selected files (Space)"
            } else {
                "Preview (Space)"
            },
            if two_local_files {
                icons::diff(16.0, if can_preview { p.text } else { p.text_faint })
            } else {
                icons::preview(16.0, if can_preview { p.text } else { p.text_faint })
            },
            p,
        )
        .checked(browser.preview_showing())
        .focusable(can_preview)
        .disabled(!can_preview)
        .help(if two_local_files {
            "Compare 2 selected files (Space)"
        } else if can_preview {
            "Preview selection (Space)"
        } else {
            "Select one item to preview or two files to diff"
        })
        .on_press(preview),
    );
    let analyze_disabled = if scan_active(s) { None } else { unavailable };
    tools = tools.child(control(s, p, Action::Analyze, "Analyze", analyze_disabled).on_press(scan));
    if s.machine_tab == MachineTab::Local && storage::drives_search_available() {
        let searching = searching_drives(s);
        let (caption, title) = if searching {
            ("View search", "Open drive search in Storage")
        } else {
            ("Search drives", "Search all drives with the current filter")
        };
        let ink = if searching { p.accent_text } else { p.text };
        let key = "browse-search-drives";
        let mut search = tool(title, icons::search(16.0, ink), p)
            .key(key)
            .on_press(search_drives);
        if searching || width >= 540.0 {
            search = search
                .w(105.0)
                .gap(5.0)
                .child(text(caption).font(fs(12.0)).color(ink).truncate());
        }
        tools = tools.child(if searching {
            search.fill(p.accent_surface)
        } else {
            search
        });
    }
    if s.machine_tab == MachineTab::Local {
        tools = tools.child(divider());
        let compress_disabled = needs_selection.or(blocked);
        let can_compress = compress_disabled.is_none();
        tools = tools.child(
            tool(
                compress_disabled.unwrap_or("Compress selected items into an archive"),
                icons::archive(16.0, if can_compress { p.text } else { p.text_faint }),
                p,
            )
            .key("browse-compress")
            .focusable(can_compress)
            .disabled(!can_compress)
            .on_press(|s: &mut AppState| {
                let b = &s.explorer;
                let inputs: Vec<PathBuf> = b
                    .selected
                    .iter()
                    .map(|&i| PathBuf::from(b.full(i)))
                    .collect();
                let dest = PathBuf::from(b.path());
                archive::open_create_dialog(s, inputs, dest);
            }),
        );
        if single && unavailable.is_none() {
            let idx = *browser.selected.first().unwrap();
            let entry = browser.entry(idx);
            if !entry.dir
                && crate::backend::archive::is_archive_path(Path::new(entry.name.as_ref()))
            {
                let can_extract = blocked.is_none();
                tools = tools.child(
                    tool(
                        blocked.unwrap_or("Extract archive to folder"),
                        icons::download(16.0, if can_extract { p.text } else { p.text_faint }),
                        p,
                    )
                    .key("browse-extract")
                    .focusable(can_extract)
                    .disabled(!can_extract)
                    .on_press(|s: &mut AppState| {
                        let Some(&i) = s.explorer.selected.first() else {
                            return;
                        };
                        let path = PathBuf::from(s.explorer.full(i));
                        archive::start_extract(
                            s,
                            path,
                            crate::backend::archive::ExtractDestination::Subfolder,
                            Vec::new(),
                            None,
                            false,
                        );
                    }),
                );
            }
        }
        let shelf_count = browser.shelf.items.len();
        let shelf_active = browser.shelf.open || shelf_count > 0;
        let mut shelf_btn = tool(
            if shelf_count > 0 {
                "Toggle Shelf staging basket (Ctrl+Shift+S)"
            } else {
                "Open Shelf staging basket (Ctrl+Shift+S)"
            },
            icons::tray(16.0, if shelf_active { p.accent_text } else { p.text }),
            p,
        )
        .key("browse-shelf")
        .checked(shelf_active)
        .on_press(shelf::toggle);
        if shelf_count > 0 {
            shelf_btn = shelf_btn
                .fill(p.accent_surface)
                .w(54.0)
                .gap(4.0)
                .child(text(format!("{shelf_count}")).font(fs_medium(11.5)).color(p.accent_text));
        }
        tools = tools
            .child(shelf_btn)
            .child(
                tool("Saved tab sessions", icons::bookmark(16.0, p.text), p)
                    .key("browse-sessions")
                    .on_press(tools::open_sessions_dialog),
            );
    }
    let bar = toolbar(p).child(tools);
    if let Some(error) = feedback(s)
        .filter(|feedback| feedback.tone == Tone::Error && pending(s, feedback.action).is_none())
    {
        col().w_full().min_w(0.0).child(bar).child(error_line(
            "browse-action-error",
            &error.detail,
            p,
        ))
    } else {
        bar
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(s: &AppState, _: &mut rune::Cx<AppState>) -> El {
        view(s, s.palette(true), 350.0)
    }

    #[test]
    fn toolbar_reports_clipboard_and_folder_results_in_place() {
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("destination");
        let source = root.path().join("report.txt");
        std::fs::create_dir(&destination).unwrap();
        std::fs::write(&source, "report").unwrap();
        let mut s = AppState::default();
        browse_hit(&mut s, source.to_str().unwrap(), false);
        let index = (0..s.explorer.order.len())
            .find(|&i| s.explorer.entry(i).name.as_ref() == "report.txt")
            .unwrap();
        s.explorer.select(index, false, false);
        let mut rt = rune::Runtime::new(s, render, (350.0, 140.0), rune::Env::new(true, 1.0));
        rt.frame(0.0);

        rt.click("browse-copy");
        assert!(rt.find("browse-copy-feedback").is_some());
        rt.update(|s, _| visit(s, destination.to_string_lossy().into_owned()));
        rt.click("browse-paste");
        assert!(rt.find("browse-paste-feedback").is_some());
        assert_eq!(
            std::fs::read_to_string(destination.join("report.txt")).unwrap(),
            "report"
        );
        let ([left, _, width, _], _) = rt.presented("browse-action-strip").unwrap();
        assert!(left >= 0.0 && left + width <= 350.0);

        rt.click("browse-new-folder");
        assert!(rt.find("browse-name").is_some());
        rt.click("browse-name-submit");
        assert!(rt.find("browse-name-error").is_some());
        rt.update(|s, _| s.explorer.name = TextEdit::new("Archive"));
        rt.click("browse-name-submit");
        assert!(destination.join("Archive").is_dir());
        assert!(rt.find("browse-new-folder-feedback").is_some());
        rt.update(|s, tx| {
            s.explorer.feedback.as_mut().unwrap().expires = Instant::now();
            assert!(poll(&mut s.explorer, tx));
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("browse-new-folder-feedback").is_none());
    }

    #[test]
    fn analyze_opens_progress_for_an_existing_scan() {
        let mut s = AppState::default();
        s.active_tab = ViewTab::Explorer;
        s.local.scanning = true;
        let mut rt = rune::Runtime::new(s, render, (350.0, 140.0), rune::Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("browse-analyze-feedback").is_some());
        rt.click("browse-analyze");
        assert_eq!(rt.state.active_tab, ViewTab::Storage);
        assert!(rt.state.local.scanning);
    }
}
