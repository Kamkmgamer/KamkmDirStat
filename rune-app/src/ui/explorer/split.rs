//! A second local destination pane with dual-pane folder comparison (`Shift+F2`).
//! All destructive operations go through the shared queue.
use super::*;
use crate::backend::inspect::{self, CompareStatus, FolderCompare};
use crate::theme;

#[derive(Default)]
pub(super) struct Pane {
    pub path: Option<PathBuf>,
    pub version: u64,
    entries: Vec<Entry>,
    order: Vec<usize>,
    selected: BTreeSet<usize>,
    pub loading: bool,
    pub stamp: Option<std::time::SystemTime>,
    error: Option<String>,
    pub compare: Option<Arc<FolderCompare>>,
    pub compare_contents: bool,
    pub compare_loading: bool,
    pub compare_seq: u64,
}

pub(super) fn clear_compare(s: &mut AppState) {
    let pane = &mut s.explorer.pane;
    if pane.compare.is_some() || pane.compare_loading {
        pane.compare = None;
        pane.compare_loading = false;
        pane.compare_seq += 1;
        pane.version += 1;
        s.explorer.revision += 1;
    }
}

pub(super) fn close(s: &mut AppState) {
    let version = s.explorer.pane.version + 1;
    let compare_seq = s.explorer.pane.compare_seq + 1;
    let had_compare = s.explorer.pane.compare.is_some();
    s.explorer.pane = Pane {
        version,
        compare_seq,
        ..Default::default()
    };
    if had_compare {
        s.explorer.revision += 1;
    }
}

pub(super) fn toggle(s: &mut AppState) {
    if s.explorer.pane.path.is_some() {
        close(s);
        return;
    }
    let b = &s.explorer;
    let selected = b
        .selected
        .first()
        .copied()
        .filter(|&i| b.selected.len() == 1 && b.entry(i).dir);
    let path = selected
        .map(|i| b.full(i))
        .or_else(|| {
            b.local
                .items
                .iter()
                .find(|t| t.path != b.path())
                .map(|t| t.path.clone())
        })
        .unwrap_or_else(|| Tab::home(false).path);
    open(s, path.into());
}

pub(super) fn open(s: &mut AppState, path: PathBuf) {
    if s.machine_tab != MachineTab::Local || !path.is_absolute() {
        return;
    }
    s.explorer.close_preview();
    clear_compare(s);
    s.explorer.pane.entries.clear();
    s.explorer.pane.order.clear();
    s.explorer.pane.selected.clear();
    refresh(s, path);
}

pub(super) fn refresh(s: &mut AppState, path: PathBuf) {
    let pane = &mut s.explorer.pane;
    pane.version += 1;
    let version = pane.version;
    pane.path = Some(path.clone());
    pane.loading = true;
    pane.error = None;
    pane.compare = None;
    pane.compare_loading = false;
    pane.compare_seq += 1;
    storage::bg(
        s,
        "second-pane",
        move || {
            let stamp = watch::modified(&path);
            let result = explorer::list(&path).map(|(entries, _)| {
                let order = explorer::visible(&entries, "", Sort::Name, false);
                (entries, order)
            });
            (stamp, result)
        },
        move |s, (stamp, result)| {
            let pane = &mut s.explorer.pane;
            if pane.version != version {
                return;
            }
            pane.loading = false;
            pane.stamp = stamp;
            pane.version += 1;
            match result {
                Ok((entries, order)) => {
                    if !pane.selected.is_empty() {
                        let names: BTreeSet<_> = pane
                            .selected
                            .iter()
                            .map(|&i| &pane.entries[i].name)
                            .collect();
                        pane.selected = entries
                            .iter()
                            .enumerate()
                            .filter(|(_, e)| names.contains(&e.name))
                            .map(|(i, _)| i)
                            .collect();
                    }
                    pane.entries = entries;
                    pane.order = order;
                }
                Err(e) => {
                    pane.error = Some(e.to_string());
                    pane.selected.clear();
                    pane.entries.clear();
                    pane.order.clear();
                }
            }
        },
    );
}

