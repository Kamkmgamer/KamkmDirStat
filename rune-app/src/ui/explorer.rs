use super::state::{AppState, MachineTab, ViewTab};
use super::{drives_state, fs, fs_medium, h_div, icons, server_state, storage_state as storage, tool};
use crate::backend::{
    explorer::{self, Entry, Sort},
    open::{self, OpenAction},
    remote,
    sshc::FileKind,
};
use crate::format::{format_bytes, format_count};
use crate::theme::Palette;
use rune::{El, Key, KeyEvent, ScrollSpec, TextEdit, Tx, col, el, row, text, text_input};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Default, Clone)]
struct Tab {
    path: String,
    back: Vec<String>,
    forward: Vec<String>,
}

impl Tab {
    fn visit(&mut self, path: String) {
        if self.path != path {
            self.back.push(std::mem::replace(&mut self.path, path));
            self.forward.clear();
        }
    }

    fn travel(&mut self, back: bool) -> bool {
        let (from, to) = if back {
            (&mut self.back, &mut self.forward)
        } else {
            (&mut self.forward, &mut self.back)
        };
        let Some(path) = from.pop() else { return false };
        to.push(std::mem::replace(&mut self.path, path));
        true
    }
}

#[derive(Default)]
struct Tabs {
    items: Vec<Tab>,
    active: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum Prompt {
    Folder,
    Rename,
}

#[derive(Default)]
pub struct Explorer {
    local: Tabs,
    remote: Tabs,
    target: Option<(MachineTab, bool)>,
    generation: u64,
    revision: u64,
    address: TextEdit,
    editing_address: bool,
    filter: TextEdit,
    query: String,
    sort: Sort,
    descending: bool,
    entries: Arc<Vec<Entry>>,
    order: Vec<usize>,
    selected: BTreeSet<usize>,
    cursor: Option<usize>,
    anchor: Option<usize>,
    skipped: usize,
    loading: bool,
    sorting: bool,
    error: Option<String>,
    preview: Option<String>,
    preview_seq: u64,
    cancel_size: Option<Arc<std::sync::atomic::AtomicBool>>,
    clipboard: Option<(Vec<PathBuf>, bool)>,
    prompt: Option<Prompt>,
    name: TextEdit,
    busy: bool,
    compact: bool,
}

impl Explorer {
    fn tabs(&self) -> &Tabs {
        if matches!(self.target, Some((MachineTab::Remote, _))) {
            &self.remote
        } else {
            &self.local
        }
    }

    fn tabs_mut(&mut self) -> &mut Tabs {
        if matches!(self.target, Some((MachineTab::Remote, _))) {
            &mut self.remote
        } else {
            &mut self.local
        }
    }

    fn tab_mut(&mut self) -> &mut Tab {
        let tabs = self.tabs_mut();
        &mut tabs.items[tabs.active]
    }

    fn path(&self) -> &str {
        let tabs = self.tabs();
        tabs.items.get(tabs.active).map_or("", |tab| tab.path.as_str())
    }

