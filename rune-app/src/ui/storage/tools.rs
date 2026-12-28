//! Local scan tools. Foreground jobs read an immutable scan snapshot on a worker.
//! Scheduled snapshots never replace a workspace or start a cleanup.
mod analysis;
mod documents;
mod hardware;
use super::{AppState, MachineTab, Palette, btn_sm, close_btn, fs, fs_medium, icons, rule, snapshots, st};
use crate::backend::{
    drives::DriveKind,
    scanner::{self, ScanProgress},
};
use crate::format::format_bytes;
use crate::ui::{history_state::date_time_label, state::ViewTab};
use analysis::{Report, Task};
use rune::{El, FileDialogOptions, ScrollSpec, TextEdit, Tx, col, row, text, text_input};
use std::{
    collections::HashSet,
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Default, PartialEq, Eq, Clone, Copy, Debug)]
enum Page {
    #[default]
    Search,
    Analyze,
    Automation,
    Hardware,
}
#[derive(Default)]
pub(crate) struct State {
    pub open: bool,
    page: Page,
    query: TextEdit,
    tag: TextEdit,
    tag_color: TextEdit,
    exclusions: TextEdit,
    report: Report,
    offset: usize,
    status: String,
    preview: Option<(String, Vec<documents::Line>)>,
    worker: Option<Arc<AtomicBool>>,
    scheduled: Option<Arc<ScanProgress>>,
    last_tick: Option<Instant>,
    low: HashSet<String>,
    schedule_status: String,
}
impl State {
    fn stop(&mut self) {
        if let Some(cancel) = self.worker.take() {
            cancel.store(true, Ordering::Relaxed);
        }
    }
    pub(crate) fn reset_scan(&mut self) {
        self.stop();
        self.open = false;
        self.report = Report::default();
        self.preview = None;
        self.offset = 0;
        self.status.clear();
    }
}
impl Drop for State {
    fn drop(&mut self) {
        self.stop();
        if let Some(p) = &self.scheduled {
            p.cancel();
        }
    }
}
pub(crate) fn open(s: &mut AppState) {
    s.machine_tab = MachineTab::Local;
    s.set_tab(ViewTab::Storage);
    s.tools.open = true;
    s.tools.exclusions.text = s.settings.storage_tools.exclusions.clone();
    if s.local.storage.insights.current.is_none() {
        s.tools.page = Page::Automation;
    }
}
pub(super) fn from_search(s: &mut AppState) {
    open(s);
    s.tools.stop();
    s.tools.page = Page::Search;
    s.tools.query = s.search_edit.clone();
    s.tools.preview = None;
    s.tools.report = Report::default();
    s.tools.status.clear();
}

pub(crate) fn close(s: &mut AppState) {
    if s.tools.preview.take().is_none() {
        s.tools.open = false;
    }
}

pub(crate) fn drives_changed(s: &mut AppState) {
    let threshold = s.settings.storage_tools.free_percent.min(100);
    let mut low = HashSet::new();
    let mut alerts = Vec::new();
    for d in &s.drives {
        if threshold == 0 || d.kind != DriveKind::Fixed || d.total == 0 {
            continue;
        }
        let pct = d.free as f64 * 100. / d.total as f64;
        let was = s.tools.low.contains(&d.path);
        if pct < threshold as f64 + if was { 2. } else { 0. } {
            low.insert(d.path.clone());
            if !was {
                alerts.push(format!("{} has {} free ({pct:.1}%)", d.path, format_bytes(d.free)));
            }
        }
    }
    s.tools.low = low;
    if !alerts.is_empty() {
        s.show_toast("Low disk space".into(), alerts.join(" · "), true);
    }
}

