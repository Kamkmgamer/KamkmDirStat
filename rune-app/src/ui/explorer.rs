use super::state::{AppState, MachineTab, ViewTab};
use super::{drives_state, fs, fs_medium, h_div, icons, server_state, storage_state as storage, tool};
use crate::backend::{
    explorer::{self, Entry, Sort},
    open::{self, OpenAction},
    remote,
    sshc::FileKind,
};
use crate::format::{format_bytes, format_count};
use crate::settings::{ExplorerLayout, ExplorerMacro, ExplorerView};
use crate::theme::Palette;
use rune::{El, Key, KeyEvent, ScrollSpec, TextEdit, Tx, col, el, memo, row, text, text_input};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeSet, HashMap},
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::Arc,
};

mod media;
mod split;
mod rename;
mod watch;
mod transfers;
mod actions;
mod archive;
mod shelf;
mod tools;

pub(crate) use archive::{
    inspect_archive_in_storage, open_archive, open_create_dialog, start_extract, start_verify,
};
pub(crate) use shelf::{assign_label, tag_key, toggle as toggle_shelf};
pub(crate) use tools::{
    open_convert_dialog, open_file_locks, open_sessions_dialog, refresh_file_locks,
};

/// Opens Explorer (initializing the local tab if needed) and runs dual-pane folder compare.
pub(crate) fn run_folder_compare(s: &mut AppState) {
    s.machine_tab = MachineTab::Local;
    s.set_tab(ViewTab::Explorer);
    if s.explorer.target != Some((MachineTab::Local, true)) || s.explorer.local.items.is_empty() {
        s.explorer.target = Some((MachineTab::Local, true));
        if s.explorer.local.items.is_empty() {
            s.explorer.local.items.push(Tab::home(false));
        }
        load(s, true);
    }
    let deep = s.explorer.pane.compare_contents;
    split::run_compare(s, deep);
}

/// Opens the Create Archive modal for the current Explorer selection (for Command Palette).
pub(crate) fn compress_selected(s: &mut AppState) {
    if s.machine_tab != MachineTab::Local {
        return storage::toast(s, "Switch to This PC in Explorer to compress local files.");
    }
    s.set_tab(ViewTab::Explorer);
    if s.explorer.selected.is_empty() {
        return storage::toast(s, "Select one or more files or folders in Explorer to compress.");
    }
    let inputs: Vec<PathBuf> = s
        .explorer
        .selected
        .iter()
        .map(|&i| PathBuf::from(s.explorer.full(i)))
        .collect();
    let dest = PathBuf::from(s.explorer.path());
    archive::open_create_dialog(s, inputs, dest);
}

pub(crate) fn dialog_open(state: &AppState) -> bool {
    archive::dialog_open(state)
        || state.explorer.tools.dialog_open()
        || state.explorer.media.url_dialog_open()
}