/// Runs side-by-side comparison between the active local Explorer pane and the second pane.
pub(super) fn run_compare(s: &mut AppState, compare_contents: bool) {
    if s.machine_tab != MachineTab::Local {
        return;
    }
    if s.explorer.pane.path.is_none() {
        toggle(s);
    }
    let Some(right_dir) = s.explorer.pane.path.clone() else {
        return;
    };
    let left_dir = PathBuf::from(s.explorer.path());
    if !left_dir.is_absolute() {
        return;
    }
    s.explorer.close_preview();
    let pane = &mut s.explorer.pane;
    pane.compare_contents = compare_contents;
    pane.compare_loading = true;
    pane.compare_seq += 1;
    let seq = pane.compare_seq;
    storage::bg(
        s,
        "folder-compare",
        move || inspect::compare_folders(&left_dir, &right_dir, compare_contents),
        move |s, result| {
            let pane = &mut s.explorer.pane;
            if pane.compare_seq != seq {
                return;
            }
            pane.compare_loading = false;
            match result {
                Ok(cmp) => {
                    let diffs = cmp.summary.total_diffs();
                    pane.compare = Some(Arc::new(cmp));
                    pane.version += 1;
                    s.explorer.revision += 1;
                    if diffs == 0 {
                        storage::toast(s, "Folders match — no differences found.");
                    } else {
                        storage::toast(s, format!("Compare found {diffs} difference(s)."));
                    }
                }
                Err(err) => {
                    pane.compare = None;
                    storage::toast_error(s, err);
                }
            }
        },
    );
}

/// Selects every differing item in both panes based on the active folder comparison.
pub(super) fn select_differences(s: &mut AppState) {
    let Some(cmp) = s.explorer.pane.compare.clone() else {
        return;
    };
    s.explorer.selected.clear();
    for row_idx in 0..s.explorer.order.len() {
        let name = s.explorer.entry(row_idx).name.as_ref();
        if cmp.status_for(true, name).is_some_and(CompareStatus::is_diff) {
            s.explorer.selected.insert(row_idx);
        }
    }
    let pane = &mut s.explorer.pane;
    pane.selected.clear();
    for (entry_idx, entry) in pane.entries.iter().enumerate() {
        if cmp
            .status_for(false, entry.name.as_ref())
            .is_some_and(CompareStatus::is_diff)
        {
            pane.selected.insert(entry_idx);
        }
    }
    pane.version += 1;
    s.explorer.revision += 1;
    let left_n = s.explorer.selected.len();
    let right_n = s.explorer.pane.selected.len();
    storage::toast(
        s,
        format!("Selected {left_n} difference(s) on the left and {right_n} on the right."),
    );
}

/// Copies every item that exists only in the source pane (`CompareStatus::OnlyHere`)
/// into the opposite pane through the standard undoable transfer queue.
pub(super) fn sync_missing(s: &mut AppState, to_right: bool) {
    if let Some((paths, destination)) = missing_items(s, to_right) {
        transfers::enqueue(s, paths, destination, false, None);
    }
}

fn sync_both(s: &mut AppState) {
    // The first completed batch invalidates the comparison. Capture both lists up front.
    let batches = [missing_items(s, true), missing_items(s, false)];
    for (paths, destination) in batches.into_iter().flatten() {
        transfers::enqueue(s, paths, destination, false, None);
    }
}

fn missing_items(s: &AppState, to_right: bool) -> Option<(Vec<PathBuf>, PathBuf)> {
    let b = &s.explorer;
    let pane = &b.pane;
    let (Some(right_dir), Some(cmp)) = (pane.path.as_ref(), pane.compare.as_ref()) else {
        return None;
    };
    if b.loading || pane.loading || b.busy || b.error.is_some() || pane.error.is_some() {
        return None;
    }
    let (paths, destination): (Vec<PathBuf>, PathBuf) = if to_right {
        let left_root = Path::new(b.path());
        let items = b
            .entries
            .iter()
            .filter(|e| cmp.status_for(true, e.name.as_ref()) == Some(CompareStatus::OnlyHere))
            .map(|e| left_root.join(e.name.as_ref()))
            .collect();
        (items, right_dir.clone())
    } else {
        let items = pane
            .entries
            .iter()
            .filter(|e| cmp.status_for(false, e.name.as_ref()) == Some(CompareStatus::OnlyHere))
            .map(|e| right_dir.join(e.name.as_ref()))
            .collect();
        (items, PathBuf::from(b.path()))
    };
    (!paths.is_empty()).then_some((paths, destination))
}