pub(crate) fn poll(s: &mut AppState, tx: &mut Tx) -> bool {
    if !s.settings.keep_scan_history && s.settings.storage_tools.schedule_days != 0 {
        schedule(s, 0);
    }
    let opts = &s.settings.storage_tools;
    if s.shell.exiting
        || (opts.free_percent == 0 && opts.schedule_days == 0)
        || s.handle.is_none()
        || rune::is_headless()
    {
        return false;
    }
    let interval = Duration::from_secs(60);
    if let Some(last) = s.tools.last_tick
        && last.elapsed() < interval
    {
        tx.wake_after(interval.saturating_sub(last.elapsed()));
        return false;
    }
    s.tools.last_tick = Some(Instant::now());
    tx.wake_after(interval);
    if opts.free_percent != 0 {
        s.refresh_drives();
    }
    let opts = &s.settings.storage_tools;
    let now = chrono::Utc::now().timestamp();
    if !matches!(opts.schedule_days, 1 | 7)
        || opts.roots.is_empty()
        || opts.due > now
        || s.tools.scheduled.is_some()
        || s.local.scanning
        || s.local.storage.insights.preparing.is_some()
        || s.storage_ui.deleting
        || s.local.storage.clean.is_some()
    {
        return false;
    }
    let roots = opts.roots.clone();
    let rules = opts.exclusions.clone();
    let Ok(progress) = ScanProgress::filtered(&rules) else {
        return false;
    };
    let work = Arc::new(progress);
    s.tools.scheduled = Some(work.clone());
    s.tools.schedule_status = "Running a scheduled scan…".into();
    st::bg(
        s,
        "scheduled-scan",
        move || -> Result<String, String> {
            let result = scanner::scan_local(&roots, &work).map_err(|e| e.to_string())?;
            let mut keys = result.roots;
            if !rules.is_empty() {
                keys.push(format!("\0filter={rules}"));
            }
            let path = crate::settings::settings_dir().join("scan-history-v1");
            let snap = snapshots::record(&path, &keys, &result.tree, result.error_count, &work.cancelled)
                .map_err(|e| e.to_string())?;
            drop(result.tree);
            let mut msg = format!(
                "{} · {} files · {}",
                date_time_label(snap.header.at),
                snap.header.files,
                format_bytes(snap.header.bytes)
            );
            if snap.header.incomplete {
                msg.push_str(" · Incomplete");
            }
            if let Ok((history, _)) = snapshots::history(&snap, &work.cancelled)
                && let Some(old) = history.first()
                && let Ok(diff) = snapshots::compare(old, &snap, &work.cancelled)
                && let Some(folder) = diff
                    .folders
                    .rows
                    .iter()
                    .find(|f| f.delta() > 0 && !keys.contains(&f.path))
            {
                msg.push_str(&format!(
                    " · {} grew by {}",
                    folder.path,
                    format_bytes(folder.delta() as u64)
                ));
            }
            Ok(msg)
        },
        move |s, result| {
            let cancelled = s.tools.scheduled.take().is_some_and(|p| p.is_cancelled());
            let opts = &mut s.settings.storage_tools;
            if cancelled || opts.schedule_days == 0 {
                s.tools.schedule_status = "Scheduled run stopped.".into();
                return;
            }
            let error = result.is_err();
            opts.due = chrono::Utc::now().timestamp()
                + if error {
                    3600
                } else {
                    i64::from(opts.schedule_days) * 86400
                };
            s.save_prefs();
            let msg = result.unwrap_or_else(|e| e);
            s.tools.schedule_status = msg.clone();
            s.show_toast(
                if error {
                    "Scheduled scan failed"
                } else {
                    "Scheduled scan saved"
                }
                .into(),
                msg,
                error,
            );
        },
    );
    true
}

fn schedule(s: &mut AppState, days: u8) {
    let roots = s.local.storage.meta.roots.clone();
    if days != 0 && (roots.is_empty() || s.local.storage.meta.demo || s.local.storage.meta.archive_path.is_some()) {
        s.tools.status = "Finish a local scan first.".into();
        return;
    }
    if let Some(p) = &s.tools.scheduled {
        p.cancel();
    }
    let opts = &mut s.settings.storage_tools;
    opts.schedule_days = days;
    opts.roots = if days == 0 { vec![] } else { roots };
    opts.due = chrono::Utc::now().timestamp() + 86400 * i64::from(days);
    s.tools.schedule_status.clear();
    if days > 0 {
        s.settings.keep_scan_history = true;
    }
    s.save_prefs();
}

