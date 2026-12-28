use super::{btn_sm, close_btn, files_bar, panel, pill, rule};
use super::{duplicates, snapshots};
use crate::backend::open::{self, OpenAction};
use crate::backend::tree::ScanTree;
use crate::format::{format_bytes, format_count};
use crate::theme::Palette;
use crate::ui::state::AppState;
use crate::ui::storage_state::{self as st, sw, sw_mut};
use crate::ui::{fs, fs_medium};
use rune::{El, ScrollSpec, Tx, col, el, row, text};
use snapshots::{PAGE_SIZE, Snapshot};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Mode {
    #[default]
    Timeline,
    Duplicates,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Filter {
    Folders,
    Apps,
    #[default]
    Growth,
    Added,
    Removed,
    Changed,
}

impl Filter {
    fn rows(self, changes: &snapshots::Comparison) -> &snapshots::Changes {
        match self {
            Self::Growth => &changes.growth,
            Self::Folders => &changes.folders,
            Self::Apps => &changes.applications,
            Self::Added => &changes.added,
            Self::Removed => &changes.removed,
            Self::Changed => &changes.changed,
        }
    }
}

#[derive(Default)]
pub(in crate::ui) struct State {
    pub open: bool,
    pub(in crate::ui) preparing: Option<Arc<AtomicBool>>,
    mode: Mode,
    pub(super) current: Option<Snapshot>,
    capture_error: Option<String>,
    history: Option<(Vec<Snapshot>, usize)>,
    baseline: usize,
    pub(super) comparison: Option<snapshots::Comparison>,
    pub(super) heat: bool,
    filter: Filter,
    duplicates: Option<duplicates::Duplicates>,
    group: Option<usize>,
    page: usize,
    cancel: Option<Arc<AtomicBool>>,
    error: Option<String>,
}

impl State {
    fn stop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    pub(in crate::ui) fn invalidate_duplicates(&mut self) {
        self.stop();
        self.duplicates = None;
        self.group = None;
        self.page = 0;
        self.error = None;
    }
}

/// Updates the in-memory exact-duplicates list after one copy was moved to trash so the user
/// can keep cleaning up remaining duplicates without re-hashing the whole scan.
pub(in crate::ui) fn remove_trashed_duplicate(s: &mut AppState, path: &str) {
    let state = &mut s.local.storage.insights;
    let Some(result) = state.duplicates.as_mut() else {
        return;
    };
    let mut removed_group_idx: Option<usize> = None;
    for (idx, group) in result.groups.iter_mut().enumerate() {
        let before = group.copies.len();
        group.copies.retain(|copy| copy.path != path);
        if group.copies.len() != before {
            if group.copies.len() < 2 {
                removed_group_idx = Some(idx);
            } else {
                let single = group.copies.iter().filter(|copy| copy.links == 1).count();
                group.recoverable = group
                    .bytes
                    .saturating_mul(single.min(group.copies.len() - 1) as u64);
            }
            break;
        }
    }
    if let Some(idx) = removed_group_idx {
        result.groups.remove(idx);
        if let Some(open_idx) = state.group {
            if open_idx == idx {
                state.group = None;
                state.page = 0;
            } else if open_idx > idx {
                state.group = Some(open_idx - 1);
            }
        }
    }
    result.recoverable = result
        .groups
        .iter()
        .fold(0u64, |acc, g| acc.saturating_add(g.recoverable));
}

impl Drop for State {
    fn drop(&mut self) {
        if let Some(cancel) = self.preparing.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.stop();
    }
}

pub(in crate::ui) fn capture(
    tree: &ScanTree,
    roots: &[String],
    errors: usize,
    cancel: &AtomicBool,
    temporary: Option<&std::sync::OnceLock<Result<tempfile::TempDir, String>>>,
) -> State {
    let mut state = State::default();
    let dir = if let Some(folder) = temporary {
        match folder.get_or_init(|| tempfile::Builder::new().prefix("kamkm-scans-").tempdir().map_err(|e| e.to_string())) {
            Ok(folder) => folder.path().to_path_buf(),
            Err(e) => {
                state.capture_error = Some(format!("Could not create temporary scan history. {e}"));
                return state;
            }
        }
    } else {
        crate::settings::settings_dir().join("scan-history-v1")
    };
    match snapshots::record(&dir, roots, tree, errors, cancel) {
        Ok(current) => state.current = Some(current),
        Err(e) => state.capture_error = Some(format!("Could not save this scan's snapshot. {e}")),
    }
    state
}

pub(in crate::ui) fn available(s: &AppState) -> bool {
    let w = sw(s);
    w.insights.preparing.is_some() || w.insights.current.is_some() || w.insights.capture_error.is_some()
}

pub(in crate::ui) fn exit(s: &mut AppState) {
    let state = &mut sw_mut(s).insights;
    state.open = false;
    state.stop();
}

pub(in crate::ui) fn toggle(s: &mut AppState) {
    if sw(s).insights.open {
        exit(s);
    } else if !sw(s).clean.as_ref().is_some_and(st::CleanView::busy) {
        st::exit_files(s);
        st::clean_exit(s);
        sw_mut(s).insights.open = true;
        show(s, Mode::Timeline);
    }
}

enum Request {
    History(Snapshot),
    Compare(Snapshot, Snapshot),
    Duplicates(Snapshot),
}

enum Report {
    History(Vec<Snapshot>, usize),
    Compare(snapshots::Comparison),
    Duplicates(duplicates::Duplicates),
}

fn run(s: &mut AppState, request: Request) {
    let state = &mut s.local.storage.insights;
    state.stop();
    state.error = None;
    let cancel = Arc::new(AtomicBool::new(false));
    state.cancel = Some(cancel.clone());
    let work = cancel.clone();
    st::bg(
        s,
        "storage-insights",
        move || match request {
            Request::History(current) => snapshots::history(&current, &work)
                .map(|(items, unreadable)| Report::History(items, unreadable)),
            Request::Compare(old, new) => {
                snapshots::compare(&old, &new, &work).map(Report::Compare)
            }
            Request::Duplicates(snapshot) => {
                duplicates::find(&snapshot, &work).map(Report::Duplicates)
            }
        },
        move |s, result| {
            let state = &mut s.local.storage.insights;
            if !state
                .cancel
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(active, &cancel))
            {
                return;
            }
            state.cancel = None;
            match result {
                Ok(Report::History(items, unreadable)) => {
                    let compare_first = !items.is_empty();
                    state.history = Some((items, unreadable));
                    if compare_first {
                        baseline(s, 0);
                    }
                }
                Ok(Report::Compare(result)) => state.comparison = Some(result),
                Ok(Report::Duplicates(result)) => state.duplicates = Some(result),
                Err(e) => state.error = Some(e.to_string()),
            }
        },
    );
}