/// Renders a compact color-coded badge for a folder-compare status.
pub(super) fn status_badge(status: CompareStatus, p: Palette) -> El {
    let (bg, fg) = match status {
        CompareStatus::Same => return el(),
        CompareStatus::OnlyHere => (p.accent_surface, p.accent_text),
        CompareStatus::Newer => {
            let mut c = theme::hex_color("#3fb950");
            let fg = if p.dark { c } else { theme::hex_color("#1a7f37") };
            c.a = if p.dark { 0.2 } else { 0.14 };
            (c, fg)
        }
        CompareStatus::Older => {
            let mut c = theme::hex_color("#d29922");
            let fg = if p.dark { c } else { theme::hex_color("#9a6700") };
            c.a = if p.dark { 0.2 } else { 0.14 };
            (c, fg)
        }
        CompareStatus::DifferentSize | CompareStatus::DifferentContent => {
            (p.error_surface, p.error_fg)
        }
    };
    row()
        .h(18.0)
        .px(6.0)
        .center()
        .radius(4.0)
        .fill(bg)
        .child(text(status.label()).font(fs_medium(10.5)).color(fg))
}

fn swap(s: &mut AppState) {
    let Some(right) = s.explorer.pane.path.clone() else {
        return;
    };
    let left = PathBuf::from(s.explorer.path());
    visit(s, right.to_string_lossy().into_owned());
    open(s, left);
}

fn send(s: &mut AppState, to_right: bool, moving: bool) {
    let b = &s.explorer;
    let pane = &b.pane;
    let Some(right) = pane.path.as_ref() else {
        return;
    };
    if b.loading || pane.loading || b.busy || b.error.is_some() || pane.error.is_some() {
        return;
    }
    let (paths, destination) = if to_right {
        (
            b.selected
                .iter()
                .map(|&i| PathBuf::from(b.full(i)))
                .collect(),
            right.clone(),
        )
    } else {
        (
            pane.selected
                .iter()
                .map(|&i| right.join(pane.entries[i].name.as_ref()))
                .collect(),
            b.path().into(),
        )
    };
    transfers::enqueue(s, paths, destination, moving, None);
}

fn line(s: &AppState, n: usize, p: Palette) -> El {
    let pane = &s.explorer.pane;
    let Some(&i) = pane.order.get(n) else {
        return el();
    };
    let item = &pane.entries[i];
    let dir = item.dir;
    let selected = pane.selected.contains(&i);
    let version = pane.version;
    let cmp_status = pane
        .compare
        .as_ref()
        .and_then(|cmp| cmp.status_for(false, item.name.as_ref()));
    let mut line = row()
        .w_full()
        .h(34.0)
        .center_y()
        .gap(7.0)
        .px(10.0)
        .key(format!("pane-entry-{n}"))
        .role("button")
        .label(item.name.to_string())
        .help(item.name.to_string())
        .checked(selected)
        .fill(if selected { p.accent_surface } else { p.canvas })
        .hover(p.hover)
        .on_press_tx(move |s: &mut AppState, tx| {
            s.explorer.clear_selection();
            let pane = &mut s.explorer.pane;
            if pane.version != version {
                return;
            }
            tx.blur();
            if !tx.mods().ctrl && !tx.mods().cmd {
                pane.selected.clear();
            }
            if !pane.selected.insert(i) {
                pane.selected.remove(&i);
            }
        })
        .on_double_press(move |s: &mut AppState| {
            let pane = &s.explorer.pane;
            if pane.version != version {
                return;
            }
            let Some(root) = &pane.path else { return };
            let target = root.join(pane.entries[i].name.as_ref());
            if dir {
                open(s, target);
            } else if crate::backend::archive::is_archive_path(&target) {
                archive::open_archive(s, target);
            } else {
                shell_open(s, target.to_string_lossy().into_owned(), OpenAction::Open);
            }
        })
        .child(if dir {
            icons::directory(18.0)
        } else if crate::backend::archive::is_archive_path(Path::new(item.name.as_ref())) {
            icons::archive(17.0, p.accent_text)
        } else {
            icons::document(17.0, p.text_muted)
        })
        .child(
            text(item.name.to_string())
                .font(fs(12.5))
                .color(p.text)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        );
    if let Some(status) = cmp_status.filter(|st| st.is_diff()) {
        line = line.child(status_badge(status, p));
    }
    if !dir {
        line = line.child(
            text(format_bytes(item.size))
                .font(fs(11.5))
                .color(p.text_muted),
        );
    }
    line
}