fn job(s: &mut AppState, work: impl FnOnce(&AtomicBool) -> io::Result<Report> + Send + 'static) {
    s.tools.stop();
    s.tools.status = "Working…".into();
    s.tools.report = Report::default();
    s.tools.offset = 0;
    let id = Arc::new(AtomicBool::new(false));
    s.tools.worker = Some(id.clone());
    let cancel = id.clone();
    st::bg(
        s,
        "storage-tools",
        move || work(&cancel),
        move |s, res| {
            if !s.tools.worker.as_ref().is_some_and(|p| Arc::ptr_eq(p, &id)) {
                return;
            }
            s.tools.worker = None;
            s.tools.status.clear();
            match res {
                Ok(report) => s.tools.report = report,
                Err(e) => s.tools.status = e.to_string(),
            }
        },
    );
}
fn current(s: &AppState) -> Option<snapshots::Snapshot> {
    let ws = &s.local.storage;
    if ws.meta.demo || ws.meta.archive_path.is_some() || s.local.scanning {
        return None;
    }
    ws.insights.current.clone()
}
fn run(s: &mut AppState, task: Task) {
    let Some(scan) = current(s) else { return };
    let q = s.tools.query.text.clone();
    let tags = s.settings.file_tags.clone();
    let roots = s.local.storage.meta.roots.clone();
    job(s, move |cancel| {
        analysis::analyze(&scan, &roots, task, &q, &tags, cancel)
    });
}
fn save(s: &mut AppState, tx: &mut Tx, format: &'static str) {
    let Some(snapshot) = current(s) else { return };
    let opts = FileDialogOptions {
        title: "Export scan to a new file".into(),
        file_name: Some(format!("storage-{}.{format}", snapshot.header.at)),
        ..Default::default()
    }
    .filter("Storage report", &[format]);
    tx.save_file(opts, move |s: &mut AppState, res, _| match res {
        Ok(Some(path)) => job(s, move |cancel| {
            analysis::export(&snapshot, path, format, cancel)?;
            Ok(Report {
                description: "Report saved.".into(),
                ..Default::default()
            })
        }),
        Ok(None) => (),
        Err(e) => s.tools.status = e.to_string(),
    });
}
pub(super) fn application(path: &str) -> Option<String> {
    analysis::footprint(path, Task::Applications)
}

fn save_changes(s: &mut AppState, tx: &mut Tx, format: &'static str) {
    let state = &s.local.storage.insights;
    let Some(current) = current(s) else { return };
    let Some(old) = super::insights::selected_baseline(state) else {
        return;
    };
    let Some(changes) = state.comparison.clone() else {
        return;
    };
    let baseline = old.header.clone();
    let opts = FileDialogOptions {
        title: "Export largest changes".into(),
        file_name: Some(format!("changes-{}-{}.{format}", baseline.at, current.header.at)),
        ..Default::default()
    }
    .filter("Change report", &[format]);
    tx.save_file(opts, move |s: &mut AppState, res, _| match res {
        Ok(Some(path)) => job(s, move |cancel| {
            analysis::export_changes(&baseline, &current.header, &changes, path, format, cancel)?;
            Ok(Report {
                description: "Change report saved.".into(),
                ..Default::default()
            })
        }),
        Ok(None) => (),
        Err(e) => s.tools.status = e.to_string(),
    });
}