    fn close_preview(&mut self) {
        if let Some(cancel) = self.cancel_size.take() {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.preview = None;
        self.preview_seq += 1;
    }

    fn clear_selection(&mut self) {
        self.selected.clear();
        self.cursor = None;
        self.anchor = None;
        self.prompt = None;
        self.close_preview();
    }

    fn select(&mut self, index: usize, toggle: bool, range: bool) {
        if index >= self.order.len() {
            return;
        }
        if !range || self.anchor.is_none() {
            self.anchor = Some(index);
        }
        let previous = self.anchor.unwrap_or(index);
        if !toggle {
            self.selected.clear();
        }
        if range {
            self.selected.extend(previous.min(index)..=previous.max(index));
        } else if !self.selected.insert(index) {
            self.selected.remove(&index);
        }
        self.cursor = Some(index);
        self.prompt = None;
        self.close_preview();
    }

    fn entry(&self, index: usize) -> &Entry {
        &self.entries[self.order[index]]
    }

    fn full(&self, index: usize) -> String {
        let name = &self.entry(index).name;
        if matches!(self.target, Some((MachineTab::Remote, _))) {
            format!("{}/{}", self.path().trim_end_matches('/'), name)
        } else {
            Path::new(self.path()).join(name.as_ref()).to_string_lossy().into_owned()
        }
    }
}

pub fn disconnect(state: &mut AppState) {
    let browser = &mut state.explorer;
    browser.remote = Tabs::default();
    if matches!(browser.target, Some((MachineTab::Remote, _))) {
        browser.target = None;
        browser.generation += 1;
        browser.entries = Arc::default();
        browser.order.clear();
        browser.clear_selection();
    }
}

pub fn poll(state: &mut AppState) -> bool {
    if state.active_tab != ViewTab::Explorer {
        return false;
    }
    let remote = state.machine_tab == MachineTab::Remote;
    let target = (state.machine_tab, !remote || state.server.connected);
    let browser = &mut state.explorer;
    if browser.target != Some(target) {
        browser.target = Some(target);
        let tabs = browser.tabs_mut();
        if tabs.items.is_empty() {
            let path = if remote {
                "/".into()
            } else {
                dirs::home_dir()
                    .or_else(|| std::env::current_dir().ok())
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            };
            tabs.items.push(Tab {
                path,
                ..Default::default()
            });
        }
        load(state, true);
        return true;
    }
    if browser.query != browser.filter.text {
        browser.query.clone_from(&browser.filter.text);
        reorder(state);
        return true;
    }
    false
}

fn load(state: &mut AppState, reset: bool) {
    let browser = &mut state.explorer;
    let path = browser.path().to_owned();
    browser.clear_selection();
    browser.generation += 1;
    let generation = browser.generation;
    browser.entries = Arc::default();
    browser.order.clear();
    browser.skipped = 0;
    browser.sorting = false;
    browser.error = None;
    browser.address = TextEdit::new(path.clone());
    browser.editing_address = false;
    if reset {
        browser.filter = TextEdit::default();
        browser.query.clear();
    }
    browser.loading = false;
    let remote = state.machine_tab == MachineTab::Remote;
    if remote && !state.server.connected {
        browser.error = Some("Connect to an SSH server in the connection panel to browse its files.".into());
        return;
    }
    let machine = if remote { state.server.machine.clone() } else { None };
    browser.loading = true;
    storage::bg(
        state,
        "explorer-list",
        move || -> Result<_, String> {
            if !remote {
                return explorer::list(Path::new(&path)).map_err(|error| error.to_string());
            }
            let session = machine.and_then(|machine| machine.session()).ok_or("SSH session closed")?;
            let sftp = session.sftp()?;
            let result = sftp.read_dir(&path);
            sftp.close();
            let mut skipped = 0;
            let entries = result?
                .into_iter()
                .filter_map(|item| {
                    if !matches!(item.kind, FileKind::File | FileKind::Dir)
                        || item.name.contains(['/', '\0'])
                        || matches!(item.name.as_str(), "" | "." | "..")
                    {
                        skipped += 1;
                        return None;
                    }
                    Some(Entry {
                        name: item.name.into(),
                        dir: item.kind == FileKind::Dir,
                        size: item.size,
                        modified: item.mtime,
                    })
                })
                .collect();
            Ok((entries, skipped))
        },
        move |state, result| {
            let browser = &mut state.explorer;
            if browser.generation != generation {
                return;
            }
            browser.loading = false;
            match result {
                Err(error) => browser.error = Some(error),
                Ok((entries, skipped)) => {
                    browser.entries = Arc::new(entries);
                    browser.skipped = skipped;
                    reorder(state);
                }
            }
        },
    );
}

fn reorder(state: &mut AppState) {
    let browser = &mut state.explorer;
    if browser.loading || browser.sorting {
        return;
    }
    browser.clear_selection();
    browser.order.clear();
    browser.sorting = true;
    let (generation, entries, query, sort, descending) = (
        browser.generation,
        browser.entries.clone(),
        browser.query.clone(),
        browser.sort,
        browser.descending,
    );
    storage::bg(
        state,
        "explorer-sort",
        move || (explorer::visible(&entries, &query, sort, descending), query),
        move |state, (order, query)| {
            let browser = &mut state.explorer;
            if browser.generation != generation {
                return;
            }
            browser.sorting = false;
            if (browser.sort, browser.descending, &browser.query) != (sort, descending, &query) {
                return reorder(state);
            }
            browser.revision += 1;
            browser.order = order;
        },
    );
}

pub fn browse_hit(state: &mut AppState, path: &str, dir: bool) {
    let path = Path::new(path);
    let Some(folder) = (if dir { Some(path) } else { path.parent() }) else {
        return;
    };
    if !folder.is_absolute() {
        return;
    }
    state.machine_tab = MachineTab::Local;
    state.set_tab(ViewTab::Explorer);
    let browser = &mut state.explorer;
    browser.target = Some((MachineTab::Local, true));
    if browser.local.items.is_empty() {
        browser.local.items.push(Tab {
            path: folder.to_string_lossy().into_owned(),
            ..Default::default()
        });
    }
    visit(state, folder.to_string_lossy().into_owned());
}

fn visit(state: &mut AppState, path: String) {
    let valid = if state.machine_tab == MachineTab::Remote {
        path.starts_with('/')
    } else {
        Path::new(&path).is_absolute()
    };
    if !valid || path.contains('\0') {
        return storage::toast_error(state, "Enter an absolute folder path.");
    }
    state.explorer.tab_mut().visit(path);
    load(state, true);
}

fn up(state: &mut AppState) {
    let path = state.explorer.path();
    let parent = if state.machine_tab == MachineTab::Remote {
        path.trim_end_matches('/')
            .rsplit_once('/')
            .map(|(parent, _)| if parent.is_empty() { "/".into() } else { parent.to_owned() })
    } else {
        Path::new(path).parent().map(|parent| parent.to_string_lossy().into_owned())
    };
    if let Some(parent) = parent {
        visit(state, parent);
    }
}

fn travel(state: &mut AppState, back: bool) {
    if state.explorer.tab_mut().travel(back) {
        load(state, true);
    }
}

fn change_tab(state: &mut AppState, index: usize) {
    let tabs = state.explorer.tabs_mut();
    if index == tabs.items.len() {
        tabs.items.push(tabs.items[tabs.active].clone());
    }
    tabs.active = index;
    load(state, true);
}

fn close_tab(state: &mut AppState) {
    close_at(state, state.explorer.tabs().active);
}

fn close_at(state: &mut AppState, index: usize) {
    let tabs = state.explorer.tabs_mut();
    if tabs.items.len() <= 1 || index >= tabs.items.len() {
        return;
    }
    tabs.items.remove(index);
    if index != tabs.active {
        tabs.active -= usize::from(index < tabs.active);
        return;
    }
    tabs.active = tabs.active.min(tabs.items.len() - 1);
    load(state, true);
}

fn activate(state: &mut AppState, index: usize) {
    let browser = &state.explorer;
    if index >= browser.order.len() {
        return;
    }
    let path = browser.full(index);
    if browser.entry(index).dir {
        return visit(state, path);
    }
    if state.machine_tab == MachineTab::Remote {
        return storage::toast(state, "Use Download copy to save a temporary local copy.");
    }
    storage::bg(
        state,
        "explorer-open",
        move || open::open_local(&path, OpenAction::Open, false),
        |state, result| storage::after_open(state, OpenAction::Open, result),
    );
}

fn preview(state: &mut AppState) {
    let browser = &mut state.explorer;
    let showing = browser.preview.is_some();
    browser.close_preview();
    if showing {
        return;
    }
    let Some(&index) = browser.selected.first() else { return };
    let path = browser.full(index);
    if state.machine_tab == MachineTab::Remote {
        browser.preview = Some(path);
        return;
    }
    let seq = browser.preview_seq;
    if browser.entry(index).dir {
        browser.preview = Some(format!("Measuring {path}…"));
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        browser.cancel_size = Some(cancel.clone());
        return storage::bg(
            state,
            "explorer-size",
            move || (explorer::summary(Path::new(&path), &cancel), path),
            move |state, ((bytes, files, errors), path)| {
                if state.explorer.preview_seq == seq {
                    state.explorer.cancel_size = None;
                    state.explorer.preview = Some(format!(
                        "{path}\n\n{} in {} files\n{errors} folder read errors",
                        format_bytes(bytes),
                        format_count(files)
                    ));
                }
            },
        );
    }
    browser.preview = Some("Reading preview…".into());
    storage::bg(
        state,
        "explorer-preview",
        move || explorer::preview(Path::new(&path)),
        move |state, result| {
            if state.explorer.preview_seq == seq {
                state.explorer.preview = Some(result.unwrap_or_else(|error| error.to_string()));
            }
        },
    );
}

fn job(state: &mut AppState, work: impl FnOnce() -> Result<String, String> + Send + 'static) {
    if state.explorer.busy {
        return storage::toast_error(state, "Wait for the current operation to finish.");
    }
    state.explorer.busy = true;
    storage::bg(state, "explorer-job", work, |state, result| {
        state.explorer.busy = false;
        if state.machine_tab == MachineTab::Local && state.explorer.target == Some((MachineTab::Local, true)) {
            load(state, false);
        }
        match result {
            Ok(message) => storage::toast(state, message),
            Err(error) => storage::toast_error(state, error),
        }
    });
}

fn clipboard(state: &mut AppState, moving: bool) {
    let browser = &mut state.explorer;
    if browser.selected.is_empty() {
        return;
    }
    if !moving && browser.selected.iter().any(|&index| browser.entry(index).dir) {
        return storage::toast_error(state, "Copy supports regular files only.");
    }
    let paths = browser
        .selected
        .iter()
        .map(|&index| PathBuf::from(browser.full(index)))
        .collect();
    browser.clipboard = Some((paths, moving));
}

fn paste(state: &mut AppState) {
    let browser = &mut state.explorer;
    if browser.busy || browser.error.is_some() || browser.loading {
        return;
    }
    let Some((paths, moving)) = browser.clipboard.clone() else {
        return;
    };
    let destination = PathBuf::from(browser.path());
    if moving {
        browser.clipboard = None;
    }
    job(state, move || {
        for (completed, source) in paths.iter().enumerate() {
            let name = source.file_name().ok_or("Missing file name")?;
            explorer::transfer(source, &destination.join(name), moving)
                .map_err(|error| format!("{completed} completed. {}: {error}", source.display()))?;
        }
        Ok(format!(
            "{} {} item(s).",
            if moving { "Moved" } else { "Copied" },
            paths.len()
        ))
    });
}

fn prompt(state: &mut AppState, kind: Prompt) {
    let browser = &mut state.explorer;
    if browser.busy || browser.loading || browser.error.is_some() {
        return;
    }
    browser.name = TextEdit::default();
    if kind == Prompt::Rename {
        if browser.selected.len() != 1 {
            return;
        }
        browser.name = TextEdit::new(browser.entry(*browser.selected.first().unwrap()).name.to_string());
    }
    browser.prompt = Some(kind);
}

fn submit(state: &mut AppState) {
    let browser = &mut state.explorer;
    let Some(kind) = browser.prompt else { return };
    let target = match explorer::child(Path::new(browser.path()), &browser.name.text) {
        Ok(target) => target,
        Err(error) => return storage::toast_error(state, error.to_string()),
    };
    browser.prompt = None;
    match kind {
        Prompt::Folder => job(state, move || {
            std::fs::create_dir(target)
                .map(|_| "Folder created.".into())
                .map_err(|error| error.to_string())
        }),
        Prompt::Rename => {
            let Some(&index) = browser.selected.first() else { return };
            let source = PathBuf::from(browser.full(index));
            job(state, move || {
                explorer::transfer(&source, &target, true)
                    .map(|_| "Renamed.".into())
                    .map_err(|error| error.to_string())
            });
        }
    }
}

fn ask_recycle(state: &mut AppState) {
    let browser = &state.explorer;
    if browser.selected.is_empty() || browser.busy {
        return;
    }
    let paths: Vec<_> = browser.selected.iter().map(|&index| browser.full(index)).collect();
    state.storage_ui.confirm = Some(storage::StorageConfirm {
        title: format!("Move {} item(s) to the {}?", paths.len(), crate::backend::delete::bin_name()),
        text: "Selected folders include their contents. Existing scans are snapshots and won't be changed.".into(),
        detail: paths.iter().take(5).cloned().collect::<Vec<_>>().join("\n"),
        detail_label: if paths.len() > 5 { "First five items" } else { "Selection" }.into(),
        ok: "Move to trash".into(),
        action: storage::PendingAction::RecycleLive(paths),
    });
}

pub fn recycle(state: &mut AppState, paths: Vec<String>) {
    job(state, move || {
        let env = crate::backend::cleanup::CleanupEnv::system();
        for (completed, path) in paths.iter().enumerate() {
            (env.trash)(path).map_err(|error| format!("{completed} completed. {path}: {error}"))?;
        }
        Ok(format!("Moved {} item(s) to trash.", paths.len()))
    });
}

fn download(state: &mut AppState) {
    let browser = &state.explorer;
    let Some(&index) = browser.selected.first() else { return };
    if browser.entry(index).dir || browser.selected.len() != 1 {
        return;
    }
    let path = browser.full(index);
    let Some(machine) = state.server.machine.clone() else { return };
    job(state, move || {
        let session = machine.session().ok_or("SSH session closed")?;
        let local = remote::download_remote(&session, &path, &Default::default(), &Default::default(), &Default::default())?;
        open::reveal(local.to_str().ok_or("Invalid local path")?)?;
        Ok(format!("Temporary copy: {}", local.display()))
    });
}

fn scan(state: &mut AppState) {
    let path = state.explorer.path().to_owned();
    if state.machine_tab == MachineTab::Remote {
        if state.server.scan_active {
            return state.set_tab(ViewTab::Storage);
        }
        state.server.scan_opts.path = path.clone();
        state.ssh_path_edit = TextEdit::new(path);
        server_state::scan(state);
    } else {
        if state.local.scanning {
            return state.set_tab(ViewTab::Storage);
        }
        state.local_folder_edit = TextEdit::default();
        state.local_folder_edit.text = path;
        storage::start_local_scan(state);
    }
}

fn search_drives(state: &mut AppState) {
    state.set_tab(ViewTab::Storage);
    state.search_edit = TextEdit::default();
    state.search_edit.text = state.explorer.filter.text.clone();
    storage::sw_mut(state).search_text = state.search_edit.text.clone();
    storage::sw_mut(state).files_mode = true;
    storage::sw_mut(state).clean = None;
    if storage::sw(state).scope == storage::FindScope::Drives {
        storage::start_search(state);
    } else {
        drives_state::set_scope(state, storage::FindScope::Drives);
    }
}

fn edit_address(state: &mut AppState, tx: &mut Tx) {
    state.explorer.editing_address = true;
    tx.focus_when_shown("browse-address", true);
}

pub fn key(state: &mut AppState, event: &KeyEvent, tx: &mut Tx) -> bool {
    let browser = &mut state.explorer;
    if browser.tabs().items.is_empty() || browser.target.map(|target| target.0) != Some(state.machine_tab) {
        return false;
    }
    let local = state.machine_tab == MachineTab::Local;
    let typing = tx.text_focused();
    match &event.key {
        Key::Escape if browser.editing_address => {
            browser.editing_address = false;
            browser.address = TextEdit::new(browser.path().to_owned());
            tx.blur();
        }
        Key::Escape => {
            browser.prompt = None;
            browser.close_preview();
            browser.address = TextEdit::new(browser.path().to_owned());
            browser.filter = TextEdit::default();
            tx.blur();
        }
        _ if event.is_command('l') => edit_address(state, tx),
        Key::Text(value) if event.mods.alt && value.eq_ignore_ascii_case("d") => edit_address(state, tx),
        Key::Tab if event.mods.ctrl || event.mods.cmd => {
            let tabs = browser.tabs();
            let count = tabs.items.len();
            if count > 1 {
                let next = (tabs.active + if event.mods.shift { count - 1 } else { 1 }) % count;
                change_tab(state, next);
                tx.scroll_into_view(format!("browse-tab-{next}"));
            }
        }
        _ if local && event.mods.shift && event.is_command('n') => {
            prompt(state, Prompt::Folder);
            tx.focus_when_shown("browse-name", true);
        }
        _ if event.is_command('f') => tx.focus("browse-filter", true),
        _ if event.is_command('t') => {
            let index = browser.tabs().items.len();
            change_tab(state, index);
            tx.scroll_into_view(format!("browse-tab-{index}"));
        }
        _ if event.is_command('w') => close_tab(state),
        Key::Function(5) => load(state, false),
        Key::Left | Key::Right if event.mods.alt => travel(state, event.key == Key::Left),
        Key::Up if event.mods.alt => up(state),
        _ if typing => return false,
        _ if event.is_command('a') => {
            browser.clear_selection();
            browser.selected.extend(0..browser.order.len());
        }
        _ if event.is_command('c') && local => clipboard(state, false),
        _ if event.is_command('x') && local => clipboard(state, true),
        _ if event.is_command('v') && local => paste(state),
        _ if event.mods.cmd || event.mods.alt || event.mods.ctrl || event.mods.logo => return false,
        Key::Function(2) if local => {
            prompt(state, Prompt::Rename);
            tx.focus_when_shown("browse-name", true);
        }
        Key::Delete if local && !event.mods.shift => ask_recycle(state),
        Key::Backspace => travel(state, true),
        Key::Text(value) if value == " " => preview(state),
        Key::Enter if browser.cursor.is_some() => {
            let index = browser.cursor.unwrap();
            activate(state, index);
        }
        Key::Down | Key::Up | Key::Home | Key::End if !browser.order.is_empty() => {
            let last = browser.order.len() - 1;
            let index = match event.key {
                Key::Home => 0,
                Key::End => last,
                Key::Up => browser.cursor.unwrap_or(0).saturating_sub(1),
                _ => browser.cursor.map_or(0, |index| (index + 1).min(last)),
            };
            browser.select(index, false, event.mods.shift);
            tx.scroll_into_view(format!("browse-item-{index}"));
        }
        _ => return false,
    }
    true
}

pub fn demo(state: &mut AppState) {
    state.machine_tab = MachineTab::Local;
    let browser = &mut state.explorer;
    browser.target = Some((MachineTab::Local, true));
    let path = "C:\\Projects";
    browser.local.items.push(Tab {
        path: path.into(),
        ..Default::default()
    });
    browser.address = TextEdit::new(path);
    browser.entries = Arc::new(
        [
            "Design",
            "Documents",
            "Exports",
            "archive.zip",
            "notes.txt",
            "weekly report.pdf",
        ]
        .into_iter()
        .enumerate()
        .map(|(index, name)| Entry {
            name: name.into(),
            dir: index < 3,
            size: (index as u64 + 1) * 262144,
            modified: None,
        })
        .collect(),
    );
    browser.order = (0..browser.entries.len()).collect();
    browser.select(2, false, false);
}

pub fn footer(state: &AppState) -> String {
    let browser = &state.explorer;
    let mut line = if browser.query.is_empty() {
        let noun = if browser.entries.len() == 1 { "item" } else { "items" };
        format!("{} {noun}", format_count(browser.entries.len()))
    } else {
        format!(
            "{} of {} items",
            format_count(browser.order.len()),
            format_count(browser.entries.len())
        )
    };
    if !browser.selected.is_empty() {
        line.push_str(&format!("  ·  {} selected", format_count(browser.selected.len())));
    }
    if browser.skipped != 0 {
        line.push_str(&format!("  ·  {} inaccessible, linked or unsupported", browser.skipped));
    }
    if browser.busy {
        line.push_str("  ·  File operation in progress…");
    }
    if let Some((paths, moving)) = &browser.clipboard {
        line.push_str(&format!("  ·  {} to {}", paths.len(), if *moving { "move" } else { "copy" }));
    }
    line
}

fn button(label: &str, palette: Palette, action: impl Fn(&mut AppState) + 'static) -> El {
    row()
        .h(28.0)
        .px(8.0)
        .center_y()
        .radius(5.0)
        .hover(palette.hover)
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .on_press(action)
        .child(
            text(label.to_owned())
                .font(fs_medium(12.0))
                .color(palette.text)
                .min_w(0.0)
                .truncate(),
        )
}

fn field(
    edit: &TextEdit,
    key: &'static str,
    hint: &'static str,
    palette: Palette,
    get: fn(&mut AppState) -> &mut TextEdit,
    submit: fn(&mut AppState),
) -> El {
    row()
        .grow(1.0)
        .min_w(0.0)
        .h(30.0)
        .px(8.0)
        .center_y()
        .radius(5.0)
        .fill(palette.input_bg)
        .border(1.0, palette.input)
        .child(
            text_input(edit, fs(13.0))
                .key(key)
                .label(hint)
                .single_line()
                .w_full()
                .color(palette.text)
                .placeholder(hint, palette.text_faint)
                .on_edit(get)
                .on_submit(move |state: &mut AppState, tx| {
                    submit(state);
                    tx.blur();
                }),
        )
}

fn toolbar(palette: Palette) -> El {
    row().w_full().h(36.0).px(8.0).gap(3.0).center_y().fill(palette.surface)
}

pub(super) fn places(state: &AppState, palette: Palette) -> El {
    let mut list = col().w_full().grow(1.0).min_h(0.0).gap(4.0).scroll(ScrollSpec::default());
    let link = |path: &str, label: &str, icon: El| {
        let target = path.to_owned();
        let active = path == state.explorer.path();
        row()
            .w_full()
            .h(32.0)
            .px(8.0)
            .gap(8.0)
            .center_y()
            .radius(5.0)
            .role("button")
            .label(label.to_owned())
            .help(target.clone())
            .focusable(true)
            .checked(active)
            .fill(if active { palette.accent_surface } else { palette.chrome })
            .hover(palette.hover)
            .child(icon)
            .child(
                text(label.to_owned())
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate()
                    .font(fs_medium(12.5))
                    .color(palette.text),
            )
            .on_press(move |state: &mut AppState| visit(state, target.clone()))
    };
    static PLACES: std::sync::LazyLock<Vec<(&str, PathBuf)>> = std::sync::LazyLock::new(|| {
        [
            ("Home", dirs::home_dir()),
            ("Desktop", dirs::desktop_dir()),
            ("Downloads", dirs::download_dir()),
            ("Documents", dirs::document_dir()),
            ("Pictures", dirs::picture_dir()),
            ("Music", dirs::audio_dir()),
            ("Videos", dirs::video_dir()),
        ]
        .into_iter()
        .filter_map(|(name, path)| Some((name, path?)))
        .collect()
    });
    for (name, path) in PLACES.iter() {
        let icon = match *name {
            "Home" => icons::directory(18.0),
            "Desktop" => icons::pc(17.0, palette.accent_text),
            "Downloads" => icons::download(17.0, palette.accent_text),
            "Documents" => icons::document(17.0, palette.accent_text),
            "Pictures" => icons::camera(17.0, palette.accent_text),
            _ => icons::directory(18.0),
        };
        list = list.child(link(&path.to_string_lossy(), name, icon));
    }
    if !state.drives.is_empty() {
        list = list.child(h_div(palette.border));
    }
    for drive in &state.drives {
        let label = if drive.label.is_empty() {
            "Local Disk"
        } else {
            drive.label.as_str()
        };
        let title = format!("{label} ({})", drive.path.trim_end_matches('\\'));
        list = list.child(link(&drive.path, &title, icons::drive(17.0, palette.text_muted)));
    }
    if !state.settings.favorites.is_empty() {
        list = list.child(h_div(palette.border));
        for path in &state.settings.favorites {
            let name = Path::new(path).file_name().and_then(|name| name.to_str()).unwrap_or(path);
            list = list.child(link(path, name, icons::pin(15.0, palette.text_muted)));
        }
    }
    list
}

fn breadcrumbs(path: &str, remote: bool) -> Vec<(String, String)> {
    if remote {
        let mut parts = vec![("/".into(), "/".into())];
        let mut prefix = String::new();
        for part in path.split('/').filter(|part| !part.is_empty()) {
            prefix.push('/');
            prefix.push_str(part);
            parts.push((part.to_owned(), prefix.clone()));
        }
        return parts;
    }
    let mut parts: Vec<_> = Path::new(path)
        .ancestors()
        .filter(|part| !part.as_os_str().is_empty())
        .map(|part| {
            let target = part.to_string_lossy().into_owned();
            let label = part
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| target.trim_end_matches('\\').to_owned());
            (label, target)
        })
        .collect();
    parts.reverse();
    parts
}

fn address_bar(state: &AppState, palette: Palette, width: f32) -> El {
    let browser = &state.explorer;
    let mut bar = row()
        .grow(1.0)
        .min_w(0.0)
        .h(32.0)
        .px(6.0)
        .center_y()
        .radius(5.0)
        .fill(palette.input_bg)
        .border(1.0, palette.input);
    if browser.editing_address {
        return bar.child(
            text_input(&browser.address, fs(13.0))
                .key("browse-address")
                .label("Folder path")
                .single_line()
                .w_full()
                .color(palette.text)
                .on_edit(|state: &mut AppState| &mut state.explorer.address)
                .on_focus_change(|state: &mut AppState, focused, _| {
                    if focused {
                        return;
                    }
                    state.explorer.editing_address = false;
                    state.explorer.address = TextEdit::new(state.explorer.path().to_owned());
                })
                .on_submit(|state: &mut AppState, tx| {
                    visit(state, state.explorer.address.text.clone());
                    if !state.explorer.editing_address {
                        tx.blur();
                    }
                }),
        );
    }
    let remote = state.machine_tab == MachineTab::Remote;
    let parts = breadcrumbs(browser.path(), remote);
    let available = (width - 60.0).max(50.0);
    let mut remaining = available;
    let mut visible = Vec::new();
    for (index, (name, target)) in parts.into_iter().enumerate().rev() {
        let span = (name.chars().count() as f32 * 8.0 + 32.0).min(190.0);
        if !visible.is_empty() && span > remaining {
            break;
        }
        visible.push((index, name, target, remaining.min(span)));
        remaining -= span;
    }
    bar = bar.child(if remote {
        icons::server(16.0, palette.text_muted)
    } else {
        icons::pc(16.0, palette.text_muted)
    });
    for (index, name, target, span) in visible.into_iter().rev() {
        bar = bar.child(icons::chev_right(12.0, palette.text_faint)).child(
            button(&name, palette, {
                let path = target.clone();
                move |state| visit(state, path.clone())
            })
            .key(format!("browse-crumb-{index}"))
            .max_w(span - 12.0)
            .help(target),
        );
    }
    bar.child(
        row()
            .key("browse-edit-path")
            .h_full()
            .grow(1.0)
            .min_w(18.0)
            .role("button")
            .focusable(true)
            .label("Edit address")
            .help("Edit address (Ctrl+L)")
            .on_press_tx(edit_address),
    )
}

fn navigation(state: &AppState, palette: Palette, width: f32) -> El {
    let browser = &state.explorer;
    let group = browser.tabs();
    let mut tabs = row().center_y().gap(3.0).scroll_x().grow(1.0).min_w(0.0);
    for (index, tab) in group.items.iter().enumerate() {
        let name = tab.path.rsplit(['/', '\\']).find(|part| !part.is_empty()).unwrap_or("/");
        let active = index == group.active;
        let mut item = row()
            .key(format!("browse-tab-{index}"))
            .center_y()
            .radius(5.0)
            .w(178.0)
            .h(30.0)
            .fill(if active { palette.surface } else { palette.chrome })
            .child(
                row()
                    .grow(1.0)
                    .min_w(0.0)
                    .h_full()
                    .px(9.0)
                    .gap(8.0)
                    .center_y()
                    .radius(5.0)
                    .hover(palette.hover)
                    .role("button")
                    .focusable(true)
                    .checked(active)
                    .label(name.to_owned())
                    .help(tab.path.clone())
                    .on_press(move |state: &mut AppState| {
                        if !active {
                            change_tab(state, index);
                        }
                    })
                    .child(icons::directory(17.0))
                    .child(text(name.to_owned()).font(fs(13.0)).color(palette.text).min_w(0.0).truncate()),
            );
        if group.items.len() > 1 {
            item = item.child(
                tool("Close tab", icons::close_x(13.0, palette.text_muted), palette)
                    .on_press(move |state: &mut AppState| close_at(state, index)),
            );
        }
        tabs = tabs.child(item);
    }
    let strip = toolbar(palette).fill(palette.chrome).child(tabs.child(
        tool("New tab (Ctrl+T)", icons::plus(16.0, palette.text), palette).on_press_tx(|state: &mut AppState, tx| {
            let index = state.explorer.tabs().items.len();
            change_tab(state, index);
            tx.scroll_into_view(format!("browse-tab-{index}"));
        }),
    ));
    let current = &group.items[group.active];
    let nav = |label, icon: fn(f32, rune::Color) -> El, enabled: bool, action: fn(&mut AppState)| {
        let control = tool(
            label,
            icon(16.0, if enabled { palette.text } else { palette.text_faint }),
            palette,
        );
        if enabled {
            control.on_press(action)
        } else {
            control.disabled(true).focusable(false)
        }
    };
    let parent = if state.machine_tab == MachineTab::Remote {
        !browser.path().trim_matches('/').is_empty()
    } else {
        Path::new(browser.path()).parent().is_some()
    };
    let filter_width = (width * 0.25).clamp(142.0, 245.0);
    let address = toolbar(palette)
        .h(42.0)
        .child(nav("Back (Alt+Left)", icons::back, !current.back.is_empty(), |state| {
            travel(state, true)
        }))
        .child(nav(
            "Forward (Alt+Right)",
            icons::forward,
            !current.forward.is_empty(),
            |state| travel(state, false),
        ))
        .child(nav("Parent folder (Alt+Up)", icons::up, parent, up))
        .child(nav("Refresh (F5)", icons::refresh, true, |state| load(state, false)))
        .child(address_bar(state, palette, width - filter_width - 190.0))
        .child(
            row()
                .w(filter_width)
                .h(32.0)
                .center_y()
                .gap(6.0)
                .px(8.0)
                .radius(5.0)
                .fill(palette.input_bg)
                .border(1.0, palette.input)
                .child(icons::search(15.0, palette.text_muted))
                .child(
                    text_input(&browser.filter, fs(13.0))
                        .key("browse-filter")
                        .label("Filter this folder")
                        .single_line()
                        .grow(1.0)
                        .min_w(0.0)
                        .color(palette.text)
                        .placeholder("Filter this folder", palette.text_faint)
                        .on_edit(|state: &mut AppState| &mut state.explorer.filter)
                        .on_submit(|_: &mut AppState, tx| tx.blur()),
                ),
        );
    let mut address = address;
    if state.machine_tab == MachineTab::Local {
        let pinned = state.settings.favorites.iter().any(|path| path == browser.path());
        address = address.child(
            tool(
                if pinned { "Unpin folder" } else { "Pin folder" },
                icons::pin(16.0, if pinned { palette.accent_text } else { palette.text_muted }),
                palette,
            )
            .checked(pinned)
            .on_press(|state: &mut AppState| {
                let path = state.explorer.path().to_owned();
                if state.settings.favorites.contains(&path) {
                    state.settings.favorites.retain(|item| item != &path);
                } else if state.explorer.error.is_none() && !state.explorer.loading {
                    state.settings.favorites.push(path);
                }
                state.save_prefs();
            }),
        );
    }
    col().w_full().child(strip).child(address)
}

fn actions(state: &AppState, palette: Palette) -> El {
    let browser = &state.explorer;
    if let Some(kind) = browser.prompt {
        return toolbar(palette)
            .child(field(
                &browser.name,
                "browse-name",
                "Name",
                palette,
                |state| &mut state.explorer.name,
                submit,
            ))
            .child(button(
                if kind == Prompt::Folder { "Create folder" } else { "Rename" },
                palette,
                submit,
            ))
            .child(button("Cancel", palette, |state| state.explorer.prompt = None));
    }
    let mut tools = row().scroll_x().grow(1.0).min_w(0.0).center_y().gap(2.0);
    let ready = browser.error.is_none() && !browser.loading;
    let single = browser.selected.len() == 1;
    let command = |label, icon: fn(f32, rune::Color) -> El, enabled: bool, action: fn(&mut AppState)| {
        let control = tool(
            label,
            icon(16.0, if enabled { palette.text } else { palette.text_faint }),
            palette,
        );
        if enabled {
            control.on_press(action)
        } else {
            control.disabled(true).focusable(false)
        }
    };
    let divider = || el().w(1.0).h(18.0).fill(palette.border);
    if state.machine_tab == MachineTab::Local {
        let selected = ready && !browser.selected.is_empty();
        let writable = ready && !browser.busy;
        let naming = |label, icon: El, kind, enabled: bool| {
            let control = tool(label, icon, palette);
            if !enabled {
                return control.disabled(true).focusable(false);
            }
            control.on_press_tx(move |state: &mut AppState, tx| {
                prompt(state, kind);
                tx.focus_when_shown("browse-name", true);
            })
        };
        let new_folder = naming(
            "New folder (Ctrl+Shift+N)",
            icons::plus(16.0, if writable { palette.text } else { palette.text_faint }),
            Prompt::Folder,
            writable,
        )
        .w(104.0)
        .gap(6.0)
        .child(
            text("New folder")
                .font(fs(13.0))
                .color(if writable { palette.text } else { palette.text_faint }),
        );
        tools = tools
            .child(new_folder)
            .child(divider())
            .child(command("Cut (Ctrl+X)", icons::cut, selected, |state| clipboard(state, true)))
            .child(command("Copy (Ctrl+C)", icons::copy, selected, |state| {
                clipboard(state, false)
            }))
            .child(command(
                "Paste (Ctrl+V)",
                icons::paste,
                writable && browser.clipboard.is_some(),
                paste,
            ))
            .child(naming(
                "Rename (F2)",
                icons::pen(
                    16.0,
                    if single && writable {
                        palette.text
                    } else {
                        palette.text_faint
                    },
                ),
                Prompt::Rename,
                single && writable,
            ))
            .child(command(
                "Move to Recycle Bin (Delete)",
                icons::trash_can,
                selected && writable,
                ask_recycle,
            ))
            .child(divider());
    } else if single && !browser.entry(*browser.selected.first().unwrap()).dir {
        tools = tools.child(button("Download copy", palette, download));
    }
    tools = tools.child(command("Preview (Space)", icons::preview, ready && single, preview).checked(browser.preview.is_some()));
    if ready {
        tools = tools.child(
            button("Analyze", palette, scan)
                .gap(6.0)
                .child(icons::scan(15.0, palette.accent_text))
                .help("Analyze folder in Storage, replacing the previous scan"),
        );
        if state.machine_tab == MachineTab::Local && storage::drives_search_available() {
            tools = tools.child(tool("Search drives", icons::search(16.0, palette.text), palette).on_press(search_drives));
        }
    }
    toolbar(palette).child(tools).child(button(
        if browser.compact { "Details" } else { "Compact" },
        palette,
        |state| state.explorer.compact ^= true,
    ))
}

fn item_row(state: &AppState, index: usize, palette: Palette, height: f32, table_width: f32) -> El {
    let browser = &state.explorer;
    if index >= browser.order.len() {
        return el();
    }
    let item = browser.entry(index);
    let selected = browser.selected.contains(&index);
    let mut line = row()
        .key(format!("browse-item-{index}"))
        .w_full()
        .h(height)
        .px(12.0)
        .gap(8.0)
        .center_y()
        .fill(if selected { palette.accent_surface } else { palette.canvas })
        .hover(palette.hover)
        .on_press_tx(move |state: &mut AppState, tx: &mut Tx| {
            let mods = tx.mods();
            tx.blur();
            state.explorer.select(index, mods.cmd || mods.ctrl, mods.shift);
        })
        .on_double_press(move |state: &mut AppState| activate(state, index))
        .on_secondary_press(move |state: &mut AppState, at: rune::PointerPress, tx: &mut Tx| {
            let browser = &mut state.explorer;
            if index >= browser.order.len() {
                return;
            }
            if !browser.selected.contains(&index) {
                browser.select(index, false, false);
            }
            let paths = browser
                .selected
                .iter()
                .map(|&selected| browser.full(selected))
                .collect::<Vec<_>>()
                .join("\r\n");
            let menu = rune::PopupMenu::new().item(rune::PopupItem::new("copy-path", "Copy path"));
            tx.popup_menu(menu, at, move |_: &mut AppState, picked, tx| {
                if picked == Some("copy-path") {
                    tx.copy(paths.clone());
                }
            });
        })
        .child(if item.dir {
            icons::directory(18.0)
        } else {
            let color = match item.extension().to_ascii_lowercase().as_str() {
                "pdf" => palette.error_fg,
                "txt" | "doc" | "docx" => palette.accent_text,
                _ => palette.text_muted,
            };
            icons::document(16.0, color)
        })
        .child(
            text(item.name.to_string())
                .grow(1.0)
                .min_w(0.0)
                .truncate()
                .font(fs(13.0))
                .color(palette.text),
        );
    let cell = |value: String, width| text(value).w(width).truncate().font(fs(12.5)).color(palette.text_muted);
    if table_width >= 490.0 {
        let modified = item
            .modified
            .and_then(|time| chrono::DateTime::from_timestamp(time, 0))
            .map(|time| time.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_default();
        line = line.child(cell(modified, 152.0));
    }
    if table_width >= 650.0 {
        let kind = if item.dir {
            "File folder".to_owned()
        } else if item.extension().is_empty() {
            "File".to_owned()
        } else {
            format!("{} file", item.extension().to_uppercase())
        };
        line = line.child(cell(kind, 132.0));
    }
    line.child(cell(if item.dir { String::new() } else { format_bytes(item.size) }, 100.0))
}

pub fn view(state: &AppState, palette: Palette, width: f32) -> El {
    let browser = &state.explorer;
    let preview_width = (width * 0.42).clamp(160.0, 280.0);
    let table_width = width - if browser.preview.is_some() { preview_width + 1.0 } else { 0.0 };
    let mut body = col().grow(1.0).min_w(0.0).min_h(0.0).h_full();
    if browser.tabs().items.is_empty() || browser.target.map(|target| target.0) != Some(state.machine_tab) {
        return body;
    }
    body = body
        .child(navigation(state, palette, width))
        .child(actions(state, palette))
        .child(h_div(palette.border));
    let mut head = toolbar(palette).gap(0.0).px(12.0);
    for (sort, title, width) in [
        (Sort::Name, "Name", 0.0),
        (Sort::Modified, "Date modified", 160.0),
        (Sort::Type, "Type", 140.0),
        (Sort::Size, "Size", 108.0),
    ] {
        if (sort == Sort::Modified && table_width < 490.0) || (sort == Sort::Type && table_width < 650.0) {
            continue;
        }
        let arrow = if browser.sort != sort {
            ""
        } else if browser.descending {
            " ↓"
        } else {
            " ↑"
        };
        let label = button(&format!("{title}{arrow}"), palette, move |state| {
            let browser = &mut state.explorer;
            browser.descending = if browser.sort == sort {
                !browser.descending
            } else {
                matches!(sort, Sort::Size | Sort::Modified)
            };
            browser.sort = sort;
            reorder(state);
        });
        head = head.child(if width == 0.0 { label.grow(1.0) } else { label.w(width) });
    }
    let mut table = col()
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .h_full()
        .child(head)
        .child(h_div(palette.border));
    if browser.order.is_empty() {
        let message = browser.error.as_deref().unwrap_or(if browser.loading || browser.sorting {
            "Reading folder…"
        } else if browser.query.is_empty() {
            "This folder is empty."
        } else {
            "No matching items."
        });
        table = table.child(
            el().w_full()
                .padding(18.0)
                .child(text(message.to_owned()).wrap().font(fs(13.0)).color(palette.text_muted)),
        );
    } else {
        let height = if browser.compact { 24.0 } else { 32.0 };
        table = table.child(
            col()
                .key(format!("browse-scroll-{}", browser.revision))
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(
                    col()
                        .key("browse-rows")
                        .growth(rune::GrowthSpec::default())
                        .w_full()
                        .virtual_rows_version(browser.revision)
                        .virtual_rows(
                            browser.order.len(),
                            height,
                            |_: &AppState, index| format!("browse-item-{index}").into(),
                            move |state: &AppState, index| item_row(state, index, palette, height, table_width),
                        ),
                ),
        );
    }
    let mut content = row().w_full().grow(1.0).min_h(0.0).child(table);
    if let Some(value) = &browser.preview {
        content = content.child(super::v_div(palette.border)).child(
            col()
                .w(preview_width)
                .h_full()
                .padding(10.0)
                .gap(8.0)
                .fill(palette.surface)
                .child(
                    row()
                        .w_full()
                        .center_y()
                        .justify_between()
                        .child(text("Preview").font(fs_medium(13.0)).color(palette.text))
                        .child(tool("Close preview", icons::close_x(14.0, palette.text), palette).on_press(preview)),
                )
                .child(
                    col().scroll(ScrollSpec::default()).grow(1.0).min_h(0.0).w_full().child(
                        text(value.clone())
                            .w_full()
                            .wrap_anywhere()
                            .font(fs(12.0))
                            .color(palette.text),
                    ),
                ),
        );
    }
    body.child(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breadcrumb_targets_keep_roots_and_remote_names() {
        assert_eq!(
            breadcrumbs("/var/a\\b/", true),
            [
                ("/".into(), "/".into()),
                ("var".into(), "/var".into()),
                ("a\\b".into(), "/var/a\\b".into())
            ]
        );
        #[cfg(windows)]
        {
            assert_eq!(breadcrumbs(r"C:\Projects\Design", false)[0].1, r"C:\");
            let share = breadcrumbs(r"\\server\share\folder", false);
            assert_eq!(share.len(), 2);
            assert_eq!(Path::new(&share[0].1), Path::new(r"\\server\share\"));
        }
    }

    #[test]
    fn explorer_address_and_selection_follow_windows_controls() {
        let mut state = AppState::default();
        state.active_tab = ViewTab::Explorer;
        demo(&mut state);
        let mut runtime = rune::Runtime::new(state, crate::ui::view, (800.0, 580.0), rune::Env::new(true, 1.0));
        runtime.frame(0.0);
        let (left, top) = runtime.find("browse-edit-path").unwrap();
        runtime.pointer_down(left, top);
        runtime.pointer_up(left, top);
        runtime.frame(0.016);
        assert!(runtime.find("browse-address").is_some());
        runtime.update(|state, tx| {
            assert!(key(
                state,
                &KeyEvent {
                    key: Key::Escape,
                    mods: Default::default()
                },
                tx
            ));
            let browser = &mut state.explorer;
            browser.select(1, false, false);
            browser.select(4, false, true);
            browser.select(2, false, true);
            assert_eq!(browser.selected, BTreeSet::from([1, 2]));
            browser.local.items.insert(0, Tab::default());
            browser.local.active = 1;
            close_at(state, 0);
            assert_eq!(state.explorer.local.active, 0);
            assert_eq!(state.explorer.selected.len(), 2);
        });
        runtime.frame(0.016);
        assert!(runtime.find("browse-edit-path").is_some());
    }

    #[test]
    fn history_branches_and_tabs_are_independent() {
        let mut tab = Tab {
            path: "/".into(),
            ..Default::default()
        };
        tab.visit("/alpha".into());
        let other = tab.clone();
        assert!(tab.travel(true));
        assert!(tab.travel(false));
        assert!(tab.travel(true));
        tab.visit("/beta".into());
        assert!(!tab.travel(false));
        assert_eq!(other.path, "/alpha");
    }

    #[test]
    fn large_folders_mount_only_the_viewport() {
        let mut state = AppState::default();
        state.active_tab = ViewTab::Explorer;
        state.machine_tab = MachineTab::Local;
        let browser = &mut state.explorer;
        browser.target = Some((MachineTab::Local, true));
        browser.local.items.push(Tab {
            path: "sample".into(),
            ..Default::default()
        });
        browser.entries = Arc::new(
            (0..100_000)
                .map(|index| Entry {
                    name: format!("file-{index}.txt").into(),
                    size: index,
                    dir: false,
                    modified: None,
                })
                .collect(),
        );
        browser.order = (0..browser.entries.len()).collect();
        let mut runtime = rune::Runtime::new(state, crate::ui::view, (1120.0, 700.0), rune::Env::new(false, 1.0));
        runtime.frame(0.0);
        assert!(runtime.find("browse-item-0").is_some());
        assert!(runtime.find("browse-item-99999").is_none());
        let started = std::time::Instant::now();
        for index in 0..10 {
            runtime.update(|state, _| state.explorer.select(index, false, false));
            runtime.frame(0.016);
            assert!(runtime.state.explorer.selected.contains(&index));
            assert!(runtime.find("browse-item-99999").is_none());
        }
        eprintln!("100k folder selection layout: {:?} per frame", started.elapsed() / 10);
    }

    #[test]
    fn explorer_renders_and_browses_without_a_scan() {
        let mut state = AppState::default();
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        browse_hit(&mut state, root.to_str().unwrap(), true);
        assert!(state.explorer.error.is_none());
        assert!(!state.local.scanning);
        let mut runtime = rune::Runtime::new(state, crate::ui::view, (1220.0, 760.0), rune::Env::new(true, 1.0));
        runtime.frame(0.0);
        let (left, top) = runtime.find("browse-item-0").expect("first row mounted");
        runtime.pointer_down(left, top);
        runtime.pointer_up(left, top);
        runtime.frame(0.016);
        let state = &mut runtime.state;
        assert!(state.explorer.selected.contains(&0));
        change_tab(state, 1);
        visit(state, root.join("src").to_str().unwrap().into());
        state.explorer.filter.text = "MAIN.RS".into();
        poll(state);
        assert_eq!(state.explorer.order.len(), 1);
        state.explorer.select(0, false, false);
        preview(state);
        assert!(state.explorer.preview.as_ref().is_some_and(|value| value.contains("mod ui")));
        ask_recycle(state);
        assert!(matches!(
            state.storage_ui.confirm.as_ref().map(|confirm| &confirm.action),
            Some(storage::PendingAction::RecycleLive(_))
        ));
        storage::confirm_cancel(state);
        close_tab(state);
        assert_eq!(state.explorer.path(), root.to_str().unwrap());
        assert!(state.explorer.preview.is_none());
        state.machine_tab = MachineTab::Remote;
        poll(state);
        assert!(state.explorer.order.is_empty());
        assert!(state.explorer.error.is_some());
        state.machine_tab = MachineTab::Local;
        poll(state);
        assert_eq!(state.explorer.path(), root.to_str().unwrap());
    }
}