pub(super) fn view(s: &AppState, p: Palette, width: f32) -> El {
    let pane = &s.explorer.pane;
    let Some(root) = pane.path.as_ref() else {
        return el();
    };
    let path = root.to_string_lossy().into_owned();
    let header = toolbar(p)
        .child(
            tool("Parent folder", icons::up(15.0, p.text), p).on_press(|s: &mut AppState| {
                if let Some(parent) = s
                    .explorer
                    .pane
                    .path
                    .as_deref()
                    .and_then(Path::parent)
                    .map(Path::to_owned)
                {
                    open(s, parent);
                }
            }),
        )
        .child(
            text(path.clone())
                .font(fs_medium(12.0))
                .color(p.text)
                .help(path)
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        )
        .child(
            button("Compare", p, |s| {
                let deep = s.explorer.pane.compare_contents;
                run_compare(s, deep);
            })
            .key("pane-compare")
            .help("Compare both panes (Shift+F2)"),
        )
        .child(
            button("Swap", p, swap)
                .key("pane-swap")
                .help("Make this folder the main pane"),
        )
        .child(tool("Close second pane", icons::close_x(14.0, p.text), p).on_press(close));

    let compare_bar = if pane.compare_loading {
        Some(
            row()
                .key("pane-compare-bar")
                .w_full()
                .h(32.0)
                .px(10.0)
                .gap(8.0)
                .center_y()
                .fill(p.surface)
                .child(text("Comparing folders…").font(fs(12.0)).color(p.text_muted)),
        )
    } else if let Some(cmp) = &pane.compare {
        let sum = cmp.summary;
        let summary_text = if sum.total_diffs() == 0 {
            format!("Folders match ({} same)", sum.same)
        } else {
            format!(
                "{} diff(s) · {} left · {} right · {} modified",
                sum.total_diffs(),
                sum.only_left,
                sum.only_right,
                sum.modified
            )
        };
        let deep = cmp.compare_contents;
        let can_sync = !s.explorer.loading
            && !s.explorer.busy
            && !pane.loading
            && pane.error.is_none()
            && s.explorer.error.is_none();
        let mut bar = row()
            .key("pane-compare-bar")
            .w_full()
            .h(34.0)
            .px(8.0)
            .gap(4.0)
            .center_y()
            .fill(p.surface)
            .scroll_x()
            .child(
                text(summary_text)
                    .font(fs_medium(11.5))
                    .color(p.text)
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate(),
            )
            .child(
                button(if deep { "Bytes: On" } else { "Bytes: Off" }, p, move |s| {
                    run_compare(s, !deep);
                })
                .key("pane-compare-bytes")
                .help("Compare file contents byte-for-byte when file sizes match"),
            )
            .child(
                button("Select diffs", p, select_differences)
                    .key("pane-select-diffs")
                    .disabled(sum.total_diffs() == 0),
            );
        if sum.only_left > 0 {
            bar = bar.child(
                button("Copy missing →", p, |s| sync_missing(s, true))
                    .key("pane-sync-right")
                    .help(format!("Copy {} left-only item(s) to right pane (undoable)", sum.only_left))
                    .disabled(!can_sync),
            );
        }
        if sum.only_right > 0 {
            bar = bar.child(
                button("← Copy missing", p, |s| sync_missing(s, false))
                    .key("pane-sync-left")
                    .help(format!("Copy {} right-only item(s) to left pane (undoable)", sum.only_right))
                    .disabled(!can_sync),
            );
        }
        if sum.only_left > 0 && sum.only_right > 0 {
            bar = bar.child(
                button("Sync both", p, sync_both)
                    .key("pane-sync-both")
                    .help(format!(
                        "Copy {} left-only and {} right-only items. Existing names remain untouched.",
                        sum.only_left, sum.only_right
                    ))
                    .disabled(!can_sync),
            );
        }
        Some(
            bar.child(
                tool("Clear compare", icons::close_x(12.0, p.text_muted), p)
                    .key("pane-compare-clear")
                    .on_press(clear_compare),
            ),
        )
    } else {
        None
    };

    let mut list = col()
        .key(format!("pane-rows-{}", pane.version))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default());
    if pane.order.is_empty() {
        let msg = pane.error.as_deref().unwrap_or(if pane.loading {
            "Reading folder…"
        } else {
            "This folder is empty."
        });
        list = list.child(
            text(msg.to_owned())
                .font(fs(12.0))
                .color(p.text_muted)
                .padding(12.0)
                .wrap_anywhere(),
        );
    } else {
        list = list.child(
            col()
                .w_full()
                .growth(rune::GrowthSpec::default())
                .virtual_rows_version(pane.version)
                .virtual_rows(
                    pane.order.len(),
                    34.0,
                    |_: &AppState, i| format!("pane-{i}").into(),
                    move |s, i| line(s, i, p),
                ),
        );
    }
    if !pane.loading && pane.error.is_none() {
        list = drop_target(list, root.clone());
    }
    let ready = !s.explorer.loading
        && !s.explorer.busy
        && !pane.loading
        && pane.error.is_none()
        && s.explorer.error.is_none();
    let mut actions = toolbar(p).gap(2.0).scroll_x();
    for (label, right, moving) in [
        ("Copy →", true, false),
        ("Move →", true, true),
        ("← Copy", false, false),
        ("← Move", false, true),
    ] {
        let count = if right {
            s.explorer.selected.len()
        } else {
            pane.selected.len()
        };
        actions = actions.child(
            button(label, p, move |s| send(s, right, moving))
                .help(format!("Transfer {count} selected item(s)"))
                .disabled(!ready || count == 0),
        );
    }
    let mut panel = col()
        .w(width)
        .h_full()
        .min_h(0.0)
        .child(header)
        .child(h_div(p.border));
    if let Some(bar) = compare_bar {
        panel = panel.child(bar).child(h_div(p.border));
    }
    panel
        .child(list)
        .child(h_div(p.border))
        .child(actions)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn copies_both_directions_and_swaps() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("left"), d.path().join("right"));
        for path in [&a, &b] {
            std::fs::create_dir(path).unwrap();
        }
        std::fs::write(a.join("a"), b"left").unwrap();
        std::fs::write(a.join("c"), b"left-sync").unwrap();
        std::fs::write(b.join("b"), b"right").unwrap();
        let mut s = AppState::default();
        s.active_tab = ViewTab::Explorer;
        s.explorer.target = Some((MachineTab::Local, true));
        s.explorer.local.items.push(Tab {
            path: a.to_string_lossy().into_owned(),
            ..Default::default()
        });
        load(&mut s, true);
        open(&mut s, b.clone());
        run_compare(&mut s, false);
        assert_eq!(s.explorer.pane.compare.as_ref().unwrap().summary.total_diffs(), 3);
        select_differences(&mut s);
        assert_eq!(s.explorer.selected.len(), 2);
        assert_eq!(s.explorer.pane.selected.len(), 1);
        sync_missing(&mut s, true);
        assert_eq!(std::fs::read(b.join("a")).unwrap(), b"left");
        assert_eq!(std::fs::read(b.join("c")).unwrap(), b"left-sync");
        let i = s
            .explorer
            .pane
            .entries
            .iter()
            .position(|e| e.name.as_ref() == "b")
            .unwrap();
        s.explorer.pane.selected.clear();
        s.explorer.pane.selected.insert(i);
        send(&mut s, false, false);
        assert_eq!(std::fs::read(a.join("b")).unwrap(), b"right");

        std::fs::write(a.join("new-left"), b"west").unwrap();
        std::fs::write(b.join("new-right"), b"east").unwrap();
        load(&mut s, true);
        open(&mut s, b.clone());
        run_compare(&mut s, false);
        sync_both(&mut s);
        assert_eq!(std::fs::read(b.join("new-left")).unwrap(), b"west");
        assert_eq!(std::fs::read(a.join("new-right")).unwrap(), b"east");

        swap(&mut s);
        assert_eq!(s.explorer.path(), b.to_string_lossy());
        assert_eq!(s.explorer.pane.path, Some(a));
    }
}
