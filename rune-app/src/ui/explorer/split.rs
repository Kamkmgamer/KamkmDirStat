//! A second local destination pane. All destructive operations go through the shared queue.
use super::*;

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
}

pub(super) fn close(s: &mut AppState) {
    let version = s.explorer.pane.version + 1;
    s.explorer.pane = Pane {
        version,
        ..Default::default()
    };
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
            } else {
                shell_open(s, target.to_string_lossy().into_owned(), OpenAction::Open);
            }
        })
        .child(if dir {
            icons::directory(18.0)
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
            button("Swap", p, swap)
                .key("pane-swap")
                .help("Make this folder the main pane"),
        )
        .child(tool("Close second pane", icons::close_x(14.0, p.text), p).on_press(close));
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
    col()
        .w(width)
        .h_full()
        .min_h(0.0)
        .child(header)
        .child(h_div(p.border))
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
        s.explorer.select(0, false, false);
        send(&mut s, true, false);
        assert_eq!(std::fs::read(b.join("a")).unwrap(), b"left");
        let i = s
            .explorer
            .pane
            .entries
            .iter()
            .position(|e| e.name.as_ref() == "b")
            .unwrap();
        s.explorer.pane.selected.insert(i);
        send(&mut s, false, false);
        assert_eq!(std::fs::read(a.join("b")).unwrap(), b"right");
        swap(&mut s);
        assert_eq!(s.explorer.path(), b.to_string_lossy());
        assert_eq!(s.explorer.pane.path, Some(a));
    }
}