fn baseline(s: &mut AppState, index: usize) {
    // Worker completion may arrive after the user switches to the server tab.
    let state = &mut s.local.storage.insights;
    let Some(old) = state
        .history
        .as_ref()
        .and_then(|(items, _)| items.get(index))
        .cloned()
    else {
        return;
    };
    let Some(new) = state.current.clone() else {
        return;
    };
    state.baseline = index;
    state.comparison = None;
    state.page = 0;
    run(s, Request::Compare(old, new));
}

fn show(s: &mut AppState, mode: Mode) {
    let state = &mut sw_mut(s).insights;
    state.stop();
    state.mode = mode;
    state.error = None;
    state.group = None;
    state.page = 0;
    if mode == Mode::Timeline && state.comparison.is_none() {
        if state.history.is_some() {
            let index = state.baseline;
            baseline(s, index);
        } else if let Some(current) = state.current.clone() {
            run(s, Request::History(current));
        }
    }
}

fn find(s: &mut AppState) {
    let state = &mut sw_mut(s).insights;
    if let Some(current) = state.current.clone() {
        state.duplicates = None;
        state.group = None;
        state.page = 0;
        run(s, Request::Duplicates(current));
    }
}

fn reveal(s: &mut AppState, path: String) {
    st::bg(
        s,
        "duplicate-reveal",
        move || open::open_local(&path, OpenAction::Reveal, false),
        |s, result| {
            st::after_open(s, OpenAction::Reveal, result);
        },
    );
}