pub(crate) fn current_local_dir(state: &AppState) -> Option<PathBuf> {
    let tab = state.explorer.local.items.get(state.explorer.local.active)?;
    let path = tab.path.trim();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

pub(crate) fn current_remote_dir(state: &AppState) -> Option<String> {
    let tab = state.explorer.remote.items.get(state.explorer.remote.active)?;
    let path = tab.path.trim();
    (!path.is_empty()).then(|| path.to_string())
}

pub(crate) fn dialog_view(state: &AppState, palette: Palette) -> Option<El> {
    archive::dialog_view(state, palette).or_else(|| tools::dialog_view(state, palette))
}

pub(super) fn poll_transfers(s: &mut AppState, tx: &mut Tx) -> bool {
    transfers::poll(s, tx) | actions::poll(&mut s.explorer, tx) | archive::poll(s, tx)
}
pub use media::{poll_media, setup};

#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
struct Tab {
    path: String,
    back: Vec<String>,
    forward: Vec<String>,
}

impl Tab {
    fn home(remote: bool) -> Self {
        // An empty remote path is resolved on the SFTP worker, after connecting.
        let path = if remote {
            String::new()
        } else {
            dirs::home_dir()
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        };
        Self { path, ..Self::default() }
    }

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

#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
struct Tabs {
    #[serde(skip)]
    closed: Vec<Tab>,
    items: Vec<Tab>,
    active: usize,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct SavedFolders {
    tabs: Tabs,
    filter: String,
    sort: Sort,
    descending: bool,
}

pub(super) fn restore_folders(s: &mut AppState, saved: SavedFolders) {
    let b = &mut s.explorer;
    if saved.tabs.active >= saved.tabs.items.len() || !saved.tabs.items.iter().all(|t| Path::new(&t.path).is_absolute()) {
        return;
    }
    b.local = saved.tabs;
    b.target = Some((MachineTab::Local, true));
    b.sort = saved.sort;
    b.descending = saved.descending;
    b.filter = TextEdit::new(saved.filter.clone());
    b.query = saved.filter;
    load(s, false);
}

#[derive(Clone, Copy, PartialEq)]
enum Prompt {
    Folder,
    Rename,
}

#[derive(Clone)]
struct RowMeta {
    modified: Box<str>,
    kind: Box<str>,
    size: Box<str>,
}

enum FileDetailsState {
    Loading,
    Ready(crate::backend::inspect::FileDetails),
    Error(String),
}

enum DiffPreviewState {
    Loading { left: String, right: String },
    Ready(crate::backend::inspect::FileDiff),
    Error(String),
}

#[derive(Default)]
pub struct Explorer {
    transfers: transfers::Transfers,
    pane: split::Pane,
    watch: watch::Watch,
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
    row_meta: RefCell<((u64, u64), HashMap<usize, RowMeta>)>,
    tags_revision: u64,
    folder_tags_cache: RefCell<Option<((u64, u64, usize), Arc<HashMap<String, String>>)>>,
    order: Vec<usize>,
    selected: BTreeSet<usize>,
    cursor: Option<usize>,
    anchor: Option<usize>,
    skipped: usize,
    loading: bool,
    sorting: bool,
    error: Option<String>,
    preview: Option<String>,
    preview_file: Option<PathBuf>,
    preview_details: Option<FileDetailsState>,
    preview_verify: TextEdit,
    preview_diff: Option<DiffPreviewState>,
    diff_seq: u64,
    preview_seq: u64,
    preview_rev: u64,
    cancel_size: Option<Arc<std::sync::atomic::AtomicBool>>,
    clipboard: Option<(Vec<PathBuf>, bool)>,
    prompt: Option<Prompt>,
    prompt_error: Option<String>,
    name: TextEdit,
    busy: bool,
    job_action: Option<actions::Action>,
    feedback: Option<actions::Feedback>,
    columns: Cell<usize>,
    table_width: Cell<f32>,
    scroll: std::rc::Rc<Cell<rune::ScrollPos>>,
    wheel_steps: f32,
    media: media::Media,
    archive: archive::ArchiveState,
    shelf: shelf::Shelf,
    tools: tools::ToolsState,
}

impl Explorer {
    pub(crate) fn live_key(&self) -> (u64, u64, u64, usize, bool, bool, bool) {
        (
            self.revision.wrapping_add(self.media.revision),
            self.generation,
            self.preview_rev,
            self.entries.len(),
            self.loading,
            self.sorting,
            self.busy,
        )
    }

    pub(super) fn saved_folders(&self) -> SavedFolders {
        SavedFolders {
            tabs: self.local.clone(),
            filter: if matches!(self.target, Some((MachineTab::Local, _))) {
                self.filter.text.clone()
            } else {
                String::new()
            },
            sort: self.sort,
            descending: self.descending,
        }
    }

    pub(crate) fn shutdown(&mut self) {
        transfers::shutdown(self);
        self.archive.shutdown();
        self.watch = Default::default();
        self.media.close();
    }

    pub(super) fn reload_blocked(&self) -> bool {
        self.busy || transfers::busy(self)
            || self.archive.busy()
            || self.archive.dialog_open()
            || self.tools.busy()
            || self.tools.dialog_open()
            || self.loading
            || self.sorting
            || self.pane.loading
            || self.prompt.is_some()
            || self.editing_address
            || self.media.showing()
            || self.media.url_dialog_open()
            || self.cancel_size.is_some()
            || self.clipboard.as_ref().is_some_and(|(_, moving)| *moving)
    }

    pub(crate) fn close_media(&mut self) {
        self.media.close();
    }

    pub(crate) fn media_showing(&self) -> bool {
        self.media.showing()
    }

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

    fn preview_showing(&self) -> bool {
        self.preview.is_some() || self.preview_diff.is_some()
    }

    fn close_preview(&mut self) {
        if let Some(cancel) = self.cancel_size.take() {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.preview = None;
        self.preview_file = None;
        self.preview_details = None;
        self.preview_verify = TextEdit::default();
        self.preview_diff = None;
        self.media.close();
        self.preview_seq += 1;
        self.preview_rev = self.preview_rev.wrapping_add(1);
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

    fn row_meta(&self, entry_index: usize) -> RowMeta {
        let key = (self.generation, self.revision);
        let mut cache = self.row_meta.borrow_mut();
        if cache.0 != key {
            cache.0 = key;
            cache.1.clear();
        }
        if let Some(meta) = cache.1.get(&entry_index) {
            return meta.clone();
        }
        let item = &self.entries[entry_index];
        let modified: Box<str> = item
            .modified
            .and_then(|time| chrono::DateTime::from_timestamp(time, 0))
            .map(|time| time.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_default()
            .into();
        let kind: Box<str> = if item.dir {
            "File folder".into()
        } else if item.extension().is_empty() {
            "File".into()
        } else {
            format!("{} file", item.extension().to_uppercase()).into()
        };
        let size: Box<str> = if item.dir {
            "".into()
        } else {
            format_bytes(item.size).into()
        };
        let meta = RowMeta { modified, kind, size };
        cache.1.insert(entry_index, meta.clone());
        meta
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

fn normalize_local_path(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    #[cfg(windows)]
    let normalized = raw
        .strip_prefix(r"\\?\")
        .unwrap_or(&raw)
        .to_lowercase();
    #[cfg(target_os = "macos")]
    let normalized = raw.to_lowercase();
    #[cfg(not(any(windows, target_os = "macos")))]
    let normalized = raw.into_owned();
    PathBuf::from(normalized)
}

/// Remove stale local navigation targets without disturbing other tabs or SSH.
pub(super) fn drives_removed(state: &mut AppState, roots: &[PathBuf]) {
    let normalized_roots: Vec<PathBuf> = roots.iter().map(|r| normalize_local_path(r)).collect();
    let removed = |path: &Path| {
        let p = normalize_local_path(path);
        normalized_roots.iter().any(|root| p.starts_with(root))
    };
    if matches!(state.storage_ui.confirm.as_ref().map(|c| &c.action),
        Some(storage::PendingAction::RecycleLive(paths)) if paths.iter().any(|p| removed(Path::new(p))))
    {
        state.storage_ui.confirm = None;
    }
    if state.explorer.pane.path.as_deref().is_some_and(removed) {
        split::close(state);
    }
    archive::drives_removed(state, &removed);
    shelf::drives_removed(state, &removed);
    let b = &mut state.explorer;
    b.local.closed.retain_mut(|t| {
        if removed(Path::new(&t.path)) {
            return false;
        }
        t.back.retain(|path| !removed(Path::new(path)));
        t.forward.retain(|path| !removed(Path::new(path)));
        true
    });
    let mut active_removed = false;
    for (index, tab) in b.local.items.iter_mut().enumerate() {
        tab.back.retain(|path| !removed(Path::new(path)));
        tab.forward.retain(|path| !removed(Path::new(path)));
        if removed(Path::new(&tab.path)) {
            tab.path = Tab::home(false).path;
            active_removed |= index == b.local.active;
        }
    }
    if b.clipboard.as_ref().is_some_and(|(paths, _)| paths.iter().any(|path| removed(path))) {
        b.clipboard = None;
    }
    transfers::drives_removed(b, &removed);
    if active_removed && matches!(b.target, Some((MachineTab::Local, _))) {
        if state.machine_tab == MachineTab::Local {
            load(state, true);
            storage::toast(state, "Drive disconnected. Opened Home.");
        } else {
            b.target = None;
            b.generation += 1;
            b.clear_selection();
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
    watch::poll(state);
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
            tabs.items.push(Tab::home(remote));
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
    split::clear_compare(state);
    let browser = &mut state.explorer;
    let path = browser.path().to_owned();
    browser.archive.close_session();
    browser.clear_selection();
    browser.media.clear_thumbnails();
    browser.watch = Default::default();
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
        if state.machine_tab == MachineTab::Local && state.settings.remember_folder_views {
            state.settings.explorer_view = state.settings.folder_views.get(&path).copied().unwrap_or_default();
        }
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
                let stamp = watch::modified(Path::new(&path));
                return explorer::list(Path::new(&path))
                    .map(|(entries, skipped)| (path, entries, skipped, stamp))
                    .map_err(|error| error.to_string());
            }
            let session = machine.and_then(|machine| machine.session()).ok_or("SSH session closed")?;
            let sftp = session.sftp()?;
            let path = if path.is_empty() {
                sftp.home_dir().unwrap_or_else(|| "/".into())
            } else {
                path
            };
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
            Ok((path, entries, skipped, None))
        },
        move |state, result| {
            let browser = &mut state.explorer;
            if browser.generation != generation {
                return;
            }
            browser.loading = false;
            match result {
                Err(error) => browser.error = Some(error),
                Ok((path, entries, skipped, stamp)) => {
                    browser.watch.stamp = stamp;
                    if browser.path().is_empty() {
                        browser.tab_mut().path = path.clone();
                        browser.address = TextEdit::new(path);
                    }
                    browser.entries = Arc::new(entries);
                    browser.skipped = skipped;
                    reorder(state);
                }
            }
        },
    );
}

fn reorder(state: &mut AppState) {
    let local = state.machine_tab == MachineTab::Local;
    if state.explorer.loading || state.explorer.sorting {
        return;
    }
    let (tag_filter, text_query) = if local {
        shelf::parse_tag_filter(&state.explorer.query, &state.settings.storage_tools.tag_colors)
    } else {
        (None, state.explorer.query.clone())
    };
    let tag_allowed: Option<std::collections::HashSet<usize>> = tag_filter.map(|want| {
        let ftags = cached_folder_tags(state);
        let entries = &state.explorer.entries;
        (0..entries.len())
            .filter(|&i| match shelf::lookup_folder_tag(&ftags, entries[i].name.as_ref()) {
                Some(t) => want == "any" || want == "*" || t.eq_ignore_ascii_case(&want),
                None => false,
            })
            .collect()
    });
    let browser = &mut state.explorer;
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
        move || {
            let mut order = explorer::visible(&entries, &text_query, sort, descending);
            if let Some(allowed) = tag_allowed {
                order.retain(|idx| allowed.contains(idx));
            }
            (order, query)
        },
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

/// Use the active folder tab's own history before leaving Explorer.
pub(super) fn side_button(state: &mut AppState, back: bool) -> bool {
    if archive::active(state) {
        return archive::side_button(state, back);
    }
    let b = &mut state.explorer;
    if b.media.showing() {
        media::step(state, !back);
        return true;
    }
    if b.prompt.is_some() || b.editing_address {
        if back {
            b.prompt = None;
            b.editing_address = false;
            b.address = TextEdit::new(b.path());
        }
        return true;
    }
    if b.target.map(|target| target.0) != Some(state.machine_tab) || b.tabs().items.is_empty() {
        return false;
    }
    if b.tab_mut().travel(back) {
        load(state, true);
        return true;
    }
    false
}

fn change_tab(state: &mut AppState, index: usize) {
    let tabs = state.explorer.tabs_mut();
    if index == tabs.items.len() {
        tabs.items.push(Tab::home(state.machine_tab == MachineTab::Remote));
    } else if index > tabs.items.len() {
        return;
    }
    tabs.active = index;
    load(state, true);
}

fn open_in_tab(state: &mut AppState, path: String, tx: &mut Tx) {
    let tabs = state.explorer.tabs_mut();
    let index = tabs.items.len();
    tabs.items.push(Tab {
        path,
        ..Default::default()
    });
    change_tab(state, index);
    tx.scroll_into_view(format!("browse-tab-{index}"));
}

fn geometry(view: ExplorerView, width: f32) -> (f32, usize) {
    let scale = view.zoom as f32 / 100.0;
    match view.layout {
        ExplorerLayout::List => ((34.0 * scale).round(), 1),
        ExplorerLayout::Grid => {
            let columns = ((width - 16.0) / (124.0 * scale)).floor().max(1.0) as usize;
            ((112.0 * scale).round(), columns)
        }
    }
}

fn set_view(state: &mut AppState, view: ExplorerView, pointer: Option<(f32, f32)>, tx: &mut Tx) {
    let old = state.settings.explorer_view;
    if old == view {
        return;
    }
    let b = &state.explorer;
    let width = b.table_width.get();
    if !b.order.is_empty() && width > 0.0 {
        // Keep the item under the pointer (or the first visible row for keyboard
        // zoom) in view as both row height and the number of grid columns change.
        let (h, cols) = geometry(old, width);
        let (new_h, new_cols) = geometry(view, width);
        let (x, y) = pointer.unwrap_or((0.0, 0.0));
        let row = (b.scroll.get().offset[1] + y) / h;
        let col = (x * cols as f32 / (width - 16.0).max(1.0)) as usize;
        let index = (row.floor() as usize * cols + col.min(cols - 1)).min(b.order.len() - 1);
        let offset = ((index / new_cols) as f32 + row.fract()) * new_h - y;
        tx.scroll_to_y(format!("browse-scroll-{}", b.revision), offset.max(0.0));
    }
    state.settings.explorer_view = view;
    if state.machine_tab == MachineTab::Local && state.settings.remember_folder_views {
        let views = &mut state.settings.folder_views;
        if !b.path().is_empty() && b.path().len() <= 1024 {
            if views.len() >= 128 && !views.contains_key(b.path()) {
                views.pop_first();
            }
            views.insert(b.path().to_owned(), view);
        }
    }
    state.save_prefs();
    tx.instant();
}

fn zoom_wheel(state: &mut AppState, event: rune::WheelEvent, tx: &mut Tx) -> bool {
    if !(event.mods.ctrl || event.mods.cmd) || event.mods.alt || event.touch {
        state.explorer.wheel_steps = 0.0;
        return false;
    }
    if event.momentum || event.dy == 0.0 {
        return true;
    }
    // A mouse notch is independent of the system's lines-per-scroll setting.
    // Accumulate smaller trackpad deltas instead of jumping a size every pixel.
    let delta = event.ticks.unwrap_or_else(|| {
        if event.precise { event.dy / 48.0 } else { event.dy.signum() }
    });
    let steps = &mut state.explorer.wheel_steps;
    if *steps * delta < 0.0 || event.phase == rune::GesturePhase::Began {
        *steps = 0.0;
    }
    *steps += delta;
    let count = steps.trunc() as i32;
    *steps -= count as f32;
    if count != 0 {
        set_view(state, state.settings.explorer_view.step(count), Some((event.x, event.y)), tx);
    }
    true
}

pub fn set_thumbnails(state: &mut AppState, on: bool) {
    state.settings.thumbnails = on;
    state.explorer.media.clear_thumbnails();
    state.explorer.revision += 1;
}

pub fn can_save_macro(state: &AppState) -> bool {
    let b = &state.explorer;
    state.active_tab == ViewTab::Explorer
        && state.machine_tab == MachineTab::Local
        && b.target == Some((MachineTab::Local, true))
        && !b.loading
        && b.error.is_none()
        && Path::new(b.path()).is_absolute()
}

pub fn save_macro(state: &mut AppState, slot: u8) {
    if !can_save_macro(state) {
        return storage::toast_error(state, "Open a local folder to save an Explorer macro.");
    }
    let b = &state.explorer;
    let action = ExplorerMacro {
        path: b.path().into(),
        filter: b.filter.text.clone(),
        sort: b.sort,
        descending: b.descending,
        view: state.settings.explorer_view,
    };
    state.settings.explorer_macros.insert(slot, action);
    state.save_prefs();
    storage::toast(state, format!("Saved Explorer macro to Ctrl+F{slot}."));
}

pub fn run_macro(state: &mut AppState, slot: u8) {
    let Some(action) = state.settings.explorer_macros.get(&slot).cloned() else {
        return storage::toast(state, format!("Use Ctrl+Shift+F{slot} to save this view first."));
    };
    if !Path::new(&action.path).is_absolute() || action.path.contains('\0') {
        return storage::toast_error(state, "Invalid macro folder.");
    }
    state.settings.explorer_view = action.view;
    state.machine_tab = MachineTab::Local;
    state.set_tab(ViewTab::Explorer);
    let b = &mut state.explorer;
    b.target = Some((MachineTab::Local, true));
    if b.local.items.is_empty() {
        b.local.items.push(Tab::home(false));
    }
    b.tab_mut().visit(action.path);
    b.filter = TextEdit::new(action.filter.clone());
    b.query = action.filter;
    b.sort = action.sort;
    b.descending = action.descending;
    load(state, false);
    state.save_prefs();
}

fn close_tab(state: &mut AppState) {
    close_at(state, state.explorer.tabs().active);
}

fn close_at(state: &mut AppState, index: usize) {
    let tabs = state.explorer.tabs_mut();
    if tabs.items.len() <= 1 || index >= tabs.items.len() {
        return;
    }
    tabs.closed.push(tabs.items.remove(index));
    if tabs.closed.len() > 20 {
        tabs.closed.remove(0);
    }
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
    if crate::backend::archive::is_archive_path(Path::new(&path)) {
        archive::open_archive(state, PathBuf::from(path));
        return;
    }
    if media::open(state, index) {
        return;
    }
    #[cfg(windows)]
    if open::file_ext(&path) == "lnk" {
        let generation = state.explorer.generation;
        let link = path.clone();
        return storage::bg(
            state,
            "explorer-shortcut",
            move || open::shortcut_folder(&link),
            move |state, target| {
                if state.explorer.generation != generation
                    || state.machine_tab != MachineTab::Local
                    || state.active_tab != ViewTab::Explorer
                {
                    return;
                }
                if let Some(folder) = target {
                    visit(state, folder);
                } else {
                    shell_open(state, path, OpenAction::Open);
                }
            },
        );
    }
    shell_open(state, path, OpenAction::Open);
}

fn shell_open(state: &mut AppState, path: String, action: OpenAction) {
    storage::bg(
        state,
        "explorer-open",
        move || open::open_local(&path, action, false),
        move |state, result| storage::after_open(state, action, result),
    );
}

fn preview(state: &mut AppState) {
    let browser = &mut state.explorer;
    let showing = browser.preview_showing();
    browser.close_preview();
    if showing {
        return;
    }
    if state.machine_tab == MachineTab::Local && browser.selected.len() == 2 {
        let mut iter = browser.selected.iter().copied();
        let (i0, i1) = (iter.next().unwrap(), iter.next().unwrap());
        if !browser.entry(i0).dir && !browser.entry(i1).dir {
            let left = PathBuf::from(browser.full(i0));
            let right = PathBuf::from(browser.full(i1));
            start_diff_preview(state, left, right);
            return;
        }
    }
    let Some(&index) = browser.selected.first() else { return };
    let path = browser.full(index);
    if state.machine_tab == MachineTab::Remote {
        browser.preview = Some(path);
        browser.preview_rev = browser.preview_rev.wrapping_add(1);
        return;
    }
    if media::supports(browser.entry(index)) {
        media::open(state, index);
        return;
    }
    let seq = browser.preview_seq;
    if browser.entry(index).dir {
        browser.preview = Some(format!("Measuring {path}…"));
        browser.preview_rev = browser.preview_rev.wrapping_add(1);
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
                    state.explorer.preview_rev = state.explorer.preview_rev.wrapping_add(1);
                }
            },
        );
    }
    let file_size = browser.entry(index).size;
    let file_path = PathBuf::from(&path);
    browser.preview = Some("Reading preview…".into());
    browser.preview_rev = browser.preview_rev.wrapping_add(1);
    browser.preview_file = Some(file_path.clone());
    storage::bg(
        state,
        "explorer-preview",
        move || explorer::preview(Path::new(&path)),
        move |state, result| {
            if state.explorer.preview_seq == seq {
                state.explorer.preview = Some(result.unwrap_or_else(|error| error.to_string()));
                state.explorer.preview_rev = state.explorer.preview_rev.wrapping_add(1);
            }
        },
    );
    if file_size <= 16 * 1024 * 1024 {
        compute_preview_details(state, file_path, seq);
    }
}

fn compute_preview_details(state: &mut AppState, path: PathBuf, seq: u64) {
    state.explorer.preview_details = Some(FileDetailsState::Loading);
    storage::bg(
        state,
        "explorer-checksums",
        move || crate::backend::inspect::checksum_and_details(&path),
        move |state, result| {
            if state.explorer.preview_seq != seq {
                return;
            }
            state.explorer.preview_details = Some(match result {
                Ok(details) => FileDetailsState::Ready(details),
                Err(err) => FileDetailsState::Error(err),
            });
        },
    );
}

fn start_diff_preview(state: &mut AppState, left: PathBuf, right: PathBuf) {
    let left_name = left
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| left.display().to_string());
    let right_name = right
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| right.display().to_string());
    let seq = state.explorer.preview_seq;
    state.explorer.preview_diff = Some(DiffPreviewState::Loading {
        left: left_name,
        right: right_name,
    });
    storage::bg(
        state,
        "explorer-diff",
        move || crate::backend::inspect::diff_files(&left, &right),
        move |state, result| {
            if state.explorer.preview_seq != seq {
                return;
            }
            state.explorer.preview_diff = Some(match result {
                Ok(diff) => {
                    state.explorer.diff_seq = state.explorer.diff_seq.wrapping_add(1);
                    DiffPreviewState::Ready(diff)
                }
                Err(err) => DiffPreviewState::Error(err),
            });
        },
    );
}

fn job(state: &mut AppState, action: Option<actions::Action>, work: impl FnOnce() -> Result<String, String> + Send + 'static) {
    if state.explorer.busy {
        return storage::toast_error(state, "Wait for the current operation to finish.");
    }
    state.explorer.busy = true;
    state.explorer.job_action = action;
    storage::bg(state, "explorer-job", work, move |state, result| {
        state.explorer.busy = false;
        state.explorer.job_action = None;
        if state.machine_tab == MachineTab::Local && state.explorer.target == Some((MachineTab::Local, true)) {
            load(state, false);
        }
        if let Some(action) = action {
            actions::result(state, action, &result);
        }
        match result {
            Ok(message) => storage::toast(state, message),
            Err(error) => storage::toast_error(state, error),
        }
    });
}

fn native_clipboard(state: &AppState) -> bool {
    cfg!(all(windows, not(test))) && state.handle.is_some() && !rune::is_headless()
}

fn clipboard(state: &mut AppState, moving: bool) {
    let browser = &state.explorer;
    if browser.selected.is_empty() {
        return;
    }
    let paths: Vec<_> = browser.selected.iter().map(|&index| PathBuf::from(browser.full(index))).collect();
    let count = paths.len();
    let action = if moving { actions::Action::Cut } else { actions::Action::Copy };
    if native_clipboard(state) {
        if let Err(error) = crate::backend::desktop::put_files(&paths, moving) {
            actions::result(state, action, &Err(error.clone()));
            return storage::toast_error(state, error);
        }
        state.explorer.clipboard = None;
        storage::toast(state, format!("{count} item(s) ready to paste."));
    } else {
        state.explorer.clipboard = Some((paths, moving));
    }
    actions::result(state, action, &Ok(format!("{count} item(s) ready to paste.")));
}

fn paste(state: &mut AppState) {
    paste_to(state, PathBuf::from(state.explorer.path()));
}

/// Attempts to paste files from the clipboard into the current Explorer folder.
/// Returns `false` if the clipboard holds no files so global paste handlers (e.g. URL playback) can inspect text.
fn try_paste_files(state: &mut AppState) -> bool {
    let browser = &state.explorer;
    if browser.busy || browser.error.is_some() || browser.loading {
        return true;
    }
    let files = if native_clipboard(state) {
        match crate::backend::desktop::get_files() {
            Ok(files) => files,
            Err(error) => {
                actions::result(state, actions::Action::Paste, &Err(error.clone()));
                storage::toast_error(state, error);
                return true;
            }
        }
    } else {
        browser.clipboard.clone()
    };
    let Some((paths, moving)) = files.filter(|(paths, _)| !paths.is_empty()) else {
        return false;
    };
    let destination = PathBuf::from(state.explorer.path());
    if moving {
        state.explorer.clipboard = None;
        if native_clipboard(state) {
            let _ = crate::backend::desktop::clear_files();
        }
    }
    transfers::enqueue(state, paths, destination, moving, Some(actions::Action::Paste));
    true
}

fn paste_to(state: &mut AppState, destination: PathBuf) {
    let browser = &state.explorer;
    if browser.busy || browser.error.is_some() || browser.loading {
        return;
    }
    let files = if native_clipboard(state) {
        match crate::backend::desktop::get_files() {
            Ok(files) => files,
            Err(error) => {
                actions::result(state, actions::Action::Paste, &Err(error.clone()));
                return storage::toast_error(state, error);
            }
        }
    } else {
        browser.clipboard.clone()
    };
    let Some((paths, moving)) = files.filter(|(paths, _)| !paths.is_empty()) else {
        actions::notice(state, actions::Action::Paste, "Clipboard empty", "No files on the clipboard.");
        return;
    };
    if moving {
        state.explorer.clipboard = None;
        if native_clipboard(state) {
            let _ = crate::backend::desktop::clear_files();
        }
    }
    transfers::enqueue(state, paths, destination, moving, Some(actions::Action::Paste));
}

fn prompt(state: &mut AppState, kind: Prompt) {
    let browser = &mut state.explorer;
    if browser.busy || transfers::busy(browser) || browser.loading || browser.error.is_some() {
        return;
    }
    browser.name = TextEdit::default();
    browser.prompt_error = None;
    if kind == Prompt::Rename {
        let Some(&first) = browser.selected.first() else { return };
        browser.name = TextEdit::new(if browser.selected.len() > 1 {
            "{name}-{n}".to_string()
        } else { browser.entry(first).name.to_string() });
    }
    browser.prompt = Some(kind);
}

fn submit(state: &mut AppState) {
    let browser = &mut state.explorer;
    let Some(kind) = browser.prompt else { return };
    if transfers::busy(browser) || browser.busy { return; }
    if kind == Prompt::Rename {
        return rename::submit(state);
    }
    let target = match explorer::child(Path::new(browser.path()), &browser.name.text) {
        Ok(target) => target,
        Err(error) => {
            browser.prompt_error = Some(error.to_string());
            return;
        }
    };
    browser.prompt = None;
    job(state, Some(actions::Action::NewFolder), move || {
        std::fs::create_dir(target)
            .map(|_| "Folder created.".into())
            .map_err(|error| error.to_string())
    });
}

fn ask_recycle(state: &mut AppState) {
    let browser = &state.explorer;
    if browser.selected.is_empty() || browser.busy || transfers::busy(browser) {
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
    job(state, Some(actions::Action::Delete), move || {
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
    job(state, None, move || {
        let session = machine.session().ok_or("SSH session closed")?;
        let local = remote::download_remote(&session, &path, &Default::default(), &Default::default(), &Default::default())?;
        open::reveal(local.to_str().ok_or("Invalid local path")?)?;
        Ok(format!("Temporary copy: {}", local.display()))
    });
}

fn scan(state: &mut AppState) {
    let path = state.explorer.path().to_owned();
    scan_path(state, path);
}

fn scan_path(state: &mut AppState, path: String) {
    if state.machine_tab == MachineTab::Remote {
        if state.server.scan_active {
            return state.set_tab(ViewTab::Storage);
        }
        state.server.scan_opts.path = path.clone();
        state.ssh_path_edit = TextEdit::new(path);
        server_state::scan(state);
        if !state.server.scan_active {
            let message = state.server.status.text.clone();
            actions::result(state, actions::Action::Analyze, &Err(message));
        }
    } else {
        if state.local.scanning {
            return state.set_tab(ViewTab::Storage);
        }
        state.local_folder_edit = TextEdit::default();
        state.local_folder_edit.text = path;
        storage::start_local_scan(state);
        if let Some(error) = state.local.scan_error.clone() {
            actions::result(state, actions::Action::Analyze, &Err(error));
        }
    }
}

fn search_drives(state: &mut AppState) {
    let searching = actions::searching_drives(state);
    state.set_tab(ViewTab::Storage);
    if searching {
        return;
    }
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
    let address = &mut state.explorer.address;
    address.set_selection(0, address.text.len());
    tx.focus_when_shown("browse-address", true);
}

pub fn key(state: &mut AppState, event: &KeyEvent, tx: &mut Tx) -> bool {
    if dialog_open(state) {
        return false;
    }
    if state.explorer.media.showing() {
        // Never run hidden listing actions (e.g. Delete) behind the player.
        return media::window_key(state, event, tx);
    }
    if archive::active(state) {
        return archive::key(state, event, tx);
    }
    let browser = &mut state.explorer;
    if browser.tabs().items.is_empty() || browser.target.map(|target| target.0) != Some(state.machine_tab) {
        return false;
    }
    let local = state.machine_tab == MachineTab::Local;
    let typing = tx.text_focused();
    match &event.key {
        Key::Function(slot @ 1..=4)
            if (!typing || tx.focused() == Some("browse-filter"))
                && (event.mods.ctrl || event.mods.cmd)
                && !event.mods.alt =>
        {
            if event.mods.shift {
                save_macro(state, *slot);
            } else {
                run_macro(state, *slot);
            }
        }
        _ if !typing && event.mods.shift && event.is_command('c') => copy_paths(browser, tx),
        Key::Command(c @ ('+' | '=' | '-' | '_' | '0')) if !typing && !event.mods.alt => {
            let view = state.settings.explorer_view;
            let next = match c {
                '+' | '=' => view.step(1),
                '-' | '_' => view.step(-1),
                _ => ExplorerView::default(),
            };
            set_view(state, next, None, tx);
        }
        Key::Command(digit @ ('1' | '2')) if !typing && event.mods.shift && !event.mods.alt => {
            let layout = if *digit == '1' { ExplorerLayout::List } else { ExplorerLayout::Grid };
            set_view(state, state.settings.explorer_view.switch_to(layout), None, tx);
        }
        Key::Enter if !typing && (event.mods.ctrl || event.mods.cmd) && browser.selected.len() == 1 => {
            let index = *browser.selected.first().unwrap();
            if browser.entry(index).dir {
                let path = browser.full(index);
                open_in_tab(state, path, tx);
            }
        }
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
        _ if event.mods.shift && event.is_command('t') => {
            let tabs = browser.tabs_mut();
            if let Some(tab) = tabs.closed.pop() {
                tabs.active = tabs.items.len();
                tabs.items.push(tab);
                tx.scroll_into_view(format!("browse-tab-{}", tabs.active));
                load(state, true);
            }
        }
        _ if event.is_command('t') => {
            let index = browser.tabs().items.len();
            change_tab(state, index);
            tx.scroll_into_view(format!("browse-tab-{index}"));
        }
        _ if event.is_command('w') => close_tab(state),
        Key::Function(6) if local && !typing => split::toggle(state),
        Key::Function(2) if local && event.mods.shift && !typing && !event.mods.ctrl && !event.mods.cmd && !event.mods.alt => {
            let deep = state.explorer.pane.compare_contents;
            split::run_compare(state, deep);
        }
        _ if local && !typing && event.mods.shift && event.is_command('s') => shelf::toggle(state),
        Key::Function(5) => {
            load(state, false);
            if local && let Some(path) = state.explorer.pane.path.clone() { split::open(state, path); }
        }
        _ if event.is_command('r') => load(state, false),
        Key::Left | Key::Right if event.mods.alt => travel(state, event.key == Key::Left),
        Key::Up if event.mods.alt => up(state),
        _ if typing => return false,
        _ if event.is_command('a') => {
            browser.clear_selection();
            browser.selected.extend(0..browser.order.len());
        }
        _ if event.is_command('c') && local => clipboard(state, false),
        _ if event.is_command('x') && local => clipboard(state, true),
        _ if event.is_command('v') && local => {
            if !try_paste_files(state) {
                return false;
            }
        }
        _ if local && (event.is_command('y') || event.mods.shift && event.is_command('z')) => transfers::redo(state),
        _ if local && event.is_command('z') => transfers::undo(state),
        _ if event.mods.cmd || event.mods.alt || event.mods.ctrl || event.mods.logo => return false,
        Key::Function(2) if local && !event.mods.shift => {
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
        Key::Down | Key::Up | Key::Left | Key::Right | Key::Home | Key::End if !browser.order.is_empty() => {
            let last = browser.order.len() - 1;
            let columns = browser.columns.get().max(1);
            let index = match event.key {
                Key::Home => 0,
                Key::End => last,
                Key::Left => browser.cursor.unwrap_or(0).saturating_sub(1),
                Key::Right => browser.cursor.map_or(0, |index| (index + 1).min(last)),
                Key::Up => browser.cursor.unwrap_or(0).saturating_sub(columns),
                _ => browser.cursor.map_or(0, |index| (index + columns).min(last)),
            };
            browser.select(index, false, event.mods.shift);
            tx.scroll_into_view(format!("browse-line-{}", index / columns));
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
    if let Some(line) = archive::footer(state) {
        return line;
    }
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
                .on_submit(move |state: &mut AppState, _| submit(state)),
        )
}

fn toolbar(palette: Palette) -> El {
    row().w_full().h(36.0).px(8.0).gap(3.0).center_y().fill(palette.surface)
}

pub(super) fn places(state: &AppState, palette: Palette) -> El {
    let mut version = std::collections::hash_map::DefaultHasher::new();
    state.explorer.path().hash(&mut version);
    palette.cache_key().hash(&mut version);
    state.drives.len().hash(&mut version);
    for drive in &state.drives {
        drive.path.hash(&mut version);
        drive.label.hash(&mut version);
        (drive.kind == crate::backend::drives::DriveKind::Removable).hash(&mut version);
    }
    state.settings.favorites.hash(&mut version);
    memo("browse-places", version.finish(), || places_inner(state, palette))
}

fn places_inner(state: &AppState, palette: Palette) -> El {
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
            if drive.kind == crate::backend::drives::DriveKind::Removable { "Removable Drive" } else { "Local Disk" }
        } else {
            drive.label.as_str()
        };
        let title = format!("{label} ({})", drive.path.trim_end_matches('\\'));
        let place = link(&drive.path, &title, icons::drive(17.0, palette.text_muted));
        if cfg!(windows) && drive.kind == crate::backend::drives::DriveKind::Removable {
            let root = PathBuf::from(&drive.path);
            let eject = tool("Safely eject drive", icons::up(15.0, palette.text_muted), palette)
                .on_press(move |s: &mut AppState| {
                    if cfg!(test) || rune::is_headless() { return; }
                    let root = root.clone();
                    storage::bg(s, "eject-drive", move || crate::backend::desktop::eject(&root), |s, result| {
                        match result {
                            Ok(()) => { storage::toast(s, "Drive ejected."); s.refresh_drives(); }
                            Err(e) => storage::toast_error(s, e),
                        }
                    });
                });
            list = list.child(row().w_full().center_y().child(el().grow(1.0).min_w(0.0).child(place)).child(eject));
        } else {
            list = list.child(place);
        }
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
                    let raw = state.explorer.address.text.clone();
                    if state.machine_tab == MachineTab::Local {
                        if let Some(expanded) = tools::expand_address_shortcuts(&raw) {
                            visit(state, expanded);
                        } else if !tools::try_run_address_command(state, &raw) {
                            visit(state, raw);
                        }
                    } else {
                        visit(state, raw);
                    }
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

// Desktop drops always copy. Keep the destination tied to the rendered folder.
fn drop_target(control: El, destination: PathBuf) -> El {
    control.on_drop_files(move |s: &mut AppState, files, _| {
        if s.active_tab == ViewTab::Explorer && s.machine_tab == MachineTab::Local
            && !s.explorer.media.showing() && !s.explorer.busy && s.explorer.prompt.is_none()
            && !s.commands.open && !s.appearance_open && s.storage_ui.confirm.is_none()
        {
            transfers::enqueue(s, files.to_vec(), destination.clone(), false, None);
        }
    })
}

fn navigation(state: &AppState, palette: Palette, width: f32) -> El {
    let browser = &state.explorer;
    let group = browser.tabs();
    // The viewport only needs enough space for its tabs; the adjacent new-tab
    // button stays visible when the viewport is narrower than its contents.
    let tabs_width = (group.items.len() as f32 * 181.0 - 3.0).max(0.0);
    let mut tabs = row().center_y().gap(3.0).scroll_x().grow(1.0).min_w(0.0).max_w(tabs_width);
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
        if state.machine_tab == MachineTab::Local {
            item = drop_target(item, tab.path.clone().into());
        }
        tabs = tabs.child(item);
    }
    let strip = toolbar(palette)
        .fill(palette.chrome)
        .child(tabs)
        .child(
            tool("New tab (Ctrl+T)", icons::plus(16.0, palette.text), palette)
                .key("browse-new-tab")
                .on_press_tx(|state: &mut AppState, tx| {
                    let index = state.explorer.tabs().items.len();
                    change_tab(state, index);
                    tx.scroll_into_view(format!("browse-tab-{index}"));
                }),
        );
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
            .on_press(|state: &mut AppState| pin(state, state.explorer.path().to_owned())),
        );
    }
    col().w_full().child(strip).child(address)
}

pub(super) fn view_controls(state: &AppState, p: Palette) -> El {
    if state.explorer.media.showing() || archive::active(state) {
        return el();
    }
    let view = state.settings.explorer_view;
    let zoom = |label, key, icon: fn(f32, rune::Color) -> El, step| {
        let next = view.step(step);
        let enabled = next != view;
        tool(label, icon(15.0, if enabled { p.text } else { p.text_faint }), p)
            .key(key)
            .size(26.0, 24.0)
            .disabled(!enabled)
            .focusable(enabled)
            .on_press_tx(move |s: &mut AppState, tx| set_view(s, next, None, tx))
    };
    let mut controls = row()
        .gap(2.0)
        .center_y()
        .child(zoom("Zoom out (Ctrl+-)", "browse-zoom-out", icons::minus, -1))
        .child(
            row().key("browse-zoom-reset").role("button").focusable(true)
                .label(format!("Zoom {}%, reset to 100%", view.zoom))
                .help("Reset to List at 100% (Ctrl+0)").size(46.0, 24.0).center().radius(5.0).hover(p.hover)
                .child(text(format!("{}%", view.zoom)).font(fs_medium(12.0)).color(p.text))
                .on_press_tx(|s: &mut AppState, tx| set_view(s, ExplorerView::default(), None, tx)),
        )
        .child(zoom("Zoom in (Ctrl++)", "browse-zoom-in", icons::plus, 1))
        .child(row().px(6.0).child(el().w(1.0).h(16.0).fill(p.border_strong)));
    for (layout, name, help, icon) in [
        (ExplorerLayout::List, "List", "List view (Ctrl+Shift+1)", icons::list as fn(f32, rune::Color) -> El),
        (ExplorerLayout::Grid, "Grid", "Grid view (Ctrl+Shift+2)", icons::grid),
    ] {
        let active = view.layout == layout;
        controls = controls.child(
            tool(help, icon(16.0, if active { p.accent_text } else { p.text_muted }), p)
                .key(format!("browse-view-{name}"))
                .size(30.0, 24.0)
                .checked(active)
                .fill(if active { p.accent_surface } else { p.chrome })
                .on_press_tx(move |s: &mut AppState, tx| set_view(s, view.switch_to(layout), None, tx)),
        );
    }
    controls
}

fn pin(state: &mut AppState, path: String) {
    if state.settings.favorites.contains(&path) {
        state.settings.favorites.retain(|item| item != &path);
    } else if state.explorer.error.is_none() && !state.explorer.loading {
        state.settings.favorites.push(path);
    }
    state.save_prefs();
}

fn copy_paths(browser: &Explorer, tx: &mut Tx) {
    let paths = browser.selected.iter().map(|&index| browser.full(index)).collect::<Vec<_>>();
    tx.copy(if paths.is_empty() {
        browser.path().to_owned()
    } else {
        paths.join("\r\n")
    });
}

fn context_entries(state: &AppState, index: usize) -> Vec<(&'static str, String)> {
    let b = &state.explorer;
    let local = state.machine_tab == MachineTab::Local;
    let single = b.selected.len() == 1;
    let entry = b.entry(index);
    let mut items = Vec::new();
    if local && b.selected.len() == 2 {
        let mut iter = b.selected.iter().copied();
        let (i0, i1) = (iter.next().unwrap(), iter.next().unwrap());
        if !b.entry(i0).dir && !b.entry(i1).dir {
            items.push(("diff", "Compare selected files (Space)".into()));
            items.push(("-", String::new()));
        }
    }
    if single {
        if local || entry.dir {
            items.push(("open", "Open".into()));
        }
        if entry.dir {
            items.push(("tab", "Open in new tab".into()));
            if local { items.push(("pane", "Open in second pane".into())); }
            items.push(("scan", "Analyze folder".into()));
            if local {
                items.push((
                    "pin",
                    if state.settings.favorites.contains(&b.full(index)) {
                        "Unpin folder"
                    } else {
                        "Pin folder"
                    }
                    .into(),
                ));
            }
        } else if !local {
            items.push(("download", "Download copy".into()));
        } else {
            let is_archive =
                crate::backend::archive::is_archive_path(Path::new(entry.name.as_ref()));
            if is_archive {
                let stem = crate::backend::archive::archive_stem(Path::new(entry.name.as_ref()));
                items.push(("inspect-archive-storage", "Inspect in Storage treemap".into()));
                items.push(("extract-here", "Extract here".into()));
                items.push(("extract-folder", format!("Extract to {stem}/")));
                items.push(("extract-to", "Extract to…".into()));
                items.push(("verify-archive", "Test archive".into()));
                items.push(("external", "Open in default app".into()));
            } else if media::supports(entry) {
                items.push(("external", "Open in default app".into()));
            }
            if open::CAN_OPEN_WITH {
                items.push(("with", "Open with…".into()));
            }
        }
        if local {
            items.push(("preview", if entry.dir { "Measure folder" } else { "Preview" }.into()));
            items.push(("locks", "Who is using this?".into()));
            items.push(("show", format!("Show in {}", open::file_manager_name())));
        }
        items.push(("-", String::new()));
    }
    if local && !b.busy {
        items.push(("cut", "Cut".into()));
        items.push(("copy", "Copy".into()));
        items.push(("stage", "Add to Shelf".into()));
        items.push(("tag", "Color tag…".into()));
        let selected_files: Vec<PathBuf> = b
            .selected
            .iter()
            .filter(|&&i| !b.entry(i).dir)
            .map(|&i| PathBuf::from(b.full(i)))
            .collect();
        if selected_files.len() == b.selected.len()
            && !selected_files.is_empty()
            && !crate::backend::convert::common_targets(&selected_files).is_empty()
        {
            items.push(("convert", "Convert to…".into()));
        }
        if native_clipboard(state) || b.clipboard.is_some() {
            items.push((
                "paste",
                if single && entry.dir {
                    "Paste into folder"
                } else {
                    "Paste here"
                }
                .into(),
            ));
        }
        if !transfers::busy(b) {
            if !archive::busy(state) {
                items.push(("compress", "Compress…".into()));
            }
            if single {
                items.push(("rename", "Rename".into()));
            } else {
                items.push(("rename-many", "Rename selection…".into()));
            }
            items.push(("trash", format!("Move to {}", crate::backend::delete::bin_name())));
        }
        items.push(("-", String::new()));
    }
    items.push(("copy-path", "Copy path".into()));
    items.push(("copy-name", "Copy name".into()));
    items
}

fn context_menu(state: &mut AppState, index: usize, at: rune::PointerPress, tx: &mut Tx) {
    let b = &mut state.explorer;
    if index >= b.order.len() {
        return;
    }
    if !b.selected.contains(&index) {
        b.select(index, false, false);
    }
    let stamp = (b.generation, b.revision, state.machine_tab);
    let items = context_entries(state, index);
    tx.popup_menu(super::menus::build(&items), at, move |state: &mut AppState, picked, tx| {
        let b = &state.explorer;
        if stamp != (b.generation, b.revision, state.machine_tab)
            || index >= b.order.len()
            || !b.selected.contains(&index)
            || state.active_tab != ViewTab::Explorer
        {
            return;
        }
        let Some(id) = picked.filter(|id| items.iter().any(|item| item.0 == *id)) else {
            return;
        };
        let path = b.full(index);
        match id {
            "open" => activate(state, index),
            "tab" => open_in_tab(state, path, tx),
            "pane" => split::open(state, path.into()),
            "scan" => scan_path(state, path),
            "pin" => pin(state, path),
            "external" => shell_open(state, path, OpenAction::Open),
            "inspect-archive-storage" => {
                archive::inspect_archive_in_storage(state, PathBuf::from(path), None);
            }
            "extract-here" => archive::start_extract(
                state,
                PathBuf::from(path),
                crate::backend::archive::ExtractDestination::Here,
                Vec::new(),
                None,
                false,
            ),
            "extract-folder" => archive::start_extract(
                state,
                PathBuf::from(path),
                crate::backend::archive::ExtractDestination::Subfolder,
                Vec::new(),
                None,
                false,
            ),
            "extract-to" => archive::extract_to_picked_folder(
                state,
                PathBuf::from(path),
                Vec::new(),
                None,
                tx,
            ),
            "verify-archive" => archive::start_verify(state, PathBuf::from(path), None),
            "compress" => {
                let inputs: Vec<PathBuf> = b
                    .selected
                    .iter()
                    .map(|&i| PathBuf::from(b.full(i)))
                    .collect();
                let dest = PathBuf::from(b.path());
                archive::open_create_dialog(state, inputs, dest);
            }
            "with" => shell_open(state, path, OpenAction::OpenWith),
            "show" => shell_open(state, path, OpenAction::Reveal),
            "download" => download(state),
            "preview" | "diff" => preview(state),
            "locks" => tools::open_file_locks(state, PathBuf::from(path)),
            "stage" => shelf::stage_selected(state),
            "tag" => {
                let paths: Vec<String> = b.selected.iter().map(|&i| b.full(i)).collect();
                tools::open_tag_picker(state, paths);
            }
            "convert" => {
                let inputs: Vec<PathBuf> = b
                    .selected
                    .iter()
                    .filter(|&&i| !b.entry(i).dir)
                    .map(|&i| PathBuf::from(b.full(i)))
                    .collect();
                tools::open_convert_dialog(state, inputs);
            }
            "cut" => clipboard(state, true),
            "copy" => clipboard(state, false),
            "paste" if b.selected.len() == 1 && b.entry(index).dir => paste_to(state, path.into()),
            "paste" => paste(state),
            "rename" | "rename-many" => {
                prompt(state, Prompt::Rename);
                tx.focus_when_shown("browse-name", true);
            }
            "trash" => ask_recycle(state),
            "copy-path" => copy_paths(b, tx),
            "copy-name" => tx.copy(
                b.selected
                    .iter()
                    .map(|&i| b.entry(i).name.as_ref())
                    .collect::<Vec<_>>()
                    .join("\r\n"),
            ),
            _ => {}
        }
    });
}

fn item_row(
    state: &AppState,
    index: usize,
    palette: Palette,
    height: f32,
    table_width: f32,
    folder_tags: &HashMap<String, String>,
) -> El {
    let browser = &state.explorer;
    if index >= browser.order.len() {
        return el();
    }
    let item = browser.entry(index);
    let selected = browser.selected.contains(&index);
    let mode = state.settings.explorer_view;
    let grid = mode.layout == ExplorerLayout::Grid;
    let base = if grid {
        col().w(table_width).center().gap(6.0).padding(6.0).radius(7.0)
    } else {
        row().w_full().px(12.0).gap(8.0).center_y()
    };
    let mut line = base
        .key(format!("browse-item-{index}"))
        .role("button")
        .label(item.name.to_string())
        .help(item.name.to_string())
        .h(height)
        .fill(if selected { palette.accent_surface } else { palette.canvas })
        .hover(palette.hover)
        .on_press_tx(move |state: &mut AppState, tx: &mut Tx| {
            let mods = tx.mods();
            tx.blur();
            state.explorer.select(index, mods.cmd || mods.ctrl, mods.shift);
        })
        .on_double_press(move |state: &mut AppState| activate(state, index))
        .on_middle_press(move |state: &mut AppState, tx| {
            if index < state.explorer.order.len() && state.explorer.entry(index).dir {
                open_in_tab(state, state.explorer.full(index), tx);
            }
        })
        .on_secondary_press(move |state: &mut AppState, at, tx| context_menu(state, index, at, tx));
    if item.dir && state.machine_tab == MachineTab::Local {
        line = drop_target(line, browser.full(index).into());
    }
    let name = text(item.name.to_string())
        .min_w(0.0)
        .truncate()
        .font(fs((13.0 * (mode.zoom as f32 / 100.0).sqrt()).clamp(11.5, 17.0)))
        .color(palette.text);
    let tag = if state.machine_tab == MachineTab::Local {
        shelf::lookup_folder_tag(folder_tags, item.name.as_ref())
    } else {
        None
    };
    let cmp_status = if state.machine_tab == MachineTab::Local {
        browser
            .pane
            .compare
            .as_ref()
            .and_then(|cmp| cmp.status_for(true, item.name.as_ref()))
            .filter(|st| st.is_diff())
    } else {
        None
    };
    if grid {
        let label = if let Some(tid) = tag {
            row()
                .max_w((table_width - 16.0).max(20.0))
                .gap(5.0)
                .center_y()
                .child(shelf::tag_dot(state, tid))
                .child(name)
        } else {
            name.max_w((table_width - 16.0).max(20.0))
        };
        return line
            .child(media::icon(state, index, palette, table_width - 18.0, height - 42.0))
            .child(label);
    }
    let size = height - 6.0;
    line = line.child(media::icon(state, index, palette, size, size));
    if let Some(tid) = tag {
        line = line.child(shelf::tag_dot(state, tid));
    }
    line = line.child(name.grow(1.0));
    if let Some(status) = cmp_status {
        line = line.child(split::status_badge(status, palette));
    }
    let cell = |value: &str, width| text(value.to_owned()).w(width).truncate().font(fs((12.5 * (mode.zoom as f32 / 100.0).sqrt()).clamp(11.5, 14.0))).color(palette.text_muted);
    let meta = browser.row_meta(browser.order[index]);
    if table_width >= 490.0 {
        line = line.child(cell(&meta.modified, 152.0));
    }
    if table_width >= 650.0 {
        line = line.child(cell(&meta.kind, 132.0));
    }
    line.child(cell(&meta.size, 100.0))
}

#[cfg(feature = "profile-instance")]
pub(crate) fn player_fixture(s: &mut AppState) {
    if let Ok(path) = std::env::var("KAMKM_MEDIA_FIXTURE") {
        let handle = s.handle.take();
        browse_hit(s, &path, false);
        s.handle = handle;
        let name = Path::new(&path).file_name().and_then(|f| f.to_str());
        if let Some(i) = (0..s.explorer.order.len()).find(|&i| Some(s.explorer.entry(i).name.as_ref()) == name) {
            media::open(s, i);
        }
    }
}

pub(super) fn player_active(s: &AppState) -> bool {
    s.explorer.media.has_clip()
        && (s.explorer.media.showing_external() || s.active_tab == ViewTab::Explorer)
}

pub(super) fn player_fullscreen(s: &AppState) -> bool {
    player_active(s) && s.explorer.media.immersive
}

pub(super) fn external_media_view(s: &AppState, p: Palette, width: f32) -> Option<El> {
    if s.explorer.media.showing_external() {
        media::viewer(s, p, width)
    } else {
        None
    }
}

pub(super) fn media_window_key(s: &mut AppState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    media::window_key(s, ev, tx)
}

pub(super) fn media_url_dialog_open(s: &AppState) -> bool {
    s.explorer.media.url_dialog_open()
}

pub(super) fn open_media_url_dialog(s: &mut AppState, tx: &mut Tx) {
    media::open_url_dialog(s, tx);
}

pub(super) fn open_media_url_dialog_state(s: &mut AppState) {
    s.explorer.media.url_dialog = Some(media::UrlDialog {
        input: TextEdit::default(),
        error: None,
    });
    s.explorer.media.revision = s.explorer.media.revision.wrapping_add(1);
}

pub(super) fn media_url_dialog_view(s: &AppState, p: Palette, window: (f32, f32)) -> Option<El> {
    media::url_dialog_view(s, p, window)
}

pub(super) fn media_drop_overlay_view(s: &AppState, p: Palette) -> Option<El> {
    media::drop_overlay_view(s, p)
}

pub(super) fn handle_global_paste(s: &mut AppState, content: &rune::ClipboardContent, tx: &mut Tx) {
    if media::handle_paste(s, content, tx) {
        return;
    }
    if s.active_tab == ViewTab::Explorer
        && s.machine_tab == MachineTab::Local
        && !s.explorer.media.showing()
        && !dialog_open(s)
        && !s.explorer.busy
        && s.explorer.error.is_none()
        && !s.explorer.loading
    {
        actions::notice(
            s,
            actions::Action::Paste,
            "Clipboard empty",
            "No files on the clipboard.",
        );
    }
}

pub(super) fn handle_global_drop_text(s: &mut AppState, text: &str, tx: &mut Tx) {
    media::handle_drop_text(s, text, tx);
}

pub(super) fn accepts_global_drop_files(s: &AppState, paths: &[PathBuf]) -> bool {
    media::accepts_root_drop_files(s, paths)
}

pub(super) fn handle_global_drop_files(s: &mut AppState, paths: &[PathBuf], tx: &mut Tx) {
    media::handle_drop_files(s, paths, tx);
}

pub(super) fn set_global_drop_hover(s: &mut AppState, over: bool, paths: Option<&[PathBuf]>) {
    media::set_drop_hover(s, over, paths);
}

fn cached_folder_tags(state: &AppState) -> Arc<HashMap<String, String>> {
    static EMPTY: std::sync::LazyLock<Arc<HashMap<String, String>>> =
        std::sync::LazyLock::new(Arc::default);
    if state.machine_tab != MachineTab::Local || state.settings.file_tags.is_empty() {
        return Arc::clone(&EMPTY);
    }
    let browser = &state.explorer;
    let key = (
        browser.generation,
        browser.tags_revision,
        state.settings.file_tags.len(),
    );
    if let Some((cached_key, cached_map)) = browser.folder_tags_cache.borrow().as_ref()
        && *cached_key == key
    {
        return Arc::clone(cached_map);
    }
    let computed = Arc::new(shelf::folder_tags(state, browser.path()));
    *browser.folder_tags_cache.borrow_mut() = Some((key, Arc::clone(&computed)));
    computed
}

pub fn view(state: &AppState, palette: Palette, width: f32) -> El {
    let browser = &state.explorer;
    let has_preview = browser.preview_showing();
    let preview_width = if browser.preview_diff.is_some() {
        (width * 0.48).clamp(240.0, 440.0)
    } else {
        (width * 0.42).clamp(160.0, 310.0)
    };
    let split = browser.pane.path.is_some() && state.machine_tab == MachineTab::Local && !has_preview;
    let stacked = split && width < 560.0;
    let pane_width = if stacked { width } else { (width * 0.46).max(255.0) };
    let table_width = width - if has_preview { preview_width + 1.0 }
        else if split && !stacked { pane_width + 1.0 } else { 0.0 };
    let mut body = col().grow(1.0).min_w(0.0).min_h(0.0).h_full();
    if browser.tabs().items.is_empty() || browser.target.map(|target| target.0) != Some(state.machine_tab) {
        return body;
    }
    if let Some(viewer) = media::viewer(state, palette, width) {
        return body.child(viewer);
    }
    if let Some(archive_view) = archive::view(state, palette, width) {
        return body.child(archive_view);
    }
    body = body
        .child(navigation(state, palette, width))
        .child(actions::view(state, palette, width))
        .child(h_div(palette.border));
    if let Some(panel) = transfers::panel(state, palette) {
        body = body.child(panel).child(h_div(palette.border));
    }
    if let Some(panel) = archive::job_panel(state, palette) {
        body = body.child(panel).child(h_div(palette.border));
    }
    if let Some(shelf_bar) = shelf::bar(state, palette) {
        body = body.child(shelf_bar).child(h_div(palette.border));
    }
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
    browser.table_width.set(table_width);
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
                .grow(1.0)
                .on_wheel(zoom_wheel)
                .padding(18.0)
                .child(text(message.to_owned()).wrap().font(fs(13.0)).color(palette.text_muted)),
        );
    } else {
        let mode_key = state.settings.explorer_view;
        let (height, columns) = geometry(mode_key, table_width);
        browser.columns.set(columns);
        let grid = mode_key.layout == ExplorerLayout::Grid;
        let item_width = if grid {
            ((table_width - 16.0) / columns as f32).max(56.0)
        } else {
            table_width
        };
        let width_key = if grid {
            (item_width * 2.0).round() as u32
        } else {
            u32::from(table_width >= 490.0) | (u32::from(table_width >= 650.0) << 1)
        };
        let palette_key = palette.cache_key();
        let thumbs_key = state.settings.thumbnails && state.machine_tab == MachineTab::Local;
        let revision = browser.revision;
        let generation = browser.generation;
        let scroll = browser.scroll.clone();
        let folder_tags = cached_folder_tags(state);
        table = table.child(
            col()
                .key(format!("browse-scroll-{revision}"))
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .on_scroll_offset(move |pos| scroll.set(pos))
                .on_wheel(zoom_wheel)
                .child(
                    col()
                        .key("browse-rows")
                        .growth(rune::GrowthSpec::default())
                        .w_full()
                        .virtual_rows_version((generation, revision))
                        // An estimate alone retains old measurements above the
                        // viewport. Recompute those heights when zoom reflows it.
                        .virtual_row_heights(move |_: &AppState, _| height)
                        .virtual_row_heights_version(mode_key)
                        .virtual_overscan(0.5, 0.2)
                        .virtual_rows(
                            browser.order.len().div_ceil(columns),
                            height,
                            |_: &AppState, line| format!("browse-line-{line}").into(),
                            move |state: &AppState, line| {
                                let browser = &state.explorer;
                                let start = line * columns;
                                let end = ((line + 1) * columns).min(browser.order.len());
                                let mut h = std::collections::hash_map::DefaultHasher::new();
                                (generation, revision, line, columns, mode_key, width_key, palette_key, thumbs_key, browser.pane.compare_seq).hash(&mut h);
                                for index in start..end {
                                    browser.selected.contains(&index).hash(&mut h);
                                    if state.machine_tab == MachineTab::Local {
                                        if !folder_tags.is_empty() {
                                            shelf::lookup_folder_tag(&folder_tags, browser.entry(index).name.as_ref()).hash(&mut h);
                                        }
                                        if let Some(cmp) = &browser.pane.compare {
                                            cmp.status_for(true, browser.entry(index).name.as_ref()).hash(&mut h);
                                        }
                                    }
                                    if thumbs_key {
                                        let entry_id = browser.order[index];
                                        browser
                                            .media
                                            .video_thumb_ready(&browser.entries[entry_id], entry_id)
                                            .hash(&mut h);
                                    }
                                }
                                memo(format!("browse-line-{line}"), h.finish(), || {
                                    let mut group = row().w_full().h(height);
                                    for index in start..end {
                                        group = group.child(item_row(
                                            state,
                                            index,
                                            palette,
                                            height,
                                            item_width,
                                            &folder_tags,
                                        ));
                                    }
                                    group
                                })
                            },
                        ),
                ),
        );
    }
    if state.machine_tab == MachineTab::Local && browser.error.is_none() && !browser.loading {
        table = drop_target(table, browser.path().into());
    }
    let mut content = row().w_full().grow(1.0).min_h(0.0).child(table);
    if has_preview {
        content = content
            .child(super::v_div(palette.border))
            .child(preview_panel(state, palette, preview_width));
    }
    if split {
        let pane = split::view(state, palette, pane_width);
        if stacked {
            return body.child(content).child(h_div(palette.border)).child(el().grow(1.0).min_h(0.0).w_full().child(pane));
        }
        content = content.child(super::v_div(palette.border)).child(pane);
    }
    body.child(content)
}

fn preview_panel(state: &AppState, p: Palette, width: f32) -> El {
    let browser = &state.explorer;
    if let Some(diff_state) = &browser.preview_diff {
        return diff_preview_panel(diff_state, browser.diff_seq, p, width);
    }
    let value = browser.preview.as_deref().unwrap_or("");
    let preview_body = memo(
        "browse-preview-body",
        (browser.preview_seq, browser.preview_rev, p.cache_key()),
        || {
            text(value.to_owned())
                .w_full()
                .wrap_anywhere()
                .font(fs(12.0))
                .color(p.text)
        },
    );
    let mut panel = col()
        .key("browse-preview-panel")
        .w(width)
        .h_full()
        .padding(10.0)
        .gap(8.0)
        .fill(p.surface)
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .child(text("Preview").font(fs_medium(13.0)).color(p.text))
                .child(tool("Close preview", icons::close_x(14.0, p.text), p).on_press(preview)),
        )
        .child(
            col()
                .scroll(ScrollSpec::default())
                .grow(1.0)
                .min_h(0.0)
                .w_full()
                .child(preview_body),
        );

    if let Some(file_path) = &browser.preview_file {
        let mut card = col()
            .key("browse-preview-details")
            .w_full()
            .padding(8.0)
            .gap(5.0)
            .radius(7.0)
            .fill(p.surface_raised)
            .border(1.0, p.border);
        match &browser.preview_details {
            None => {
                let path = file_path.clone();
                let seq = browser.preview_seq;
                card = card.child(
                    row()
                        .w_full()
                        .justify_between()
                        .center_y()
                        .child(text("Details & checksums").font(fs_medium(11.5)).color(p.text_muted))
                        .child(
                            button("Compute SHA-256", p, move |s| {
                                compute_preview_details(s, path.clone(), seq);
                            })
                            .key("preview-compute-hash"),
                        ),
                );
            }
            Some(FileDetailsState::Loading) => {
                card = card.child(
                    text("Computing SHA-256 & CRC32…")
                        .font(fs(11.5))
                        .color(p.text_muted),
                );
            }
            Some(FileDetailsState::Error(err)) => {
                card = card.child(text(err.clone()).font(fs(11.5)).color(p.error_fg).wrap());
            }
            Some(FileDetailsState::Ready(det)) => {
                let mut meta = format_bytes(det.size);
                if let Some(lines) = det.lines {
                    meta.push_str(&format!(" · {} lines", format_count(lines)));
                }
                if det.readonly {
                    meta.push_str(" · Read-only");
                }
                let sha_copy = det.sha256.clone();
                let crc_copy = det.crc32.clone();
                card = card
                    .child(text(meta).font(fs_medium(11.5)).color(p.text))
                    .child(
                        row()
                            .w_full()
                            .gap(6.0)
                            .center_y()
                            .child(text("CRC32").font(fs(11.0)).color(p.text_muted).w(44.0))
                            .child(
                                text(det.crc32.clone())
                                    .font(fs(11.0).mono())
                                    .color(p.text)
                                    .grow(1.0)
                                    .min_w(0.0)
                                    .truncate(),
                            )
                            .child(
                                tool("Copy CRC32", icons::copy(12.0, p.text_muted), p)
                                    .size(22.0, 22.0)
                                    .on_press_tx(move |s: &mut AppState, tx| {
                                        tx.copy(crc_copy.clone());
                                        storage::toast(s, "Copied CRC32 checksum.");
                                    }),
                            ),
                    )
                    .child(
                        row()
                            .w_full()
                            .gap(6.0)
                            .center_y()
                            .child(text("SHA256").font(fs(11.0)).color(p.text_muted).w(44.0))
                            .child(
                                text(det.sha256.clone())
                                    .font(fs(10.5).mono())
                                    .color(p.text)
                                    .grow(1.0)
                                    .min_w(0.0)
                                    .truncate()
                                    .help(det.sha256.clone()),
                            )
                            .child(
                                tool("Copy SHA-256", icons::copy(12.0, p.text_muted), p)
                                    .size(22.0, 22.0)
                                    .on_press_tx(move |s: &mut AppState, tx| {
                                        tx.copy(sha_copy.clone());
                                        storage::toast(s, "Copied SHA-256 checksum.");
                                    }),
                            ),
                    )
                    .child(
                        row()
                            .w_full()
                            .h(26.0)
                            .px(7.0)
                            .center_y()
                            .radius(5.0)
                            .fill(p.input_bg)
                            .border(1.0, p.input)
                            .child(
                                text_input(&browser.preview_verify, fs(11.0).mono())
                                    .key("preview-verify-hash")
                                    .label("Verify expected SHA-256 or CRC32")
                                    .single_line()
                                    .w_full()
                                    .placeholder("Paste SHA-256 or CRC32 to verify…", p.text_faint)
                                    .color(p.text)
                                    .on_edit(|s: &mut AppState| &mut s.explorer.preview_verify),
                            ),
                    );
                if let Some((algo, matched)) =
                    crate::backend::inspect::verify_checksum(&browser.preview_verify.text, det)
                {
                    let ok_fg = if p.dark {
                        crate::theme::hex_color("#3fb950")
                    } else {
                        crate::theme::hex_color("#1a7f37")
                    };
                    card = card.child(
                        row()
                            .key("preview-verify-result")
                            .w_full()
                            .gap(5.0)
                            .center_y()
                            .child(if matched {
                                icons::check(13.0, ok_fg)
                            } else {
                                icons::x(13.0, p.error_fg)
                            })
                            .child(
                                text(if matched {
                                    format!("{algo} matches")
                                } else {
                                    format!("{algo} mismatch")
                                })
                                .font(fs_medium(11.5))
                                .color(if matched { ok_fg } else { p.error_fg }),
                            ),
                    );
                }
            }
        }
        panel = panel.child(card);
    }

    panel
}

fn diff_preview_panel(diff_state: &DiffPreviewState, diff_seq: u64, p: Palette, width: f32) -> El {
    let mut panel = col()
        .key("browse-diff-panel")
        .w(width)
        .h_full()
        .padding(10.0)
        .gap(8.0)
        .fill(p.surface)
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .child(
                    row()
                        .gap(6.0)
                        .center_y()
                        .child(icons::diff(15.0, p.accent_text))
                        .child(text("File Diff").font(fs_medium(13.0)).color(p.text)),
                )
                .child(tool("Close diff", icons::close_x(14.0, p.text), p).on_press(preview)),
        );

    match diff_state {
        DiffPreviewState::Loading { left, right } => {
            panel = panel.child(
                text(format!("Comparing {left} and {right}…"))
                    .font(fs(12.0))
                    .color(p.text_muted)
                    .wrap(),
            );
        }
        DiffPreviewState::Error(err) => {
            panel = panel.child(text(err.clone()).font(fs(12.0)).color(p.error_fg).wrap());
        }
        DiffPreviewState::Ready(diff) => {
            let mut add_bg = crate::theme::hex_color("#3fb950");
            let add_fg = if p.dark { add_bg } else { crate::theme::hex_color("#1a7f37") };
            add_bg.a = if p.dark { 0.16 } else { 0.12 };

            let mut rem_bg = crate::theme::hex_color("#f85149");
            let rem_fg = p.error_fg;
            rem_bg.a = if p.dark { 0.16 } else { 0.12 };

            let header_card = col()
                .w_full()
                .padding(8.0)
                .gap(4.0)
                .radius(6.0)
                .fill(p.surface_raised)
                .border(1.0, p.border)
                .child(
                    text(format!("− {} ({})", diff.left_name, format_bytes(diff.left_size)))
                        .font(fs(11.5))
                        .color(rem_fg)
                        .truncate(),
                )
                .child(
                    text(format!("+ {} ({})", diff.right_name, format_bytes(diff.right_size)))
                        .font(fs(11.5))
                        .color(add_fg)
                        .truncate(),
                )
                .child(
                    text(if diff.identical {
                        "Files are identical".to_owned()
                    } else if diff.binary {
                        "Binary files differ".to_owned()
                    } else {
                        format!("+{} added · −{} removed", diff.added, diff.removed)
                    })
                    .font(fs_medium(11.5))
                    .color(if diff.identical { add_fg } else { p.text }),
                );
            panel = panel.child(header_card);

            if let Some(note) = &diff.note {
                panel = panel.child(text(note.clone()).font(fs(11.5)).color(p.text_muted).wrap());
            }

            if diff.binary {
                let mut hashes = col().w_full().gap(6.0);
                for (label, sha) in [
                    (&diff.left_name, &diff.left_sha256),
                    (&diff.right_name, &diff.right_sha256),
                ] {
                    if let Some(hex) = sha {
                        let copy_hex = hex.clone();
                        hashes = hashes.child(
                            col()
                                .w_full()
                                .padding(8.0)
                                .gap(3.0)
                                .radius(6.0)
                                .fill(p.canvas)
                                .border(1.0, p.border)
                                .child(
                                    row()
                                        .w_full()
                                        .justify_between()
                                        .center_y()
                                        .child(text(label.clone()).font(fs_medium(11.5)).color(p.text).truncate())
                                        .child(
                                            tool("Copy SHA-256", icons::copy(12.0, p.text_muted), p)
                                                .size(22.0, 22.0)
                                                .on_press_tx(move |s: &mut AppState, tx| {
                                                    tx.copy(copy_hex.clone());
                                                    storage::toast(s, "Copied SHA-256 checksum.");
                                                }),
                                        ),
                                )
                                .child(
                                    text(hex.clone())
                                        .font(fs(10.5).mono())
                                        .color(p.text_muted)
                                        .wrap_anywhere(),
                                ),
                        );
                    }
                }
                panel = panel.child(hashes);
            } else if !diff.lines.is_empty() {
                let diff_lines = memo("explorer-diff-lines", (diff_seq, p.cache_key()), || {
                    let mut lines_col = col().w_full().gap(1.0);
                    for dline in &diff.lines {
                        use crate::backend::inspect::DiffKind;
                        let (prefix, bg, fg) = match dline.kind {
                            DiffKind::Added => ("+", add_bg, add_fg),
                            DiffKind::Removed => ("-", rem_bg, rem_fg),
                            DiffKind::Context => (" ", p.surface_raised, p.text_faint),
                            DiffKind::Equal => (" ", p.canvas, p.text_muted),
                        };
                        let ln = match (dline.left_line, dline.right_line) {
                            (Some(l), Some(r)) => format!("{l:>4} {r:>4}"),
                            (Some(l), None) => format!("{l:>4}     "),
                            (None, Some(r)) => format!("     {r:>4}"),
                            (None, None) => "         ".to_owned(),
                        };
                        lines_col = lines_col.child(
                            row()
                                .w_full()
                                .px(6.0)
                                .py(2.0)
                                .gap(6.0)
                                .fill(bg)
                                .child(text(ln).font(fs(10.5).mono()).color(p.text_faint))
                                .child(text(prefix).font(fs(11.0).mono()).color(fg))
                                .child(
                                    text(dline.text.clone())
                                        .font(fs(11.0).mono())
                                        .color(fg)
                                        .grow(1.0)
                                        .min_w(0.0)
                                        .wrap_anywhere(),
                                ),
                        );
                    }
                    lines_col
                });
                panel = panel.child(
                    col()
                        .w_full()
                        .scroll(ScrollSpec::default())
                        .grow(1.0)
                        .min_h(0.0)
                        .child(diff_lines),
                );
            }
        }
    }
    panel
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_bar_and_ctrl_zoom_share_the_same_folder_view() {
        let mut state = AppState::default();
        state.active_tab = ViewTab::Explorer;
        demo(&mut state);
        let mut rt = rune::Runtime::new(state, crate::ui::view, (1000.0, 680.0), rune::Env::new(true, 1.0));
        rt.frame(0.0);
        let click = |rt: &mut rune::Runtime<AppState>, name: &str| {
            let (x, y) = rt.find(name).unwrap();
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(0.016);
        };
        let (gx, gy) = rt.find("browse-view-Grid").unwrap();
        assert!(gx > 930.0 && gy > 640.0);
        click(&mut rt, "browse-view-Grid");
        assert_eq!(rt.state.settings.explorer_view.layout, ExplorerLayout::Grid);
        assert_eq!(rt.state.settings.explorer_view.zoom, 115);
        click(&mut rt, "browse-zoom-out");
        assert_eq!(rt.state.settings.explorer_view, ExplorerView::default());
        let ctrl = rune::Mods { ctrl: true, cmd: true, ..Default::default() };
        let command = |rt: &mut rune::Runtime<AppState>, c| {
            rt.update(|s, tx| assert!(key(s, &KeyEvent { key: Key::Command(c), mods: ctrl }, tx)));
            rt.frame(0.016);
        };
        command(&mut rt, '+');
        assert_eq!(rt.state.settings.explorer_view.zoom, 115);
        assert_eq!(rt.state.settings.explorer_view.layout, ExplorerLayout::Grid);
        command(&mut rt, '-');
        assert_eq!(rt.state.settings.explorer_view, ExplorerView::default());
        click(&mut rt, "browse-zoom-in");
        assert_eq!(rt.state.settings.explorer_view.layout, ExplorerLayout::Grid);
        command(&mut rt, '=');
        assert_eq!(rt.state.settings.explorer_view.zoom, 130);
        command(&mut rt, '-');
        assert_eq!(rt.state.settings.explorer_view.zoom, 115);
        let (x, y) = rt.find("browse-item-0").unwrap();
        rt.wheel_event(rune::WheelEvent::new(0.0, 36.0).at(x, y).ticks(Some(1.0)).mods(ctrl));
        rt.frame(0.016);
        assert_eq!(rt.state.settings.explorer_view.zoom, 130);
        rt.wheel_event(rune::WheelEvent::new(0.0, -48.0).at(x, y).precise(true).mods(ctrl));
        rt.frame(0.016);
        assert_eq!(rt.state.settings.explorer_view.zoom, 115);
        rt.wheel_event(rune::WheelEvent::new(0.0, -48.0).at(x, y));
        rt.frame(0.016);
        assert_eq!(rt.state.settings.explorer_view.zoom, 115);
        rt.wheel_event(rune::WheelEvent::new(0.0, -48.0).at(x, y).precise(true).mods(ctrl));
        rt.frame(0.016);
        assert_eq!(rt.state.settings.explorer_view, ExplorerView::default());
        let (x, y) = rt.find("browse-item-0").unwrap();
        rt.wheel_event(rune::WheelEvent::new(0.0, 36.0).at(x, y).ticks(Some(1.0)).mods(ctrl));
        rt.frame(0.016);
        assert_eq!(rt.state.settings.explorer_view.layout, ExplorerLayout::Grid);
        click(&mut rt, "browse-view-List");
        assert_eq!(rt.state.settings.explorer_view.layout, ExplorerLayout::List);
        click(&mut rt, "browse-view-Grid");
        click(&mut rt, "browse-zoom-reset");
        assert_eq!(rt.state.settings.explorer_view, ExplorerView::default());
        click(&mut rt, "browse-zoom-out");
        assert_eq!(rt.state.settings.explorer_view.zoom, 85);
        command(&mut rt, '0');
        assert_eq!(rt.state.settings.explorer_view.zoom, 100);
        assert!(rt.state.explorer.selected.contains(&2));
        assert_eq!(rt.state.settings.explorer_view.step(-100).zoom, 70);
        assert_eq!(rt.state.settings.explorer_view.step(100).zoom, 225);
    }

    #[test]
    fn drive_changes_keep_scan_choices_and_clear_only_disconnected_tabs() {
        use crate::backend::drives::{DriveKind, demo_drives};
        let mut state = AppState::default();
        state.active_tab = ViewTab::Explorer;
        demo(&mut state);
        let mut fixed = demo_drives().remove(0);
        let mut usb = fixed.clone();
        usb.kind = DriveKind::Removable;
        usb.selected = false;
        usb.path = if cfg!(windows) { "Z:\\" } else { "/media/USB" }.into();
        fixed.selected = false;
        state.drives = vec![fixed.clone()];
        fixed.selected = true;
        state.apply_drives(vec![fixed.clone(), usb.clone()]);
        assert!(!state.drives[0].selected);
        assert!(!state.drives[1].selected);
        assert!(state.explorer.selected.contains(&2));

        let folder = Path::new(&usb.path).join("photos").to_string_lossy().into_owned();
        let other = format!("{}other", fixed.path);
        let b = &mut state.explorer;
        b.local.items[0].path = folder.clone();
        b.local.items[0].back = vec![other.clone(), usb.path.clone()];
        b.local.items.push(Tab { path: other.clone(), forward: vec![folder.clone()], ..Default::default() });
        b.local.items.push(Tab { path: folder.clone(), ..Default::default() });
        b.remote.items.push(Tab { path: folder.clone(), ..Default::default() });
        let before = b.generation;
        clipboard(&mut state, true);
        ask_recycle(&mut state);
        assert!(state.storage_ui.confirm.is_some());
        state.apply_drives(vec![fixed.clone()]);
        assert_eq!(state.drives.len(), 1);
        assert!(!state.drives[0].selected);
        let b = &state.explorer;
        assert_eq!(b.path(), Tab::home(false).path);
        assert_eq!(b.local.items[0].back, [other.clone()]);
        assert_eq!(b.local.items[1].path, other);
        assert!(b.local.items[1].forward.is_empty());
        assert_eq!(b.local.items[2].path, Tab::home(false).path);
        assert_eq!(b.remote.items[0].path, folder);
        assert!(b.generation > before);
        assert!(b.selected.is_empty());
        assert!(b.clipboard.is_none());
        assert!(state.storage_ui.confirm.is_none());
        assert!(state.storage_ui.toast.is_some());
    }

    #[test]
    fn new_tabs_open_home_with_empty_history_from_button_and_keyboard() {
        let mut state = AppState::default();
        state.active_tab = ViewTab::Explorer;
        demo(&mut state);
        state.explorer.tab_mut().back.push("previous".into());
        let mut rt = rune::Runtime::new(state, crate::ui::view, (1100.0, 690.0), rune::Env::new(true, 1.0));
        rt.frame(0.0);
        let (tab_x, tab_y) = rt.find("browse-tab-0").unwrap();
        let (x, y) = rt.find("browse-new-tab").unwrap();
        assert!((x - tab_x - 107.0).abs() < 2.0, "new tab should follow the 178px tab");
        assert!((y - tab_y).abs() < 2.0);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.016);
        assert_eq!(rt.state.explorer.local.items.len(), 2);
        assert_eq!(rt.state.explorer.path(), Tab::home(false).path);
        assert!(rt.state.explorer.tab_mut().back.is_empty());
        close_tab(&mut rt.state);
        rt.update(|s, tx| {
            assert!(key(
                s,
                &KeyEvent {
                    key: Key::Command('t'),
                    mods: rune::Mods {
                        cmd: true,
                        ..Default::default()
                    }
                },
                tx
            ));
        });
        assert_eq!(rt.state.explorer.path(), Tab::home(false).path);
        assert_eq!(rt.state.explorer.local.items[0].back, ["previous"]);
    }

    #[test]
    fn new_tab_button_stays_reachable_with_overflowing_tabs() {
        let mut state = AppState::default();
        state.active_tab = ViewTab::Explorer;
        demo(&mut state);
        for _ in 0..8 {
            state.explorer.local.items.push(Tab::home(false));
        }
        let mut rt = rune::Runtime::new(state, crate::ui::view, (400.0, 690.0), rune::Env::new(true, 1.0));
        rt.frame(0.0);
        let (x, y) = rt.find("browse-new-tab").unwrap();
        assert!(x > 0.0 && x < 400.0);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.016);
        assert_eq!(rt.state.explorer.local.items.len(), 10);
    }

    #[test]
    fn reopen_keeps_history_and_recalls_the_folder_layout() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        let mut s = AppState::default();
        s.settings.remember_folder_views = true;
        browse_hit(&mut s,root.path().to_str().unwrap(),true);
        let mut rt = rune::Runtime::new(s,crate::ui::view,(1100.0,690.0),rune::Env::new(true,1.0));
        rt.update(|s,tx| {
            open_in_tab(s,nested.to_string_lossy().into_owned(),tx);
            s.explorer.tab_mut().back.push(root.path().to_string_lossy().into_owned());
            let view = s.settings.explorer_view.switch_to(ExplorerLayout::Grid);
            set_view(s,view,None,tx);
            close_tab(s);
            assert_eq!(s.settings.explorer_view.layout,ExplorerLayout::List);
            let event = KeyEvent {key:Key::Command('t'),mods:rune::Mods {ctrl:true,cmd:true,shift:true,..Default::default()}};
            assert!(key(s,&event,tx));
            assert_eq!(s.explorer.path(),nested.to_string_lossy());
            assert_eq!(s.settings.explorer_view,view);
            travel(s,true);
            assert_eq!(s.explorer.path(),root.path().to_string_lossy());
            assert_eq!(s.settings.explorer_view.layout,ExplorerLayout::List);
        });
    }

    #[test]
    fn side_buttons_follow_the_active_explorer_tabs_history() {
        use rune::PointerButton;
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("folder");
        let nested = folder.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("present.txt"), b"").unwrap();
        let mut state = AppState::default();
        browse_hit(&mut state, root.path().to_str().unwrap(), true);
        visit(&mut state, folder.to_string_lossy().into_owned());
        visit(&mut state, nested.to_string_lossy().into_owned());
        let mut rt = rune::Runtime::new(state, crate::ui::view, (1100.0, 690.0), rune::Env::new(true, 1.0));
        rt.frame(0.0);
        let side_click = |rt: &mut rune::Runtime<AppState>, target, button| {
            let (x, y) = rt.find(target).unwrap();
            rt.button_down(x, y, button);
            rt.button_up(x, y, button);
            rt.frame(0.016);
        };

        side_click(&mut rt, "browse-item-0", PointerButton::Back);
        assert_eq!(rt.state.explorer.path(), folder.to_string_lossy());
        side_click(&mut rt, "browse-filter", PointerButton::Back);
        assert_eq!(rt.state.explorer.path(), root.path().to_string_lossy());
        side_click(&mut rt, "browse-item-0", PointerButton::Back);
        assert_eq!(rt.state.explorer.path(), root.path().to_string_lossy());
        side_click(&mut rt, "browse-item-0", PointerButton::Forward);
        assert_eq!(rt.state.explorer.path(), folder.to_string_lossy());
        side_click(&mut rt, "browse-filter", PointerButton::Forward);
        assert_eq!(rt.state.explorer.path(), nested.to_string_lossy());

        rt.update(|s, tx| {
            assert!(crate::ui::shortcuts::on_key_capture(s, &KeyEvent { key: Key::BrowserBack, mods: Default::default() }, tx));
            assert_eq!(s.explorer.path(), folder.to_string_lossy());
            assert!(crate::ui::shortcuts::on_key_capture(s, &KeyEvent { key: Key::BrowserForward, mods: Default::default() }, tx));
            assert_eq!(s.explorer.path(), nested.to_string_lossy());
        });
    }

    #[test]
    fn explorer_macro_replays_folder_filter_view_and_sort() {
        let mut state = AppState::default();
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        browse_hit(&mut state, root.to_str().unwrap(), true);
        let mut rt = rune::Runtime::new(state, crate::ui::view, (1100.0, 690.0), rune::Env::new(true, 1.0));
        let chord = |shift| KeyEvent {
            key: Key::Function(1),
            mods: rune::Mods {
                ctrl: true,
                shift,
                ..Default::default()
            },
        };
        rt.update(|s, tx| {
            s.explorer.filter = TextEdit::new("Cargo.toml");
            s.explorer.sort = Sort::Modified;
            s.explorer.descending = true;
            let saved = ExplorerView { layout: ExplorerLayout::Grid, zoom: 175 };
            set_view(s, saved, None, tx);
            assert!(key(s, &chord(true), tx));
            let bytes = serde_json::to_vec(&s.settings).unwrap();
            s.settings = crate::settings::parse_settings(&bytes).unwrap();
            visit(s, root.join("src").to_string_lossy().into_owned());
            s.explorer.sort = Sort::Name;
            s.explorer.descending = false;
            set_view(s, ExplorerView { layout: ExplorerLayout::List, zoom: 70 }, None, tx);
            assert!(key(s, &chord(false), tx));
            assert_eq!(s.explorer.path(), root.to_str().unwrap());
            assert_eq!(s.explorer.order.len(), 1);
            assert_eq!(s.explorer.entry(0).name.as_ref(), "Cargo.toml");
            assert_eq!(s.explorer.sort, Sort::Modified);
            assert!(s.explorer.descending);
            assert_eq!(s.settings.explorer_view, saved);
        });
    }

    #[test]
    fn context_menu_targets_the_clicked_row_and_runs_rename() {
        let mut state = AppState::default();
        state.active_tab = ViewTab::Explorer;
        demo(&mut state);
        let mut rt = rune::Runtime::new(state, crate::ui::view, (1100.0, 690.0), rune::Env::new(true, 1.0));
        rt.frame(0.0);
        let (x, y) = rt.find("browse-item-4").unwrap();
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(0.016);
        assert_eq!(rt.state.explorer.selected, BTreeSet::from([4]));
        rt.resolve_popup(Some("rename")).unwrap();
        rt.frame(0.016);
        assert!(rt.find("browse-name").is_some());
        assert_eq!(rt.state.explorer.name.text, "notes.txt");
    }

    #[test]
    fn right_click_actions_respect_target_and_selection() {
        let mut state = AppState::default();
        state.active_tab = ViewTab::Explorer;
        demo(&mut state);
        let has = |s: &AppState, id: &str| {
            context_entries(s, *s.explorer.selected.first().unwrap())
                .iter()
                .any(|item| item.0 == id)
        };
        for id in ["open", "tab", "pin", "scan", "rename", "trash", "copy-path"] {
            assert!(has(&state, id), "missing {id}");
        }
        state.explorer.select(4, false, false);
        assert!(has(&state, "copy"));
        state.explorer.select(5, true, false);
        assert!(has(&state, "trash") && !has(&state, "rename"));
        state.explorer.select(4, false, false);
        state.machine_tab = MachineTab::Remote;
        assert!(has(&state, "download") && has(&state, "copy-path"));
        for id in ["rename", "trash", "cut", "paste", "show", "external"] {
            assert!(!has(&state, id));
        }
    }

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
        assert_eq!(runtime.state.explorer.address.selected(), runtime.state.explorer.path());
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
        runtime.update(|s, tx| tx.scroll_to_y(format!("browse-scroll-{}", s.explorer.revision), 3400.0));
        runtime.frame(0.016);
        runtime.frame(0.016);
        assert!(runtime.find("browse-item-101").is_some());
        runtime.update(|s, tx| set_view(s, s.settings.explorer_view.step(2), None, tx));
        runtime.frame(0.016);
        runtime.frame(0.016);
        assert_eq!(runtime.state.settings.explorer_view.layout, ExplorerLayout::Grid);
        assert!(runtime.find("browse-item-101").is_some(), "zoom keeps the visible rows in place");
        runtime.update(|s, tx| set_view(s, s.settings.explorer_view.step(-2), None, tx));
        runtime.frame(0.016);
        runtime.frame(0.016);
        assert_eq!(runtime.state.settings.explorer_view.layout, ExplorerLayout::List);
        assert!(runtime.find("browse-item-101").is_some(), "zooming back keeps the same files visible");
        runtime.update(|s, tx| tx.scroll_to_y(format!("browse-scroll-{}", s.explorer.revision), 0.0));
        runtime.frame(0.016);
        for (layout, zoom) in [(ExplorerLayout::List, 70), (ExplorerLayout::Grid, 115), (ExplorerLayout::Grid, 175)] {
            runtime.update(|s, tx| set_view(s, ExplorerView { layout, zoom }, None, tx));
            runtime.frame(0.016);
            assert!(runtime.find("browse-item-0").is_some());
            assert!(runtime.find("browse-item-99999").is_none());
        }
        assert!(runtime.state.explorer.columns.get() > 1);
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

    #[test]
    fn directlook_diffs_two_files_computes_checksums_and_filters_by_tag() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("alpha.txt");
        let b = dir.path().join("beta.txt");
        std::fs::write(&a, "line 1\nline 2\n").unwrap();
        std::fs::write(&b, "line 1\nline 2 edited\n").unwrap();

        let mut s = AppState::default();
        browse_hit(&mut s, dir.path().to_str().unwrap(), true);
        assert_eq!(s.explorer.order.len(), 2);

        // Single-file preview auto-computes checksum details for small files.
        s.explorer.select(0, false, false);
        preview(&mut s);
        assert!(s.explorer.preview.is_some());
        assert!(matches!(s.explorer.preview_details, Some(FileDetailsState::Ready(_))));
        preview(&mut s);
        assert!(!s.explorer.preview_showing());

        // Selecting 2 files and pressing Space runs DirectLook diff.
        s.explorer.select(0, false, false);
        s.explorer.select(1, true, false);
        preview(&mut s);
        assert!(matches!(
            s.explorer.preview_diff,
            Some(DiffPreviewState::Ready(ref d)) if !d.identical && d.added == 1 && d.removed == 1
        ));
        assert!(s.explorer.diff_seq >= 1);

        // Tag alpha.txt red and filter with `tag:red`.
        shelf::set_tag(&mut s, &[a.to_string_lossy().into_owned()], Some("red"));
        s.explorer.filter = TextEdit::new("tag:red");
        poll(&mut s);
        assert_eq!(s.explorer.order.len(), 1);
        assert_eq!(s.explorer.entry(0).name.as_ref(), "alpha.txt");
    }
}