fn preview(s: &mut AppState, path: String, bytes: u64) {
    let Some(snapshot) = current(s) else { return };
    let previous = snapshot.path;
    let roots = s.local.storage.meta.roots.clone();
    st::bg(
        s,
        "preview-text",
        move || {
            crate::backend::cleanup::check_removable_path(&roots, &path).map_err(io::Error::other)?;
            let text = documents::read(&path, bytes, true)?;
            let lines = documents::lines(&path, &text);
            Ok::<_, io::Error>((path, lines))
        },
        move |s, result| {
            if s.tools.open && s.tools.page == Page::Search && current(s).is_some_and(|snap| snap.path == previous) {
                match result {
                    Ok(pair) => s.tools.preview = Some(pair),
                    Err(e) => s.tools.status = e.to_string(),
                }
            }
        },
    );
}
fn note(s: impl Into<String>, p: Palette) -> El {
    text(s.into()).font(fs(12.)).color(p.text_muted).wrap()
}
fn buttons() -> El {
    row().w_full().flex_wrap().center_y().gap(7.)
}
fn field(
    s: &TextEdit,
    key: &'static str,
    label: &'static str,
    p: Palette,
    edit: fn(&mut AppState) -> &mut TextEdit,
) -> El {
    row()
        .w_full()
        .h(32.)
        .px(9.)
        .center_y()
        .fill(p.input_bg)
        .radius(6.)
        .border(1., p.input)
        .child(
            text_input(s, fs(13.))
                .key(key)
                .label(label)
                .single_line()
                .placeholder(label, p.text_faint)
                .color(p.text)
                .on_edit(edit)
                .grow(1.)
                .min_w(0.),
        )
}
fn automation(s: &AppState, p: Palette) -> El {
    let opts = &s.settings.storage_tools;
    let mut controls = buttons();
    for (days, name) in [(0, "Off"), (1, "Daily"), (7, "Weekly")] {
        controls = controls.child(
            btn_sm(&format!("schedule-{days}"), None, name, opts.schedule_days == days, p)
                .disabled(days != 0 && current(s).is_none())
                .on_press(move |s: &mut AppState| schedule(s, days)),
        );
    }
    let mut panel=col().w_full().gap(10.).child(text("Scheduled scans").font(fs_medium(14.)).color(p.text))
        .child(note("Daily or weekly saves the current scan roots and enables persistent scan history. Runs while the app is open, including in the tray. Missed runs start on next launch.",p)).child(controls);
    if opts.schedule_days > 0 {
        panel = panel
            .child(note(
                format!(
                    "{} · Next run {}",
                    opts.roots.join(", "),
                    date_time_label(opts.due.saturating_mul(1000))
                ),
                p,
            ))
            .child(note(&s.tools.schedule_status, p));
        if s.tools.scheduled.is_none() {
            panel = panel.child(
                buttons().child(
                    btn_sm("schedule-run", None, "Run now", false, p).on_press(|s: &mut AppState| {
                        s.settings.storage_tools.due = 0;
                        s.tools.last_tick = None;
                    }),
                ),
            );
        }
    }
    panel=panel.child(rule(p)).child(text("Local scan exclusions").font(fs_medium(14.)).color(p.text))
        .child(note("Separate names or absolute paths with semicolons. Wildcards * and ? are supported. Filtered scans use directory listings and disable Clean up to protect excluded files.",p))
        .child(field(&s.tools.exclusions,"exclude-patterns","node_modules;*.tmp",p,|s|&mut s.tools.exclusions))
        .child(buttons().child(btn_sm("apply-exclusions",None,"Save exclusions",false,p).on_press(|s:&mut AppState|{
            let value=s.tools.exclusions.text.trim().to_owned();
            match ScanProgress::filtered(&value) {Ok(_)=>{s.settings.storage_tools.exclusions=value;s.save_prefs();s.tools.status="Saved for future local scans.".into()}, Err(e)=>s.tools.status=e}
        }))).child(rule(p)).child(text("Alert thresholds").font(fs_medium(14.)).color(p.text));
    let mut space = buttons().child(note("Fixed drive free space below", p));
    for n in [0, 5, 10, 15, 20, 25] {
        space = space.child(
            btn_sm(
                &format!("space-{n}"),
                None,
                &if n == 0 { "Off".into() } else { format!("{n}%") },
                opts.free_percent == n,
                p,
            )
            .on_press(move |s: &mut AppState| {
                s.settings.storage_tools.free_percent = n;
                s.tools.last_tick = None;
                s.save_prefs();
                drives_changed(s);
            }),
        );
    }
    panel = panel.child(space);
    for (i, label) in ["CPU", "Memory", "GPU"].iter().enumerate() {
        let mut values = buttons().child(note(format!("{label} for 30 seconds"), p));
        for n in [50, 70, 80, 85, 90, 95, 100] {
            values = values.child(
                btn_sm(
                    &format!("limit-{i}-{n}"),
                    None,
                    &format!("{n}%"),
                    opts.limits[i] == n,
                    p,
                )
                .on_press(move |s: &mut AppState| {
                    s.settings.storage_tools.limits[i] = n;
                    s.history.set_limits(s.settings.storage_tools.limits);
                    s.save_prefs();
                }),
            );
        }
        panel = panel.child(values);
    }
    panel = panel
        .child(rule(p))
        .child(text("Explorer operation history").font(fs_medium(14.)).color(p.text))
        .child(note(
            "Opt in to save the paths of recent copies, moves and renames on this computer. Undo remains session-only.",
            p,
        ))
        .child(
            buttons()
                .child(
                    btn_sm(
                        "remember-operations",
                        None,
                        if opts.operation_log {
                            "Stop recording"
                        } else {
                            "Record operations"
                        },
                        opts.operation_log,
                        p,
                    )
                    .on_press(|s: &mut AppState| {
                        s.settings.storage_tools.operation_log ^= true;
                        s.save_prefs();
                    }),
                )
                .child(
                    btn_sm("clear-operations", None, "Clear history", false, p).on_press(|s: &mut AppState| {
                        s.settings.storage_tools.recent_operations.clear();
                        s.save_prefs();
                    }),
                ),
        );
    for item in &opts.recent_operations {
        panel = panel.child(note(item, p));
    }
    panel
}
fn show_preview(path: &str, source: &[documents::Line], p: Palette) -> El {
    use documents::Token;
    let mut rows = col().gap(3.);
    for (i, line) in source.iter().enumerate() {
        let spans = line
            .tokens
            .iter()
            .map(|&(start, end, token)| {
                let color = match token {
                    Token::Comment => p.text_faint,
                    Token::Keyword => p.accent_text,
                    Token::Number => p.warning_fg,
                    Token::String => p.success,
                };
                rune::Span::new(start, end).color(color)
            })
            .collect::<Vec<_>>();
        rows = rows.child(
            row()
                .gap(12.)
                .child(
                    text(format!("{:4}", i + 1))
                        .w(42.)
                        .font(fs(12.).mono())
                        .color(p.text_faint),
                )
                .child(
                    text(line.text.clone())
                        .font(fs(12.).mono())
                        .color(p.text)
                        .spans(spans)
                        .wrap()
                        .grow(1.)
                        .min_w(0.),
                ),
        );
    }
    col()
        .padding(16.)
        .gap(10.)
        .grow(1.)
        .min_w(0.)
        .min_h(0.)
        .h_full()
        .fill(p.canvas)
        .child(
            buttons()
                .child(close_btn("close-preview", p).on_press(close))
                .child(note(path, p)),
        )
        .child(note(
            "Text preview · first 128 KiB and 1,000 lines · up to 1,024 characters per line",
            p,
        ))
        .child(rows.scroll(ScrollSpec::default()).grow(1.).min_h(0.))
}
pub(crate) fn view(s: &AppState, p: Palette) -> El {
    let state = &s.tools;
    if let Some((path, source)) = &state.preview {
        return show_preview(path, source, p);
    }
    let ready = current(s).is_some() && state.worker.is_none();
    let mut tabs = buttons()
        .child(close_btn("tools-close", p).on_press(close))
        .child(text("Storage tools").font(fs_medium(16.)).color(p.text));
    for (page, label) in [
        (Page::Search, "Search"),
        (Page::Analyze, "Analyze"),
        (Page::Automation, "Scans & alerts"),
        (Page::Hardware, "Device"),
    ] {
        tabs = tabs.child(
            btn_sm(&format!("tools-{page:?}"), None, label, state.page == page, p).on_press(move |s: &mut AppState| {
                s.tools.page = page;
                s.tools.stop();
                s.tools.report = Report::default();
                s.tools.status.clear();
            }),
        );
    }
    let mut body = col().w_full().gap(10.);
    match state.page {
        Page::Automation => body = body.child(automation(s, p)),
        Page::Hardware => body = body.child(hardware::view(p)),
        Page::Search => {
            let find = btn_sm("tools-find", Some(icons::search(14., p.accent_text)), "Find", false, p)
                .disabled(!ready)
                .on_press(|s: &mut AppState| run(s, Task::Find));
            let save = btn_sm("save-query", None, "Save search", false, p).on_press(|s: &mut AppState| {
                let q = s.tools.query.text.trim().to_owned();
                if q.is_empty() {
                    return;
                }
                let saved = &mut s.settings.storage_tools.queries;
                saved.retain(|e| e != &q);
                saved.insert(0, q);
                saved.truncate(12);
                s.save_prefs();
            });
            let tagged = btn_sm("show-tags", None, "Tagged files", false, p)
                .disabled(!ready)
                .on_press(|s: &mut AppState| run(s, Task::Tags));
            body = body
                .child(note(r#"Combine *.zip, size:>50MB, modified:>90d, path:Downloads, regex:^log, tag:Blue or content:"hello world". Age and content use current files. Search UTF-8, Office and OpenDocument text up to 8 MiB."#,p))
                .child(field(&state.query, "tools-query", "File names or filters", p, |s| &mut s.tools.query))
                .child(buttons().child(find).child(save).child(tagged))
                .child(note("Enter a label, then choose Tag beside a file. A blank label clears the tag. A new color applies to all files with that label.", p))
                .child(row().w_full().gap(8.)
                    .child(rune::el().grow(1.).min_w(0.).child(field(&state.tag, "file-tag", "Label or Explorer color", p, |s| &mut s.tools.tag)))
                    .child(rune::el().w(185.).child(field(&state.tag_color, "tag-color", "Optional color #2f81f7", p, |s| &mut s.tools.tag_color))));
            let mut saved = buttons();
            for (i, q) in s.settings.storage_tools.queries.iter().enumerate() {
                let q = q.clone();
                saved = saved
                    .child(
                        btn_sm(
                            &format!("saved-{i}"),
                            None,
                            &q.chars().take(30).collect::<String>(),
                            false,
                            p,
                        )
                        .help(&q)
                        .on_press(move |s: &mut AppState| s.tools.query.text = q.clone()),
                    )
                    .child(
                        close_btn(&format!("forget-{i}"), p)
                            .help("Forget saved search")
                            .on_press(move |s: &mut AppState| {
                                if i < s.settings.storage_tools.queries.len() {
                                    s.settings.storage_tools.queries.remove(i);
                                    s.save_prefs();
                                }
                            }),
                    );
            }
            body = body.child(saved);
        }
        Page::Analyze => {
            let mut actions = buttons();
            for (task, label) in [
                (Task::Allocation, "Size on disk"),
                (Task::Projects, "Developer folders"),
                (Task::Applications, "App footprints"),
                (Task::Similar, "Similar pictures"),
            ] {
                actions = actions.child(
                    btn_sm(&format!("analysis-{task:?}"), None, label, false, p)
                        .disabled(!ready)
                        .on_press(move |s: &mut AppState| run(s, task)),
                );
            }
            let mut exports = buttons().child(note("Export the full scan", p));
            for ext in ["csv", "json", "html"] {
                exports = exports.child(
                    btn_sm(&format!("save-{ext}"), None, &ext.to_uppercase(), false, p)
                        .disabled(!ready)
                        .on_press_tx(move |s: &mut AppState, tx: &mut Tx| save(s, tx, ext)),
                );
            }
            let mut export_options = col().w_full().gap(8.).child(exports);
            if s.local.storage.insights.comparison.is_some() {
                let mut changes = buttons().child(note("Export top changes", p));
                for ext in ["csv", "json", "html"] {
                    changes = changes.child(
                        btn_sm(&format!("changes-{ext}"), None, &ext.to_uppercase(), false, p)
                            .help("Export the largest 500 changes per category from the selected timeline comparison")
                            .disabled(!ready)
                            .on_press_tx(move |s: &mut AppState, tx: &mut Tx| save_changes(s, tx, ext)),
                    );
                }
                export_options = export_options.child(changes);
            }
            body=body.child(note("Reports use the snapshot taken at scan time. Size on disk opens current files for metadata. Image comparisons run locally.",p)).child(actions)
                .child(export_options).child(buttons().child(btn_sm("rescan",None,"Refresh current folder",false,p)
                .disabled(!ready||s.local.storage.view_id==0||s.local.storage.clean.is_some()||s.storage_ui.deleting)
                .on_press(st::rescan_folder)).child(note("Open a subfolder in Storage first.",p)));
        }
    }
    if !ready && state.worker.is_none() && matches!(state.page, Page::Analyze | Page::Search) {
        body = body.child(note(
            "Finish a local scan and wait for its snapshot to become available.",
            p,
        ));
    }
    if state.worker.is_some() {
        tabs = tabs.child(
            btn_sm("tools-stop", None, "Stop", false, p).on_press(|s: &mut AppState| {
                s.tools.stop();
                s.tools.status = "Stopped.".into();
            }),
        );
    }
    if !state.status.is_empty() {
        body = body.child(note(&state.status, p));
    }
    if !state.report.description.is_empty() {
        body = body.child(rule(p)).child(note(&state.report.description, p));
    }
    let rows = &state.report.rows;
    if rows.len() > 40 {
        body = body.child(
            buttons()
                .child(
                    btn_sm("tools-prev", None, "Previous", false, p)
                        .disabled(state.offset == 0)
                        .on_press(|s: &mut AppState| s.tools.offset = s.tools.offset.saturating_sub(40)),
                )
                .child(note(
                    format!(
                        "{}–{} of {}",
                        state.offset + 1,
                        (state.offset + 40).min(rows.len()),
                        rows.len()
                    ),
                    p,
                ))
                .child(
                    btn_sm("tools-next", None, "Next", false, p)
                        .disabled(state.offset + 40 >= rows.len())
                        .on_press(|s: &mut AppState| s.tools.offset += 40),
                ),
        );
    }
    for (i, item) in rows.iter().enumerate().skip(state.offset).take(40) {
        let mut details = col().grow(1.).min_w(0.).gap(3.).child(
            text(item.path.clone())
                .font(fs_medium(12.))
                .color(p.text)
                .truncate_head()
                .help(&item.path),
        );
        if !item.detail.is_empty() {
            details = details.child(
                text(item.detail.clone())
                    .font(fs(11.5))
                    .color(p.text_muted)
                    .truncate_head()
                    .help(&item.detail),
            );
        }
        let mut line = row().gap(8.).center_y().w_full().py(5.).child(details);
        if item.bytes > 0 || item.file {
            line = line.child(note(format_bytes(item.bytes), p));
        }
        if item.file {
            let path = item.path.clone();
            line = line.child(
                btn_sm(&format!("go-{i}"), None, "Folder", false, p)
                    .on_press(move |s: &mut AppState| crate::ui::explorer::browse_hit(s, &path, false)),
            );
            if state.page == Page::Search {
                let (path, bytes) = (item.path.clone(), item.bytes);
                let tag_path = path.clone();
                line = line
                    .child(
                        btn_sm(&format!("view-{i}"), None, "Text", false, p)
                            .on_press(move |s: &mut AppState| preview(s, path.clone(), bytes)),
                    )
                    .child(
                        btn_sm(&format!("tag-{i}"), None, "Tag", false, p).on_press(move |s: &mut AppState| {
                            let name = s.tools.tag.text.clone();
                            let color = s.tools.tag_color.text.clone();
                            match crate::ui::explorer::assign_label(s, &tag_path, &name, &color) {
                                Ok(tag) => {
                                    s.tools.status.clear();
                                    if let Some(row) = s.tools.report.rows.get_mut(i) {
                                        row.detail = tag;
                                    }
                                }
                                Err(e) => s.tools.status = e,
                            }
                        }),
                    );
            }
        }
        body = body.child(line).child(rule(p));
    }
    col()
        .key("storage-tools-view")
        .grow(1.)
        .min_w(0.)
        .h_full()
        .min_h(0.)
        .fill(p.canvas)
        .padding(16.)
        .gap(12.)
        .child(tabs)
        .child(rule(p))
        .child(
            body.key(format!("tools-scroll-{:?}", state.page))
                .scroll(ScrollSpec::default())
                .grow(1.)
                .min_h(0.),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disk_alerts_are_opt_in_and_rearm_after_recovery() {
        let mut s = AppState::default();
        s.drives = vec![crate::backend::drives::DriveInfo {
            path: "drive".into(),
            label: String::new(),
            fs: String::new(),
            kind: DriveKind::Fixed,
            total: 100,
            used: 91,
            free: 9,
            selected: true,
        }];
        drives_changed(&mut s);
        assert!(s.tools.low.is_empty());
        s.settings.storage_tools.free_percent = 10;
        drives_changed(&mut s);
        assert!(s.tools.low.contains("drive"));
        s.drives[0].free = 11;
        drives_changed(&mut s);
        assert!(s.tools.low.contains("drive"));
        s.drives[0].free = 12;
        drives_changed(&mut s);
        assert!(s.tools.low.is_empty());
        s.drives[0].kind = DriveKind::Removable;
        s.drives[0].free = 0;
        drives_changed(&mut s);
        assert!(s.tools.low.is_empty());
    }
}