fn date(at: i64) -> String {
    chrono::DateTime::from_timestamp_millis(at)
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .format("%b %-d, %Y %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| "Unknown date".into())
}

fn signed_bytes(delta: i128) -> String {
    let sign = match delta.cmp(&0) {
        std::cmp::Ordering::Greater => "+",
        std::cmp::Ordering::Less => "−",
        std::cmp::Ordering::Equal => "",
    };
    format!(
        "{sign}{}",
        format_bytes(delta.unsigned_abs().min(u128::from(u64::MAX)) as u64)
    )
}

fn note(label: impl Into<String>, p: Palette) -> El {
    el().w_full()
        .px(12.0)
        .py(8.0)
        .child(text(label.into()).font(fs(12.5)).color(p.text_muted).wrap())
}

fn paging(page: usize, total: usize, p: Palette) -> El {
    let n = total.div_ceil(PAGE_SIZE);
    let mut controls = row()
        .w_full()
        .h(42.0)
        .px(12.0)
        .gap(8.0)
        .center_y()
        .child(
            text(format!("Page {} of {n}", page + 1))
                .font(fs(12.0))
                .color(p.text_muted),
        )
        .child(el().grow(1.0));
    if page > 0 {
        controls = controls.child(
            btn_sm("insight-prev", None, "Previous", false, p)
                .on_press(|s: &mut AppState| sw_mut(s).insights.page -= 1),
        );
    }
    if page + 1 < n {
        controls = controls.child(
            btn_sm("insight-next", None, "Next", false, p)
                .on_press(|s: &mut AppState| sw_mut(s).insights.page += 1),
        );
    }
    controls
}

fn scroll(key: String, list: El) -> El {
    list.key(key)
        .scroll(ScrollSpec::default())
        .grow(1.0)
        .min_h(0.0)
}

fn usage_row(snapshot: &Snapshot, label: String, max: u64, selected: bool, p: Palette) -> El {
    let share = (snapshot.header.bytes as f64 / max.max(1) as f64) as f32;
    let status = if snapshot.header.incomplete {
        " · Incomplete"
    } else {
        ""
    };
    row()
        .w_full()
        .h(32.0)
        .gap(12.0)
        .px(12.0)
        .center_y()
        .fill(if selected {
            p.accent_surface
        } else {
            p.surface
        })
        .child(
            text(label)
                .w(176.0)
                .truncate()
                .font(fs_medium(12.0))
                .color(p.text),
        )
        .child(
            el().w(60.0)
                .h(6.0)
                .radius(3.0)
                .fill(p.surface_overlay)
                .child(el().w(60.0 * share).h(6.0).radius(3.0).fill(if selected {
                    p.accent_text
                } else {
                    p.accent
                })),
        )
        .child(
            text(format!(
                "{} · {} files{status}",
                format_bytes(snapshot.header.bytes),
                format_count(snapshot.header.files)
            ))
            .grow(1.0)
            .min_w(0.0)
            .font(fs(12.0))
            .color(p.text_muted)
            .truncate(),
        )
}

fn forecast(old: &snapshots::Header, new: &snapshots::Header, free: u64) -> Option<f64> {
    let elapsed = new.at.checked_sub(old.at)?;
    if old.incomplete || new.incomplete || elapsed < 86_400_000 || old.bytes >= new.bytes {
        return None;
    }
    Some((free as f64 / (new.bytes - old.bytes) as f64) * (elapsed as f64 / 86_400_000.))
}
fn timeline(s: &AppState, state: &State, current: &Snapshot, p: Palette) -> El {
    let history = state
        .history
        .as_ref()
        .map(|(history, _)| history.as_slice())
        .unwrap_or(&[]);
    let max = history
        .iter()
        .map(|snapshot| snapshot.header.bytes)
        .chain([current.header.bytes])
        .max()
        .unwrap_or(0);
    let mut list = col().w_full().child(usage_row(
        current,
        format!("Current · {}", date(current.header.at)),
        max,
        false,
        p,
    ));
    for (index, old) in history.iter().enumerate() {
        let label = date(old.header.at);
        list = list.child(
            usage_row(old, label.clone(), max, state.baseline == index, p)
                .key(format!("scan-baseline-{index}"))
                .role("button")
                .label(format!("Compare with scan from {label}"))
                .checked(state.baseline == index)
                .focusable(true)
                .hover(p.hover)
                .on_press(move |s: &mut AppState| baseline(s, index)),
        );
    }
    let mut content = col()
        .grow(1.0)
        .min_h(0.0)
        .child(
            list.key("scan-timeline")
                .scroll(ScrollSpec::default())
                .max_h(130.0),
        )
        .child(rule(p));
    if state
        .history
        .as_ref()
        .is_some_and(|(_, unreadable)| *unreadable > 0)
    {
        content = content.child(note("Some older snapshots could not be read.", p));
    }
    if state.history.is_some() && history.is_empty() {
        return content.child(note("Scan the same folders again to compare disk usage over time. Storage keeps up to eight scans per folder set. Enable scan history in General settings to keep new scans after quitting.", p));
    }
    let (Some(old), Some(comparison)) = (history.get(state.baseline), &state.comparison) else {
        return content;
    };
    let delta = i128::from(current.header.bytes) - i128::from(old.header.bytes);
    let mut summary = format!(
        "{} total since {} · Changes track file paths and sizes",
        signed_bytes(delta),
        date(old.header.at)
    );
    let meta=&s.local.storage.meta;
    if let [root]=meta.roots.as_slice() && meta.exclusions.is_empty()
        && let Some(drive)=s.drives.iter().find(|d|d.path==*root && d.total>0)
        && let Some(days)=forecast(&old.header,&current.header,drive.free) {
        summary.push_str(&format!(" · About {days:.1} days until full if this growth rate continues"));
    }
    if old.header.incomplete || current.header.incomplete {
        summary.push_str(" · Unreadable paths may appear added or removed");
    }
    let mut filters = row().w_full().flex_wrap().px(12.0).py(6.0).gap(6.0).center_y();
    for (index, (filter, label)) in [
        (Filter::Folders, "Folders"),
        (Filter::Apps, "Apps"),
        (Filter::Growth, "Growth"),
        (Filter::Added, "Added"),
        (Filter::Removed, "Removed"),
        (Filter::Changed, "Resized"),
    ]
    .into_iter()
    .enumerate()
    {
        filters = filters.child(
            pill(
                &format!("change-filter-{index}"),
                &format!("{label} {}", format_count(filter.rows(comparison).count)),
                state.filter == filter,
                p,
            )
            .focusable(true)
            .on_press(move |s: &mut AppState| {
                let state = &mut sw_mut(s).insights;
                state.filter = filter;
                state.page = 0;
            }),
        );
    }
    content = content.child(note(summary, p)).child(filters);
    if state.filter == Filter::Folders {
        content =
            content.child(note("Net folder change including subfolders. Each level includes the changes below it.", p));
    }
    if state.filter == Filter::Apps {
        content = content.child(note("Estimated change by application, based on common installation and data folders.", p));
    }
    let changes = state.filter.rows(comparison);
    if changes.count == 0 {
        return content.child(note("No files match this filter.", p));
    }
    let mut rows = col().w_full();
    for (index, change) in changes
        .rows
        .iter()
        .enumerate()
        .skip(state.page * PAGE_SIZE)
        .take(PAGE_SIZE)
    {
        let size = |value: Option<u64>| value.map(format_bytes).unwrap_or_else(|| "—".into());
        rows = rows
            .child(
                row()
                    .key(format!("changed-file-{index}"))
                    .w_full()
                    .h(32.0)
                    .px(12.0)
                    .gap(12.0)
                    .center_y()
                    .child(
                        text(change.path.clone())
                            .grow(1.0)
                            .min_w(0.0)
                            .truncate()
                            .font(fs(12.0))
                            .color(p.text)
                            .help(&change.path),
                    )
                    .child(
                        text(if matches!(state.filter, Filter::Folders | Filter::Apps) { String::new() } else { format!(
                            "{}  →  {}",
                            size(change.before),
                            size(change.after)
                        ) })
                        .font(fs(12.0))
                        .color(p.text_muted),
                    )
                    .child(
                        text(signed_bytes(change.delta()))
                            .fill(if change.delta() > 0 { p.warning_surface } else { p.accent_surface })
                            .w(85.0)
                            .font(fs_medium(12.0))
                            .color(p.text),
                    ),
            )
            .child(rule(p));
    }
    content = content.child(scroll(
        format!(
            "changed-rows-{}-{}-{}",
            state.baseline, state.filter as u8, state.page
        ),
        rows,
    ));
    if changes.count > changes.rows.len() {
        content = content.child(note(
            format!(
                "Showing the {} largest changes of {}.",
                format_count(changes.rows.len()),
                format_count(changes.count)
            ),
            p,
        ));
    }
    if changes.rows.len() > PAGE_SIZE {
        content = content.child(paging(state.page, changes.rows.len(), p));
    }
    content
}

pub(super) fn selected_baseline(state: &State) -> Option<&Snapshot> {
    state.history.as_ref()?.0.get(state.baseline)
}

fn review_group(s: &mut AppState, selected: &str, keep: bool) {
    if s.local.storage.meta.demo || s.local.scanning || s.storage_ui.deleting {
        return;
    }
    let state = &s.local.storage.insights;
    let Some(group) = state.group.and_then(|i| state.duplicates.as_ref()?.groups.get(i)) else {
        return;
    };
    if !group.copies.iter().any(|c| c.path == selected) {
        return;
    }
    let Some(keeper) = group.copies.iter().find(|c| (c.path == selected) == keep) else {
        return;
    };
    let paths: Vec<_> = group
        .copies
        .iter()
        .filter(|c| c.links == 1 && (c.path != selected) == keep)
        .map(|c| c.path.clone())
        .collect();
    if paths.is_empty() {
        st::toast(s, "Other copies have multiple hard links and were left alone.");
        return;
    }
    let bytes = group.bytes;
    let keeper = keeper.path.clone();
    s.storage_ui.confirm = Some(st::StorageConfirm {
        title: format!("Move {} duplicate copies to trash?", paths.len()),
        text: format!(
            "Keep {keeper}. Each selected copy will be verified against this file again. Multi-link files are skipped."
        ),
        detail: format!(
            "{} · {}{}",
            format_bytes(bytes.saturating_mul(paths.len() as u64)),
            paths.iter().take(4).cloned().collect::<Vec<_>>().join("\n"),
            if paths.len() > 4 { "\n…" } else { "" }
        ),
        detail_label: "To trash".into(),
        ok: "Move to trash".into(),
        action: st::PendingAction::TrashDuplicates { keeper, paths, bytes },
    });
}

fn duplicate_groups(state: &State, current: &Snapshot, can_trash: bool, p: Palette) -> El {
    let mut content = col().grow(1.0).min_h(0.0);
    if state.cancel.is_none() {
        let label = if state.duplicates.is_some() {
            "Check again"
        } else {
            "Find duplicates"
        };
        content = content.child(
            row()
                .px(12.0)
                .py(8.0)
                .child(btn_sm("find-exact-duplicates", None, label, false, p).on_press(find)),
        );
    }
    let Some(result) = &state.duplicates else {
        return content.child(note(
            "Check files from this scan for identical contents. Empty files are skipped.",
            p,
        ));
    };
    let mut summary = format!(
        "{} groups · {} potentially recoverable",
        format_count(result.groups.len()),
        format_bytes(result.recoverable)
    );
    if result.aliases > 0 {
        summary.push_str(&format!(
            " · {} hard-link aliases combined",
            format_count(result.aliases)
        ));
    }
    if result.skipped > 0 {
        summary.push_str(&format!(
            " · {} files changed or could not be verified",
            format_count(result.skipped)
        ));
    }
    if current.header.incomplete {
        summary.push_str(" · Scan incomplete");
    }
    content = content.child(note(summary, p));
    if result.groups.is_empty() {
        return content.child(note("No matching files were found.", p));
    }
    let mut rows = col().w_full();
    let total;
    if let Some(group) = state.group.and_then(|i| result.groups.get(i)) {
        total = group.copies.len();
        content = content.child(
            files_bar(p)
                .child(
                    btn_sm("duplicate-back", None, "All groups", false, p).on_press(
                        |s: &mut AppState| {
                            let state = &mut sw_mut(s).insights;
                            state.page = state.group.take().unwrap_or(0) / PAGE_SIZE;
                        },
                    ),
                )
                .child(
                    text(format!(
                        "{} copies · {} each",
                        format_count(total),
                        format_bytes(group.bytes)
                    ))
                    .font(fs_medium(12.0))
                    .color(p.text),
                ),
        );
        if can_trash {
            let mut choices = files_bar(p);
            for (label, copy) in [
                ("Keep newest", group.copies.iter().max_by_key(|copy| copy.modified)),
                ("Keep oldest", group.copies.iter().min_by_key(|copy| copy.modified)),
            ] {
                if let Some(copy) = copy {
                    let path = copy.path.clone();
                    choices = choices.child(
                        btn_sm(label, None, label, false, p)
                            .help(&copy.path)
                            .on_press(move |s: &mut AppState| review_group(s, &path, true)),
                    );
                }
            }
            content = content.child(choices);
        }
        for (index, copy) in group
            .copies
            .iter()
            .enumerate()
            .skip(state.page * PAGE_SIZE)
            .take(PAGE_SIZE)
        {
            let reveal_path = copy.path.clone();
            let copy_path = copy.path.clone();
            let trash_path = copy.path.clone();
            let allow_trash = can_trash && group.copies.len() > 1 && copy.links == 1;
            let keep_path = copy.path.clone();
            let mut line = row().w_full().h(38.0).px(12.0).gap(8.0).center_y().child(
                text(copy.path.clone())
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate()
                    .font(fs(12.0))
                    .color(p.text)
                    .help(&copy.path),
            );
            if copy.links > 1 {
                line = line.child(
                    text(format!("{} hard links", copy.links))
                        .font(fs(12.0))
                        .color(p.text_muted),
                );
            }
            line = line
                .child(
                    btn_sm(&format!("dup-copy-{index}"), None, "Copy path", false, p)
                        .on_press_tx(move |_: &mut AppState, tx: &mut Tx| {
                            tx.copy(copy_path.clone())
                        }),
                )
                .child(
                    btn_sm(&format!("dup-reveal-{index}"), None, "Reveal", false, p)
                        .on_press(move |s: &mut AppState| reveal(s, reveal_path.clone())),
                );
            if can_trash && group.copies.len() > 1 {
                line = line.child(
                    btn_sm(&format!("dup-keep-{index}"), None, "Keep this", false, p)
                        .help("Review moving all other single-link copies in this group to trash")
                        .on_press(move |s: &mut AppState| review_group(s, &keep_path, true)),
                );
            }
            if allow_trash {
                line = line.child(
                    btn_sm(&format!("dup-trash-{index}"), None, "Trash", false, p)
                        .help("Move this duplicate copy to trash (keeps other copies)")
                        .on_press(move |s: &mut AppState| {
                            review_group(s, &trash_path, false);
                        }),
                );
            }
            rows = rows.child(line).child(rule(p));
        }
    } else {
        total = result.groups.len();
        content = content.child(note("Estimates use logical file sizes, keep one copy and exclude files with multiple hard links.", p));
        for (index, group) in result
            .groups
            .iter()
            .enumerate()
            .skip(state.page * PAGE_SIZE)
            .take(PAGE_SIZE)
        {
            let first = &group.copies[0].path;
            let name = std::path::Path::new(first)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(first);
            rows = rows
                .child(
                    row()
                        .key(format!("duplicate-group-{index}"))
                        .role("button")
                        .label(format!("Review {} copies of {name}", group.copies.len()))
                        .focusable(true)
                        .w_full()
                        .h(36.0)
                        .px(12.0)
                        .gap(16.0)
                        .center_y()
                        .hover(p.hover)
                        .child(
                            text(name.to_owned())
                                .grow(1.0)
                                .min_w(0.0)
                                .truncate()
                                .font(fs_medium(12.5))
                                .color(p.text),
                        )
                        .child(
                            text(format!(
                                "{} copies · {} each",
                                format_count(group.copies.len()),
                                format_bytes(group.bytes)
                            ))
                            .font(fs(12.0))
                            .color(p.text_muted),
                        )
                        .child(
                            text(format!("{} recoverable", format_bytes(group.recoverable)))
                                .w(145.0)
                                .font(fs_medium(12.0))
                                .color(p.text),
                        )
                        .on_press(move |s: &mut AppState| {
                            let state = &mut sw_mut(s).insights;
                            state.group = Some(index);
                            state.page = 0;
                        }),
                )
                .child(rule(p));
        }
    }
    content = content.child(scroll(
        format!("duplicate-rows-{:?}-{}", state.group, state.page),
        rows,
    ));
    if total > PAGE_SIZE {
        content = content.child(paging(state.page, total, p));
    }
    content
}

pub(super) fn view(s: &AppState, p: Palette) -> El {
    let state = &sw(s).insights;
    let mut heading = files_bar(p)
        .child(
            btn_sm(
                "insights-timeline",
                None,
                "Scan timeline",
                state.mode == Mode::Timeline,
                p,
            )
            .on_press(|s: &mut AppState| show(s, Mode::Timeline)),
        )
        .child(
            btn_sm(
                "insights-duplicates",
                None,
                "Exact duplicates",
                state.mode == Mode::Duplicates,
                p,
            )
            .on_press(|s: &mut AppState| show(s, Mode::Duplicates)),
        )
        .child(el().grow(1.0));
    if state.cancel.is_some() {
        heading = heading.child(btn_sm("insights-stop", None, "Stop", false, p).on_press(
            |s: &mut AppState| {
                let state = &mut sw_mut(s).insights;
                state.stop();
                state.error = Some("Stopped.".into());
            },
        ));
    }
    let mut body = panel(p)
        .grow(1.0)
        .child(heading.child(close_btn("insights-close", p).on_press(exit)))
        .child(rule(p));
    if let Some(error) = state.capture_error.as_ref().or(state.error.as_ref()) {
        body = body.child(note(error.clone(), p));
    } else if state.cancel.is_some() {
        body = body.child(note(
            match state.mode {
                Mode::Timeline => "Reading scan history…",
                Mode::Duplicates => "Checking files and verifying matching contents…",
            },
            p,
        ));
    }
    if let Some(current) = &state.current {
        let can_trash = !sw(s).meta.demo && !s.storage_ui.deleting;
        body = body.child(match state.mode {
            Mode::Timeline => timeline(s, state, current, p),
            Mode::Duplicates => duplicate_groups(state, current, can_trash, p),
        });
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn forecasts_only_complete_intervals_of_at_least_a_day() {
        let hdr = |at, bytes| snapshots::Header { at, bytes, files: 1, incomplete: false };
        let old = hdr(0, 100);
        let mut new = hdr(86400000, 110);
        assert_eq!(forecast(&old, &new, 50), Some(5.));
        assert!(forecast(&old, &hdr(1, 120), 50).is_none());
        assert!(forecast(&old, &hdr(86400000, 100), 50).is_none());
        new.incomplete = true;
        assert!(forecast(&old, &new, 50).is_none());
    }
}
