//! Only watch the displayed local folders. Directory timestamp polling avoids
//! keeping removable volumes open and never walks the directory on idle ticks.
use super::*;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, SystemTime};

#[derive(Default)]
pub(super) struct Watch {
    worker: Option<(u64, u64, mpsc::Sender<()>)>,
    dirty: [bool; 2],
    reading: bool,
    pub stamp: Option<SystemTime>,
}

pub(super) fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn visible(s: &AppState) -> bool {
    s.active_tab == ViewTab::Explorer
        && s.machine_tab == MachineTab::Local
        && !s.shell.hidden
        && !s.appearance_open
        && !s.shell.exiting
        && s.explorer.target == Some((MachineTab::Local, true))
        && !s.explorer.path().is_empty()
}

pub(super) fn poll(s: &mut AppState) {
    if s.handle.is_none() || cfg!(test) || rune::is_headless() {
        return;
    }
    if !visible(s) {
        s.explorer.watch.worker = None;
        return;
    }
    let b = &mut s.explorer;
    if b.loading || b.pane.loading {
        return;
    }
    let (left, right) = (b.generation, b.pane.version);
    if b.watch
        .worker
        .as_ref()
        .is_none_or(|(l, r, _)| (*l, *r) != (left, right))
    {
        let (cancel, rx) = mpsc::channel::<()>();
        let paths = [Some(PathBuf::from(b.path())), b.pane.path.clone()];
        let mut previous = [b.watch.stamp, b.pane.stamp];
        let handle = s.handle.clone().unwrap();
        let started = std::thread::Builder::new()
            .name("folder-watch".into())
            .spawn(move || {
                while matches!(
                    rx.recv_timeout(Duration::from_secs(1)),
                    Err(RecvTimeoutError::Timeout)
                ) {
                    let current = paths
                        .each_ref()
                        .map(|path| path.as_deref().and_then(modified));
                    if current == previous {
                        continue;
                    }
                    let changed = [current[0] != previous[0], current[1] != previous[1]];
                    previous = current;
                    handle.update(move |s, _| {
                        let b = &mut s.explorer;
                        if b.generation == left {
                            b.watch.dirty[0] |= changed[0];
                        }
                        if b.pane.version == right {
                            b.watch.dirty[1] |= changed[1];
                        }
                    });
                }
            });
        if started.is_ok() {
            b.watch.worker = Some((left, right, cancel));
        }
    }
    if b.busy
        || b.sorting
        || b.watch.reading
        || b.prompt.is_some()
        || b.media.showing()
        || b.preview.is_some()
        || b.editing_address
        || b.archive.session.is_some()
        || b.archive.busy()
        || b.archive.dialog_open()
        || transfers::busy(b)
        || s.commands.open
        || s.storage_ui.confirm.is_some()
    {
        return;
    }
    if std::mem::take(&mut b.watch.dirty[1])
        && let Some(path) = b.pane.path.clone()
    {
        split::refresh(s, path);
    }
    if std::mem::take(&mut s.explorer.watch.dirty[0]) {
        refresh(s);
    }
}

fn refresh(s: &mut AppState) {
    let (tag_filter, text_query) = shelf::parse_tag_filter(&s.explorer.query, &s.settings.storage_tools.tag_colors);
    let folder_tags = if tag_filter.is_some() {
        shelf::folder_tags(s, s.explorer.path())
    } else {
        HashMap::new()
    };
    let b = &mut s.explorer;
    b.watch.reading = true;
    let (generation, revision) = (b.generation, b.revision);
    let (path, sort, descending) = (PathBuf::from(b.path()), b.sort, b.descending);
    storage::bg(
        s,
        "folder-refresh",
        move || {
            let stamp = modified(&path);
            let result = explorer::list(&path).map(|(entries, skipped)| {
                let mut order = explorer::visible(&entries, &text_query, sort, descending);
                if let Some(want) = &tag_filter {
                    order.retain(|&idx| {
                        match shelf::lookup_folder_tag(&folder_tags, entries[idx].name.as_ref()) {
                            Some(t) => want == "any" || want == "*" || t.eq_ignore_ascii_case(want),
                            None => false,
                        }
                    });
                }
                (entries, order, skipped)
            });
            (stamp, result)
        },
        move |s, (stamp, result)| {
            let b = &mut s.explorer;
            b.watch.reading = false;
            if generation != b.generation {
                return;
            }
            if b.sorting
                || b.revision != revision
                || b.prompt.is_some()
                || b.media.showing()
                || b.preview.is_some()
            {
                b.watch.dirty[0] = true;
                return;
            }
            b.watch.stamp = stamp;
            match result {
                Ok((entries, order, skipped)) => {
                    let selected: BTreeSet<_> = b
                        .selected
                        .iter()
                        .map(|&i| b.entry(i).name.as_ref())
                        .collect();
                    let name = |pos: Option<usize>| pos.map(|i| b.entry(i).name.as_ref());
                    let (cursor, anchor) = (name(b.cursor), name(b.anchor));
                    let mut keep = BTreeSet::new();
                    let (mut next_cursor, mut next_anchor) = (None, None);
                    if !selected.is_empty() || cursor.is_some() || anchor.is_some() {
                        for (i, &index) in order.iter().enumerate() {
                            let key = entries[index].name.as_ref();
                            if selected.contains(key) {
                                keep.insert(i);
                            }
                            if Some(key) == cursor {
                                next_cursor = Some(i);
                            }
                            if Some(key) == anchor {
                                next_anchor = Some(i);
                            }
                        }
                    }
                    b.selected = keep;
                    b.cursor = next_cursor;
                    b.anchor = next_anchor;
                    b.error = None;
                    b.entries = Arc::new(entries);
                    b.order = order;
                    b.skipped = skipped;
                }
                Err(e) => {
                    b.clear_selection();
                    b.order.clear();
                    b.entries = Arc::default();
                    b.error = Some(e.to_string());
                }
            }
            b.media.clear_thumbnails();
            // Keep the scroll key stable while invalidating row caches and context menus.
            b.generation += 1;
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refresh_preserves_filter_and_selection_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        std::fs::write(path.join("b.txt"), b"b").unwrap();
        let mut s = AppState::default();
        s.explorer.target = Some((MachineTab::Local, true));
        s.explorer.local.items.push(Tab {
            path: path.to_string_lossy().into_owned(),
            ..Default::default()
        });
        s.explorer.query = ".txt".into();
        load(&mut s, false);
        s.explorer.select(0, false, false);
        let revision = s.explorer.revision;
        std::fs::write(path.join("a.txt"), b"a").unwrap();
        std::fs::write(path.join("d.csv"), b"d").unwrap();
        refresh(&mut s);
        assert_eq!(s.explorer.order.len(), 2);
        assert_eq!(s.explorer.cursor, Some(1));
        assert!(s.explorer.selected.contains(&1));
        assert_eq!(s.explorer.revision, revision);
        std::fs::remove_file(path.join("b.txt")).unwrap();
        refresh(&mut s);
        assert!(s.explorer.selected.is_empty());
        assert!(s.explorer.cursor.is_none());
    }
}
