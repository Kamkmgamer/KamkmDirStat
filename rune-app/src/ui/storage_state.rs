//! State and logic of the Storage view, ported from the Go app's `ui/storage.js`,
//! `ui/search.js` (the This scan part), `ui/open.js` and `ui/cleanup.js`.
//!
//! Each machine tab keeps a [`StorageWs`]: its scan results ([`ScanResults`]), the open
//! folder and its view, Back and Forward, the map, the Files (search) view and the Clean up
//! view. What the window shows once, whichever tab is selected, is in [`StorageUi`]: the
//! confirmation dialog, the toast and whether a delete is running.
//!
//! Slow work never runs on the UI thread: folder views, searches, scans, deletes, opening
//! files and clearing caches run on worker threads ([`bg`]) and come back through the app's
//! [`rune::AppHandle`]. Without a handle (headless tests and `--snap` scenes) the same work
//! runs inline, so tests see its result at once.

use crate::backend::cleanup::{
    self, CleanupEnv, CleanupOutcome, CleanupPlan, CleanupProgress, CleanupReport, check_removable_path,
};
use crate::backend::delete::{self, DeleteItem, DeleteJob, DeleteProgress, bin_name};
use crate::backend::dirview::{Entry, View};
use crate::backend::drives;
use crate::backend::open::{self, ConfirmKind, OpenAction, OpenStatus};
use crate::backend::scanner::{self, ScanError, ScanMode, ScanProgress};
use crate::backend::search::{KIND_FILTERS, Query, QueryResult, TYPE_LIMIT, TypeStat};
use crate::backend::tree::ScanTree;
use crate::backend::tree_store::scan_folder_ids;
use crate::format::{format_bytes, format_count};
use crate::ui::results::ScanResults;
use crate::ui::state::{AppState, MachineTab, MachineWorkspace, ViewTab};
use crate::ui::storage::insights;
use crate::ui::treemap::{RenderedTreemap, render_treemap};
use std::cmp::Ordering as CmpOrdering;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// How many results a search lists (`limit` of the Go page).
pub const SEARCH_LIMIT: usize = 1000;
/// How long typing must pause before the search runs.
pub const SEARCH_DEBOUNCE: Duration = Duration::from_millis(45);
/// How many extensions the extension list offers.
pub const EXT_CHOICES: usize = 80;
/// How long a toast stays, and an error toast.
const TOAST_SECS: u64 = 3500;
const TOAST_ERROR_SECS: u64 = 9000;

// -----------------------------------------------------------------------------------------
// State

/// The column the folder list is sorted by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortKey {
    Name,
    #[default]
    Size,
    Files,
}

/// What the search box searches: the scan, or every drive of this computer without a scan
/// ("All drives", Windows; see `drives_state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FindScope {
    #[default]
    Scan,
    Drives,
}

/// Whether "All drives" can be searched (Windows); [`start_search`] hands those queries to
/// `drives_state`.
pub fn drives_search_available() -> bool {
    crate::ui::drives_state::available()
}

/// A file or folder of the scan that a menu, a key or a dialog acts on, as `target` in the
/// Go page: the folder holding it and its name (files have no id of their own).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemRef {
    pub parent: usize,
    pub name: String,
    pub dir: bool,
    /// The folder id of a folder; 0 for a file.
    pub id: usize,
    pub size: u64,
    /// Whether "Show in its folder" is offered (it is not in the folder already shown).
    pub nav: bool,
}

/// A search result on screen, with the text it was searched for and how long it took.
#[derive(Debug, Clone)]
pub struct ShownSearch {
    pub result: QueryResult,
    pub text: String,
    pub ms: f64,
    pub scope: FindScope,
}

/// The Clean up view of a scan of this computer.
#[derive(Default)]
pub struct CleanView {
    /// Git, Docker and the Recycle Bin are being asked.
    pub finding: bool,
    pub report: Option<CleanupReport>,
    pub error: Option<String>,
    /// Items whose paths are listed.
    pub opened: HashSet<String>,
    /// Set while clearing.
    pub progress: Option<Arc<CleanupProgress>>,
    pub find_cancel: Arc<AtomicBool>,
    /// Docker is being started; its items come in when it answers.
    pub docker_starting: bool,
}

impl CleanView {
    pub fn busy(&self) -> bool {
        self.finding || self.progress.is_some()
    }
}

/// What a finished scan left beside its results.
#[derive(Default, Clone)]
pub struct ScanMeta {
    pub exclusions: String,
    /// The scanned folders, which deletes must stay inside.
    pub roots: Vec<String>,
    /// Clean up's plan, made from the tree before it moved to the store.
    pub plan: Option<CleanupPlan>,
    /// For the scan nodes Clean up may remove: the store folder holding each and its name.
    pub plan_nodes: Arc<HashMap<usize, (usize, String)>>,
    /// Demo data (scenes and tests): its paths look real, so nothing in it is ever opened,
    /// deleted or cleared on disk.
    pub demo: bool,
    /// When set, the Storage view displays the read-only contents of this local archive
    /// rather than a live filesystem scan.
    pub archive_path: Option<PathBuf>,
}

/// Refused for demo data, whose paths may name real files on this computer.
const DEMO_REFUSED: &str = "This is demo data, so nothing on this computer was changed.";

/// The placeholder shown in place of the folder list while there is no folder to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placeholder {
    pub text: String,
    /// False while scanning (a spinner and the scan's progress), true once it ended.
    pub done: bool,
}

/// The Storage state of one machine tab.
pub struct StorageWs {
    pub results: Option<Arc<ScanResults>>,
    pub meta: ScanMeta,
    pub view_id: usize,
    pub view: Option<Arc<View>>,
    /// Cached row indices into `view.entries` in the current `(sort_key, sort_desc)` order.
    pub sorted_order: Vec<usize>,
    /// Incremented whenever `view` or `sorted_order` changes (used as virtual list cache key).
    pub sorted_rev: u64,
    view_seq: u64,
    pub back: Vec<usize>,
    pub fwd: Vec<usize>,
    pub treemap: Option<RenderedTreemap>,
    /// True when theme/labels changed while this tab was inactive; re-rendered on activation.
    pub map_dirty: bool,
    map_render_seq: Arc<AtomicU64>,
    /// The map block under the pointer, and the pointer, in map points.
    pub map_hover: Option<usize>,
    pub map_pointer: (f32, f32),
    /// The list row under the pointer, outlined on the map: (is a folder, name).
    pub row_hover: Option<(bool, String)>,
    pub sort_key: SortKey,
    /// Largest first, or Z to A.
    pub sort_desc: bool,
    /// The selected row of the folder list, by name, for the keyboard and Delete.
    pub selected: Option<String>,
    /// The row "Show in its folder" points at, drawn highlighted.
    pub flash: Option<String>,
    /// A row to scroll into view on the next chance.
    pub pending_scroll: Option<String>,
    pub placeholder: Option<Placeholder>,
    pub scan_started: Option<Instant>,
    pub cancelling: bool,
    /// The footer line of the finished scan.
    pub footer: String,

    // Files view (search)
    pub files_mode: bool,
    pub scope: FindScope,
    /// The kind filter's query name: "all", "folders", "images"...
    pub kind: &'static str,
    /// "" (best match) or "size".
    pub find_sort: &'static str,
    /// The chosen extensions, without the dot.
    pub exts: Vec<String>,
    pub ext_open: bool,
    pub types: Vec<TypeStat>,
    pub types_loaded: bool,
    pub search: Option<ShownSearch>,
    pub search_error: Option<String>,
    /// A search is running and has taken long enough to say so.
    pub searching: bool,
    search_seq: Arc<AtomicU64>,
    search_cancel: Option<Arc<AtomicBool>>,
    /// The text last searched for, so typing is noticed.
    pub search_text: String,
    /// The selected result, by index.
    pub search_selected: Option<usize>,

    // Clean up
    pub clean: Option<CleanView>,
    pub(super) insights: insights::State,

    // Layout, in points, reported by the view.
    pub map_size: (u32, u32),
    pub storage_h: f32,

    /// The results are a server scan still running (streamed results shown as they grow):
    /// searching and clearing wait for its end.
    pub partial: bool,
}

impl Default for StorageWs {
    fn default() -> Self {
        Self {
            results: None,
            meta: ScanMeta::default(),
            view_id: 0,
            view: None,
            sorted_order: Vec::new(),
            sorted_rev: 0,
            view_seq: 0,
            back: Vec::new(),
            fwd: Vec::new(),
            treemap: None,
            map_dirty: false,
            map_render_seq: Arc::new(AtomicU64::new(0)),
            map_hover: None,
            map_pointer: (0.0, 0.0),
            row_hover: None,
            sort_key: SortKey::Size,
            sort_desc: true,
            selected: None,
            flash: None,
            pending_scroll: None,
            placeholder: None,
            scan_started: None,
            cancelling: false,
            footer: String::new(),
            files_mode: false,
            scope: FindScope::Scan,
            kind: "all",
            find_sort: "",
            exts: Vec::new(),
            ext_open: false,
            types: Vec::new(),
            types_loaded: false,
            search: None,
            search_error: None,
            searching: false,
            search_seq: Arc::new(AtomicU64::new(0)),
            search_cancel: None,
            search_text: String::new(),
            search_selected: None,
            clean: None,
            insights: insights::State::default(),
            map_size: (0, 0),
            storage_h: 0.0,
            partial: false,
        }
    }
}

impl StorageWs {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether a finished scan is shown.
    pub fn ready(&self) -> bool {
        self.results.is_some()
    }

    /// Whether the scan is of this computer.
    pub fn is_local(&self) -> bool {
        self.results.as_ref().is_some_and(|r| r.is_local())
    }

    /// The treemap's drawing size: the map's laid-out size once known.
    pub fn map_dims(&self) -> (u32, u32) {
        if self.map_size.0 >= 16 && self.map_size.1 >= 16 { self.map_size } else { (900, 340) }
    }

    pub fn clean_on(&self) -> bool {
        self.clean.is_some()
    }

    /// Recomputes `sorted_order` from the current `view`, `sort_key`, and `sort_desc`.
    pub fn rebuild_sort(&mut self) {
        let Some(v) = &self.view else {
            self.sorted_order.clear();
            self.sorted_rev = self.sorted_rev.wrapping_add(1);
            return;
        };
        let mut order: Vec<usize> = (0..v.entries.len()).collect();
        let entries = &v.entries;
        let key = self.sort_key;
        let desc = self.sort_desc;
        order.sort_by(|&ia, &ib| {
            let (a, b) = (&entries[ia], &entries[ib]);
            let o = match key {
                SortKey::Name => natural_cmp(&a.name, &b.name),
                SortKey::Size => a.size.cmp(&b.size),
                SortKey::Files => {
                    let f = |x: &Entry| if x.directory { x.files as i64 } else { -1 };
                    f(a).cmp(&f(b))
                }
            };
            let o = if desc { o.reverse() } else { o };
            o.then_with(|| b.size.cmp(&a.size))
        });
        self.sorted_order = order;
        self.sorted_rev = self.sorted_rev.wrapping_add(1);
    }

    /// The folder's entries in the list's order.
    pub fn sorted_entries(&self) -> Vec<Entry> {
        let Some(v) = &self.view else { return Vec::new() };
        if self.sorted_order.len() == v.entries.len() {
            return self.sorted_order.iter().map(|&i| v.entries[i].clone()).collect();
        }
        let mut e = v.entries.clone();
        let key = self.sort_key;
        let desc = self.sort_desc;
        e.sort_by(|a, b| {
            let o = match key {
                SortKey::Name => natural_cmp(&a.name, &b.name),
                SortKey::Size => a.size.cmp(&b.size),
                SortKey::Files => {
                    let f = |x: &Entry| if x.directory { x.files as i64 } else { -1 };
                    f(a).cmp(&f(b))
                }
            };
            let o = if desc { o.reverse() } else { o };
            o.then_with(|| b.size.cmp(&a.size))
        });
        e
    }

    /// The menu target for an entry of the folder shown.
    pub fn entry_ref(&self, e: &Entry) -> ItemRef {
        ItemRef {
            parent: self.view.as_ref().map_or(0, |v| v.id),
            name: e.name.clone(),
            dir: e.directory,
            id: e.id,
            size: e.size.max(0) as u64,
            nav: false,
        }
    }

    /// The selected row of the folder list.
    pub fn selected_ref(&self) -> Option<ItemRef> {
        let name = self.selected.as_ref()?;
        let v = self.view.as_ref()?;
        v.entries.iter().find(|e| &e.name == name).map(|e| self.entry_ref(e))
    }

    /// The selected search result.
    pub fn selected_hit_ref(&self) -> Option<ItemRef> {
        let i = self.search_selected?;
        let h = self.search.as_ref()?.result.hits.get(i)?;
        Some(ItemRef { parent: h.parent, name: h.name.clone(), dir: h.dir, id: h.id, size: h.size.max(0) as u64, nav: true })
    }

    /// The counter that numbers searches; a search whose number is no longer the latest is
    /// dropped.
    pub fn search_seq_handle(&self) -> Arc<AtomicU64> {
        self.search_seq.clone()
    }

    fn cancel_running_search(&mut self) {
        if let Some(cancel) = self.search_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    fn close_results(&mut self) {
        self.cancel_running_search();
        if let Some(r) = self.results.take() {
            r.close();
        }
    }
}

/// "Natural" order, as `localeCompare(…, {numeric: true, sensitivity: 'base'})`: case is
/// ignored and runs of digits compare by value.
pub fn natural_cmp(a: &str, b: &str) -> CmpOrdering {
    let (mut ai, mut bi) = (0usize, 0usize);
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    while ai < ab.len() && bi < bb.len() {
        let (ac, bc) = (ab[ai], bb[bi]);
        if ac.is_ascii_digit() && bc.is_ascii_digit() {
            let a_start = ai;
            while ai < ab.len() && ab[ai].is_ascii_digit() {
                ai += 1;
            }
            let b_start = bi;
            while bi < bb.len() && bb[bi].is_ascii_digit() {
                bi += 1;
            }
            let ta = a[a_start..ai].trim_start_matches('0');
            let tb = b[b_start..bi].trim_start_matches('0');
            let o = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
            if o != CmpOrdering::Equal {
                return o;
            }
        } else if ac < 0x80 && bc < 0x80 {
            let o = ac.to_ascii_lowercase().cmp(&bc.to_ascii_lowercase());
            if o != CmpOrdering::Equal {
                return o;
            }
            ai += 1;
            bi += 1;
        } else {
            let ca = a[ai..].chars().next().unwrap();
            let cb = b[bi..].chars().next().unwrap();
            let o = ca.to_lowercase().cmp(cb.to_lowercase());
            if o != CmpOrdering::Equal {
                return o;
            }
            ai += ca.len_utf8();
            bi += cb.len_utf8();
        }
    }
    (ai < ab.len()).cmp(&(bi < bb.len()))
}

/// What the confirmation dialog does when confirmed.
#[derive(Debug, Clone)]
pub enum PendingAction {
    RecycleLive(Vec<String>),
    TrashDuplicates { keeper:String, paths:Vec<String>, bytes:u64 },
    Delete { tab: MachineTab, item: ItemRef, permanent: bool },
    Run { path: String },
    /// Copy a server file to this computer and open it.
    Download { path: String, name: String },
    Clear { ids: Vec<String> },
    RestartAdmin,
    /// Set up (`install`) or remove the background indexer of every-drive search.
    SetupIndexer { install: bool },
}

/// A question asked before something that cannot be undone, as `confirmAction` in the Go
/// page: a title, a text, an optional detail box and the confirm button's label.
#[derive(Debug, Clone)]
pub struct StorageConfirm {
    pub title: String,
    pub text: String,
    pub detail: String,
    pub detail_label: String,
    pub ok: String,
    pub action: PendingAction,
}

/// What the toast's button does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastAction {
    StopCleanup,
    /// Stops copying a server file.
    CancelDownload,
}

/// A short message at the bottom of the Storage view, as `toast` in the Go page.
#[derive(Debug, Clone)]
pub struct Toast {
    pub seq: u64,
    pub text: String,
    pub error: bool,
    /// `None` without a bar, `Some(None)` for a bar without a known end.
    pub progress: Option<Option<f32>>,
    pub sub: Option<String>,
    pub action: Option<(String, ToastAction)>,
}

struct MapRenderReq {
    tab: MachineTab,
    seq: u64,
    seq_guard: Arc<AtomicU64>,
    view: Arc<View>,
    width: u32,
    height: u32,
    palette: crate::theme::Palette,
    labels: bool,
    sep: char,
}

struct MapRenderSlot {
    pending: std::sync::Mutex<Option<MapRenderReq>>,
    closed: AtomicBool,
    wake: std::sync::Condvar,
}

struct MapRenderWorker(Arc<MapRenderSlot>);

impl Drop for MapRenderWorker {
    fn drop(&mut self) {
        self.0.closed.store(true, Ordering::Release);
        self.0.wake.notify_all();
    }
}

/// Storage state shown once in the window, whichever machine tab is selected.
#[derive(Default)]
pub struct StorageUi {
    // Hold the session folder across scans. Dropping it removes temporary snapshots.
    session_scans: Arc<std::sync::OnceLock<Result<tempfile::TempDir, String>>>,
    pub confirm: Option<StorageConfirm>,
    pub toast: Option<Toast>,
    toast_seq: u64,
    pub deleting: bool,
    /// An Alt+click went back or forward, so the click itself does nothing.
    pub swallow_press: bool,
    /// Counts clicks on the map's files: a click opens the file's folder only once the time
    /// for a double-click (which opens the file) has passed.
    map_click_seq: u64,
    map_worker: Option<MapRenderWorker>,
}

/// A click on a map block: a folder opens; a file's folder opens after the double-click
/// time, unless a double-click opened the file meanwhile.
pub fn map_click(s: &mut AppState, leaf_dir: usize, is_file: bool) {
    s.storage_ui.map_click_seq += 1;
    if leaf_dir == sw(s).view_id {
        return;
    }
    let (Some(h), true) = (s.handle.clone(), is_file) else {
        go(s, leaf_dir);
        return;
    };
    let seq = s.storage_ui.map_click_seq;
    let tab = s.machine_tab;
    let _ = std::thread::Builder::new().name("map-click".into()).spawn(move || {
        std::thread::sleep(Duration::from_millis(260));
        h.update(move |s, _| {
            if s.storage_ui.map_click_seq == seq && s.machine_tab == tab {
                go(s, leaf_dir);
            }
        });
    });
}

/// A double-click on a map file opens it (and cancels the click's folder change).
pub fn map_double_click(s: &mut AppState, item: &ItemRef) {
    s.storage_ui.map_click_seq += 1;
    if !item.dir {
        open_item(s, item, OpenAction::Open, false);
    }
}

/// Takes the note that an Alt+click already went back or forward.
pub fn take_swallow(s: &mut AppState) -> bool {
    std::mem::take(&mut s.storage_ui.swallow_press)
}

/// Storage-specific Alt+click navigation. The window handles side buttons once.
pub fn nav_press(s: &mut AppState, button: rune::PointerButton, alt: bool) {
    use rune::PointerButton as B;
    s.storage_ui.swallow_press = false;
    if sw(s).view.is_none() {
        return;
    }
    match button {
        B::Primary if alt => {
            s.storage_ui.swallow_press = true;
            go_back(s);
        }
        B::Secondary if alt => {
            s.storage_ui.swallow_press = true;
            go_forward(s);
        }
        _ => {}
    }
}

// -----------------------------------------------------------------------------------------
// Plumbing

fn ws_of(s: &mut AppState, tab: MachineTab) -> &mut MachineWorkspace {
    match tab {
        MachineTab::Local => &mut s.local,
        MachineTab::Remote => &mut s.remote,
    }
}

/// The Storage state of the selected machine tab.
pub fn sw(s: &AppState) -> &StorageWs {
    &s.active_ws().storage
}

pub fn sw_mut(s: &mut AppState) -> &mut StorageWs {
    &mut s.active_ws_mut().storage
}

/// Runs `work` on a worker thread and `done` with its result on the UI thread. Without an
/// app handle (tests, scenes) both run here and now.
pub fn bg<T: Send + 'static>(
    s: &mut AppState,
    name: &str,
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(&mut AppState, T) + Send + 'static,
) {
    match s.handle.clone() {
        Some(h) => {
            let spawned = std::thread::Builder::new().name(name.to_string()).spawn(move || {
                let r = work();
                h.update(move |s, tx| {
                    done(s, r);
                    flush_scroll(s, tx);
                });
            });
            if let Err(e) = spawned {
                toast_error(s, e.to_string());
            }
        }
        None => {
            let r = work();
            done(s, r);
        }
    }
}

/// Scrolls the row a view change asked for into view.
pub fn flush_scroll(s: &mut AppState, tx: &mut rune::Tx) {
    if let Some(key) = sw_mut(s).pending_scroll.take() {
        tx.scroll_into_view(key);
    }
}

/// The key of a folder list row.
pub fn row_key(name: &str) -> String {
    format!("row:{name}")
}

/// The key of a search result row.
pub fn hit_key(i: usize) -> String {
    format!("hit:{i}")
}

// -----------------------------------------------------------------------------------------
// Toasts

fn show_toast(s: &mut AppState, mut t: Toast, stay: bool) {
    s.storage_ui.toast_seq += 1;
    let seq = s.storage_ui.toast_seq;
    t.seq = seq;
    let error = t.error;
    s.storage_ui.toast = Some(t);
    if stay {
        return;
    }
    if let Some(h) = s.handle.clone() {
        let ms = if error { TOAST_ERROR_SECS } else { TOAST_SECS };
        let _ = std::thread::Builder::new().name("toast-timer".into()).spawn(move || {
            std::thread::sleep(Duration::from_millis(ms));
            h.update(move |s, _| {
                if s.storage_ui.toast.as_ref().is_some_and(|t| t.seq == seq) {
                    s.storage_ui.toast = None;
                }
            });
        });
    }
}

/// A short message that goes after a few seconds.
pub fn toast(s: &mut AppState, text: impl Into<String>) {
    show_toast(s, Toast { seq: 0, text: text.into(), error: false, progress: None, sub: None, action: None }, false);
}

/// An error message that stays a little longer.
pub fn toast_error(s: &mut AppState, text: impl Into<String>) {
    show_toast(s, Toast { seq: 0, text: text.into(), error: true, progress: None, sub: None, action: None }, false);
}

pub(crate) fn toast_busy(s: &mut AppState, text: String, progress: Option<f32>, sub: Option<String>, action: Option<(String, ToastAction)>) {
    show_toast(s, Toast { seq: 0, text, error: false, progress: Some(progress), sub, action }, true);
}

pub fn hide_toast(s: &mut AppState) {
    s.storage_ui.toast = None;
}

/// Runs the toast's button.
pub fn toast_act(s: &mut AppState, a: ToastAction) {
    match a {
        ToastAction::StopCleanup => clean_stop(s),
        ToastAction::CancelDownload => crate::ui::server_state::cancel_download(s),
    }
}

// -----------------------------------------------------------------------------------------
// Folder views and navigation

/// Loads the view of the open folder of the selected tab and redraws the map.
pub fn refresh(s: &mut AppState) {
    let tab = s.machine_tab;
    refresh_tab(s, tab);
}

pub(crate) fn refresh_tab(s: &mut AppState, tab: MachineTab) {
    let palette = s.current_palette();
    let labels = s.settings.map_labels;
    let st = &mut ws_of(s, tab).storage;
    let Some(results) = st.results.clone() else { return };
    st.view_seq += 1;
    let (seq, id) = (st.view_seq, st.view_id);
    let (w, h) = st.map_dims();
    let sep = results.separator();
    // Render the cushion treemap on the worker thread alongside building the view so folder
    // navigation never stalls the UI thread.
    bg(
        s,
        "storage-view",
        move || {
            let view = results.view(id)?;
            let treemap = render_treemap(&view, w, h, palette, labels, sep);
            Ok::<_, String>((view, treemap, (w, h), palette.dark, labels))
        },
        move |s, res| apply_view(s, tab, seq, id, res),
    );
}

fn apply_view(
    s: &mut AppState,
    tab: MachineTab,
    seq: u64,
    id: usize,
    res: Result<(View, RenderedTreemap, (u32, u32), bool, bool), String>,
) {
    let cur_dark = s.current_palette().dark;
    let cur_labels = s.settings.map_labels;
    let st = &mut ws_of(s, tab).storage;
    if st.view_seq != seq || st.results.is_none() {
        return;
    }
    match res {
        Ok((v, tm, rendered_dims, rendered_dark, rendered_labels)) => {
            if st.selected.as_ref().is_some_and(|n| !v.entries.iter().any(|e| &e.name == n)) {
                st.selected = None;
            }
            st.treemap = Some(tm);
            st.map_render_seq.fetch_add(1, Ordering::Relaxed);
            st.map_dirty = false;
            st.map_hover = None;
            if let Some(f) = &st.flash
                && v.entries.iter().any(|e| &e.name == f)
            {
                st.pending_scroll = Some(row_key(f));
            }
            let cur_dims = st.map_dims();
            st.view = Some(Arc::new(v));
            st.rebuild_sort();
            if cur_dims != rendered_dims || cur_dark != rendered_dark || cur_labels != rendered_labels {
                if s.machine_tab == tab {
                    rerender_tab(s, tab);
                } else {
                    ws_of(s, tab).storage.map_dirty = true;
                }
            }
        }
        Err(e) => {
            // The folder is gone (deleted, say): fall back to the top of the scan.
            if id != 0 {
                st.view_id = 0;
                refresh_tab(s, tab);
            } else {
                toast_error(s, e);
            }
        }
    }
}

fn rerender_tab(s: &mut AppState, tab: MachineTab) {
    let palette = s.current_palette();
    let labels = s.settings.map_labels;
    let handle = s.handle.clone();
    let st = &mut ws_of(s, tab).storage;
    st.map_dirty = false;
    let (Some(v), Some(r)) = (&st.view, &st.results) else {
        return;
    };
    let (w, h) = st.map_dims();
    let sep = r.separator();
    let seq = st.map_render_seq.fetch_add(1, Ordering::Relaxed) + 1;
    let Some(handle) = handle else {
        // Headless tests & scenes: render synchronously so assertions see the new map immediately.
        st.treemap = Some(render_treemap(v, w, h, palette, labels, sep));
        st.map_hover = None;
        return;
    };
    let seq_guard = st.map_render_seq.clone();
    let view_clone = Arc::clone(v);
    let slot = if let Some(worker) = &s.storage_ui.map_worker {
        worker.0.clone()
    } else {
        let slot = Arc::new(MapRenderSlot {
            pending: std::sync::Mutex::new(None),
            closed: AtomicBool::new(false),
            wake: std::sync::Condvar::new(),
        });
        let worker_slot = slot.clone();
        let _ = std::thread::Builder::new()
            .name("treemap-render".into())
            .spawn(move || {
                loop {
                    let req = {
                        let mut g = worker_slot.pending.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if worker_slot.closed.load(Ordering::Acquire) {
                                return;
                            }
                            if let Some(req) = g.take() {
                                break req;
                            }
                            g = worker_slot.wake.wait(g).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    if req.seq_guard.load(Ordering::Relaxed) != req.seq {
                        continue;
                    }
                    let rendered = render_treemap(
                        &req.view,
                        req.width,
                        req.height,
                        req.palette,
                        req.labels,
                        req.sep,
                    );
                    if req.seq_guard.load(Ordering::Relaxed) != req.seq {
                        continue;
                    }
                    let req_tab = req.tab;
                    let req_seq = req.seq;
                    handle.update(move |s, _| {
                        let st = &mut ws_of(s, req_tab).storage;
                        if st.map_render_seq.load(Ordering::Relaxed) == req_seq {
                            st.treemap = Some(rendered);
                            st.map_hover = None;
                        }
                    });
                }
            });
        s.storage_ui.map_worker = Some(MapRenderWorker(slot.clone()));
        slot
    };
    *slot.pending.lock().unwrap_or_else(|e| e.into_inner()) = Some(MapRenderReq {
        tab,
        seq,
        seq_guard,
        view: view_clone,
        width: w,
        height: h,
        palette,
        labels,
        sep,
    });
    slot.wake.notify_one();
}

/// Redraws only the active tab's map (e.g., on canvas resize/splitter drag).
pub fn rerender_active_map(s: &mut AppState) {
    let tab = s.machine_tab;
    rerender_tab(s, tab);
}

/// Redraws the active tab's map if it was marked dirty while hidden.
pub fn ensure_active_map(s: &mut AppState) {
    let tab = s.machine_tab;
    if ws_of(s, tab).storage.map_dirty {
        rerender_tab(s, tab);
    }
}

/// Redraws the active tab's map and marks the inactive tab dirty (rendering both immediately
/// in headless tests), as after a change of palette or labels.
pub fn rerender_maps(s: &mut AppState) {
    let active = s.machine_tab;
    let other = if active == MachineTab::Local { MachineTab::Remote } else { MachineTab::Local };
    rerender_tab(s, active);
    if s.handle.is_none() {
        rerender_tab(s, other);
    } else if ws_of(s, other).storage.view.is_some() {
        ws_of(s, other).storage.map_dirty = true;
    }
}

/// Opens a folder. Folders opened by the user are remembered for Back and Forward.
pub fn go(s: &mut AppState, id: usize) {
    let st = sw_mut(s);
    if st.results.is_none() {
        return;
    }
    if st.view.is_some() && id != st.view_id {
        st.back.push(st.view_id);
        if st.back.len() > 200 {
            st.back.remove(0);
        }
        st.fwd.clear();
    }
    st.view_id = id;
    st.row_hover = None;
    refresh(s);
}

fn go_history(s: &mut AppState, id: usize) {
    sw_mut(s).view_id = id;
    sw_mut(s).row_hover = None;
    refresh(s);
}

pub fn go_back(s: &mut AppState) {
    let st = sw_mut(s);
    if st.view.is_none() {
        return;
    }
    if let Some(prev) = st.back.pop() {
        st.fwd.push(st.view_id);
        go_history(s, prev);
    }
}

pub fn go_forward(s: &mut AppState) {
    let st = sw_mut(s);
    if st.view.is_none() {
        return;
    }
    if let Some(next) = st.fwd.pop() {
        st.back.push(st.view_id);
        go_history(s, next);
    }
}

pub fn go_up(s: &mut AppState) {
    let parent = sw(s).view.as_ref().filter(|v| v.trail.len() > 1).map(|v| v.trail[v.trail.len() - 2].id);
    if let Some(p) = parent {
        go(s, p);
    }
}

/// Clicking a column heading: the same column again turns the order around.
pub fn sort_by(s: &mut AppState, key: SortKey) {
    let st = sw_mut(s);
    if st.sort_key == key {
        st.sort_desc = !st.sort_desc;
    } else {
        st.sort_key = key;
        st.sort_desc = key != SortKey::Name;
    }
    st.rebuild_sort();
}

/// Moves the selection of the folder list or the search results by `delta` rows.
pub fn move_selection(s: &mut AppState, delta: i32) -> Option<String> {
    let st = sw_mut(s);
    if st.files_mode {
        let n = st.search.as_ref().map_or(0, |r| r.result.hits.len());
        if n == 0 {
            return None;
        }
        let i = match st.search_selected {
            None => 0,
            Some(i) => (i as i64 + delta as i64).clamp(0, n as i64 - 1) as usize,
        };
        st.search_selected = Some(i);
        return Some(hit_key(i));
    }
    let Some(v) = &st.view else { return None };
    if v.entries.is_empty() {
        return None;
    }
    if st.sorted_order.len() != v.entries.len() {
        st.rebuild_sort();
    }
    let v = st.view.as_ref()?;
    let n = st.sorted_order.len();
    let cur = st
        .selected
        .as_deref()
        .and_then(|name| st.sorted_order.iter().position(|&idx| v.entries[idx].name == name));
    let i = match cur {
        None => 0,
        Some(i) => (i as i64 + delta as i64).clamp(0, n as i64 - 1) as usize,
    };
    let picked = v.entries[st.sorted_order[i]].name.clone();
    st.selected = Some(picked.clone());
    st.flash = None;
    Some(row_key(&picked))
}

/// Enter on a row: a folder opens, a file opens with its program.
pub fn activate(s: &mut AppState, item: &ItemRef) {
    if item.dir {
        exit_files(s);
        go(s, item.id);
    } else {
        open_item(s, item, OpenAction::Open, false);
    }
}

// -----------------------------------------------------------------------------------------
// Scanning this computer

/// The text the progress shows while scanning, as the Go page's status line: two lines and
/// the share done (`None` when the size to read is unknown).
pub fn scan_status_text(p: &scanner::ProgressSnapshot, cancelling: bool) -> (String, Option<u32>) {
    let pc = (p.expected_bytes > 0).then(|| ((100 * p.bytes) / p.expected_bytes).min(99) as u32);
    let text = if cancelling {
        "Cancelling…".to_string()
    } else if p.files > 0 || p.dirs > 0 {
        format!(
            "Scanning{}\n{} files · {}",
            pc.map_or("…".to_string(), |pc| format!(" · {pc}%")),
            format_count(p.files),
            format_bytes(p.bytes)
        )
    } else {
        "Starting…".to_string()
    };
    (text, pc)
}

/// The detail under the spinner while scanning.
pub fn scan_detail_text(p: &scanner::ProgressSnapshot) -> String {
    if p.files == 0 && p.dirs == 0 {
        return String::new();
    }
    let pc = (p.expected_bytes > 0).then(|| ((100 * p.bytes) / p.expected_bytes).min(99));
    format!(
        "{} files · {} folders · {}{}",
        format_count(p.files),
        format_count(p.dirs),
        format_bytes(p.bytes),
        pc.map_or(String::new(), |pc| format!(" · about {pc}%"))
    )
}

/// "This pc", lower-cased as the Go page writes it in sentences.
pub fn local_name_lower() -> String {
    scanner::local_root_name().to_lowercase()
}

fn took_text(secs: f64) -> String {
    if secs <= 0.0 {
        String::new()
    } else if secs < 10.0 {
        format!(" in {secs:.1} s")
    } else {
        format!(" in {} s", secs.round() as u64)
    }
}

/// Everything a finished local scan hands to the UI thread.
struct LocalScanDone {
    results: ScanResults,
    meta: ScanMeta,
    files: u64,
    size: i64,
    mode: ScanMode,
    error_count: usize,
    errors: Vec<String>,
    notes: Vec<String>,
    tree: ScanTree,
    secs: f64,
}

/// Moves a finished scan into its results, and keeps what Clean up and deletes need.
fn keep_scan(tree: &ScanTree, roots: Vec<String>, demo_dir: Option<PathBuf>) -> Result<(ScanResults, ScanMeta), String> {
    let plan = if tree.is_local { cleanup::plan_cleanup(tree, &CleanupEnv::system()).ok() } else { None };
    let mut plan_nodes = HashMap::new();
    if let Some(plan) = &plan {
        let ids = scan_folder_ids(tree);
        let mut note = |node: usize| {
            if node < tree.len()
                && let Some(p) = tree.parent(node)
                && let Some(&fid) = ids.get(p)
                && fid != u32::MAX
            {
                plan_nodes.insert(node, (fid as usize, tree.name(node).to_string()));
            }
        };
        for item in &plan.entries {
            for t in &item.targets {
                if let Some(id) = t.node_id {
                    note(id);
                }
                for (id, _) in &t.children {
                    note(*id);
                }
            }
        }
    }
    let demo = demo_dir.is_some();
    let results = match demo_dir {
        Some(d) => ScanResults::store_in(tree, &d)?,
        None => ScanResults::store(tree)?,
    };
    Ok((
        results,
        ScanMeta { exclusions: String::new(), roots, plan, plan_nodes: Arc::new(plan_nodes), demo, archive_path: None },
    ))
}

/// Starts a scan of the drives ticked in the sidebar, or of the folder typed there.
pub fn start_local_scan(s: &mut AppState) {
    if s.local.scanning || s.storage_ui.deleting || s.local.storage.clean.as_ref().is_some_and(CleanView::busy) {
        return;
    }
    let folder = s.local_folder_edit.text.trim().to_string();
    let paths: Vec<PathBuf> = if !folder.is_empty() {
        vec![PathBuf::from(folder)]
    } else {
        s.drives.iter().filter(|d| d.selected).map(|d| PathBuf::from(&d.path)).collect()
    };
    if paths.is_empty() {
        s.local.scan_error = Some("Choose at least one drive, or enter a folder.".into());
        return;
    }
    let exclusions = s.settings.storage_tools.exclusions.clone();
    let progress = match ScanProgress::filtered(&exclusions) {
        Ok(progress) => Arc::new(progress),
        Err(e) => {
            s.local.scan_error = Some(e);
            return;
        }
    };
    s.tools.reset_scan();
    // A new scan replaces the results of the last one.
    let st = &mut s.local.storage;
    st.close_results();
    let keep_sort = (st.sort_key, st.sort_desc);
    *st = StorageWs::new();
    (st.sort_key, st.sort_desc) = keep_sort;
    st.placeholder = Some(Placeholder { text: format!("Scanning {}…", local_name_lower()), done: false });
    st.scan_started = Some(Instant::now());
    s.search_edit = rune::TextEdit::default();

    s.local.scanning = true;
    s.local.scan_error = None;
    s.local.scan_status = "Starting the scan…".into();
    s.local.scan_progress = Some(progress.clone());
    s.active_tab = ViewTab::Storage;

    // The progress line is redrawn from the shared counters while the scan runs.
    if let Some(h) = s.handle.clone() {
        let prog = progress.clone();
        let _ = std::thread::Builder::new().name("scan-progress".into()).spawn(move || {
            while !prog.done.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(250));
                h.update(|_, _| {});
            }
        });
    }
    let started = Instant::now();
    let prog = progress.clone();
    bg(
        s,
        "local-scanner",
        move || -> Result<LocalScanDone, ScanError> {
            let r = scanner::scan_local(&paths, &prog)?;
            let files = r.tree.files(r.tree.root) as u64;
            let size = r.tree.size(r.tree.root).min(i64::MAX as u64) as i64;
            let (mode, error_count, errors, notes, roots) = (r.mode, r.error_count, r.errors, r.notes, r.roots);
            let (results, mut meta) = keep_scan(&r.tree, roots, None).map_err(ScanError::Invalid)?;
            meta.exclusions = exclusions;
            if !meta.exclusions.is_empty() {
                meta.plan = None;
            }
            if prog.is_cancelled() {
                results.close();
                return Err(ScanError::Cancelled);
            }
            Ok(LocalScanDone { results, meta, files, size, mode, error_count, errors, notes, tree: r.tree, secs: started.elapsed().as_secs_f64() })
        },
        move |s, res| finish_local_scan(s, &progress, res),
    );
}

/// Reuse every other folder from the disk cache. A failed or cancelled refresh
/// must leave the original scan intact.
pub(super) fn rescan_folder(s: &mut AppState) {
    let ws = &s.local.storage;
    if s.local.scanning
        || ws.meta.demo
        || ws.meta.archive_path.is_some()
        || ws.view_id == 0
        || s.storage_ui.deleting
        || ws.clean.is_some()
        || ws.insights.preparing.is_some()
    {
        return;
    }
    let Some(results) = ws.results.clone() else { return };
    let target = ws.view_id;
    let roots = ws.meta.roots.clone();
    let exclusions = ws.meta.exclusions.clone();
    let Ok(progress) = ScanProgress::filtered(&exclusions) else { return };
    let progress = Arc::new(progress);
    let work = progress.clone();
    s.tools.reset_scan();
    s.local.scanning = true;
    s.local.scan_progress = Some(progress.clone());
    s.local.scan_status = "Refreshing selected folder…".into();
    let started = Instant::now();
    bg(
        s,
        "rescan-folder",
        move || -> Result<LocalScanDone, String> {
            let ScanResults::Stored(store) = &*results else {
                return Err("Local folder required.".into());
            };
            let path = store.path(target)?;
            if !roots.contains(&path) {
                check_removable_path(&roots, &path)?;
            }
            let r = scanner::scan_local(&[path], &work).map_err(|e| e.to_string())?;
            let mut tree = store.splice(target, &r.tree, &work.cancelled)?;
            tree.source_note = r.mode.footer_note();
            let files = tree.files(tree.root) as u64;
            let size = tree.size(tree.root) as i64;
            let (results, mut meta) = keep_scan(&tree, roots, None)?;
            meta.exclusions = exclusions;
            if !meta.exclusions.is_empty() {
                meta.plan = None;
            }
            Ok(LocalScanDone {
                results,
                meta,
                files,
                size,
                mode: r.mode,
                error_count: r.error_count,
                errors: r.errors,
                notes: vec![
                    "Only the selected folder was refreshed. Other folders retain their previous sizes.".into(),
                ],
                tree,
                secs: started.elapsed().as_secs_f64(),
            })
        },
        move |s, result| {
            if !s.local.scan_progress.as_ref().is_some_and(|p| Arc::ptr_eq(p, &progress)) {
                return;
            }
            match result {
                Ok(done) if !progress.is_cancelled() => {
                    let st = &mut s.local.storage;
                    st.close_results();
                    *st = StorageWs::new();
                    finish_local_scan(s, &progress, Ok(done));
                }
                other => {
                    s.local.scanning = false;
                    s.local.scan_progress = None;
                    s.local.storage.cancelling = false;
                    s.local.scan_status = other.err().unwrap_or_else(|| "Refresh cancelled.".into());
                }
            }
        },
    );
}

fn finish_local_scan(s: &mut AppState, progress: &Arc<ScanProgress>, res: Result<LocalScanDone, ScanError>) {
    // A scan replaced by a newer one, or one whose results were cleared, changes nothing.
    if !s.local.scan_progress.as_ref().is_some_and(|p| Arc::ptr_eq(p, progress)) {
        if let Ok(done) = res {
            let _ = std::thread::Builder::new()
                .name("scan-drop".into())
                .spawn(move || {
                    done.results.close();
                    drop(done);
                });
        }
        return;
    }
    s.local.scanning = false;
    s.local.scan_progress = None;
    let st = &mut s.local.storage;
    st.cancelling = false;
    st.scan_started = None;
    match res {
        Ok(done) => {
            st.results = Some(Arc::new(done.results));
            st.meta = done.meta;
            st.placeholder = None;
            st.view_id = 0;
            let mut foot = format!("{} files · {} {}", format_count(done.files as usize), format_bytes(done.size.max(0) as u64), done.mode.footer_note());
            if !done.errors.is_empty() {
                foot.push_str(" · ");
                foot.push_str(&done.errors.iter().take(2).cloned().collect::<Vec<_>>().join("; "));
            }
            foot.push_str(" · kept on disk to save memory");
            st.footer = foot;
            let took = took_text(done.secs);
            let mut status = if done.error_count > 0 {
                format!("Scan finished{took}. {} paths could not be read.", format_count(done.error_count))
            } else {
                format!("Scan complete{took}.")
            };
            for n in &done.notes {
                status.push('\n');
                status.push_str(n);
            }
            s.local.scan_status = status;
            s.local.scan_error = None;
            refresh_tab(s, MachineTab::Local);
            // Make the map usable before compressing large scans. The worker
            // also drops the scan tree off the UI thread once it is done.
            let temporary = (!s.settings.keep_scan_history).then(|| s.storage_ui.session_scans.clone());
            let mut roots = s.local.storage.meta.roots.clone();
            let exclusions = &s.local.storage.meta.exclusions;
            if !exclusions.is_empty() {
                roots.push(format!("\0filter={exclusions}"));
            }
            let cancel = Arc::new(AtomicBool::new(false));
            s.local.storage.insights.preparing = Some(cancel.clone());
            let work = cancel.clone();
            bg(s, "scan-snapshot", move || {
                insights::capture(&done.tree, &roots, done.error_count, &work, temporary.as_deref())
            }, move |s, result| {
                let state = &mut s.local.storage.insights;
                if state.preparing.as_ref().is_some_and(|active| Arc::ptr_eq(active, &cancel)) {
                    *state = result;
                }
            });
        }
        Err(ScanError::Cancelled) => {
            st.placeholder = Some(Placeholder { text: "No results.".into(), done: true });
            s.local.scan_status = "Scan cancelled.".into();
        }
        Err(ScanError::Invalid(e)) => {
            st.placeholder = Some(Placeholder { text: "No results.".into(), done: true });
            s.local.scan_status.clear();
            s.local.scan_error = Some(e);
        }
    }
}

/// Cancels the scan of the selected tab. The scan stops promptly and says so.
pub fn cancel_scan(s: &mut AppState) {
    if s.machine_tab == MachineTab::Local {
        if let Some(p) = &s.local.scan_progress {
            p.cancel();
            s.local.storage.cancelling = true;
            s.local.scan_status = "Cancelling scan…".into();
        }
        return;
    }
    crate::ui::server_state::cancel_scan(s);
}

/// Closes the results of the selected tab and frees their memory and cache files.
pub fn clear_results(s: &mut AppState) {
    if s.machine_tab == MachineTab::Local {
        if s.local.scanning {
            return;
        }
        s.tools.reset_scan();
    }
    if s.machine_tab == MachineTab::Remote {
        // The report kept on the server is closed too.
        if let Err(e) = crate::ui::server_state::clear_results(s) {
            toast_error(s, e);
            return;
        }
    }
    let st = sw_mut(s);
    st.close_results();
    let keep_sort = (st.sort_key, st.sort_desc);
    *st = StorageWs::new();
    (st.sort_key, st.sort_desc) = keep_sort;
    st.placeholder = Some(Placeholder { text: "Results cleared. Their memory was released; scan again to see them.".into(), done: true });
    s.search_edit = rune::TextEdit::default();
    let ws = s.active_ws_mut();
    ws.scan_status = "Results cleared.".into();
    ws.scan_error = None;
}

/// Shows a finished scan tree (the SSH scan and demo data): it moves into a store and its
/// top folder opens.
pub fn set_tree(s: &mut AppState, tab: MachineTab, tree: ScanTree, demo_dir: Option<PathBuf>) {
    let files = tree.files(tree.root);
    let size = tree.size(tree.root);
    let note = tree.source_note.clone();
    let roots = cleanup::scan_roots(&tree);
    let local = tree.is_local;
    match keep_scan(&tree, roots, demo_dir) {
        Ok((results, meta)) => {
            let st = &mut ws_of(s, tab).storage;
            st.close_results();
            let keep = (st.sort_key, st.sort_desc, st.map_size, st.storage_h);
            *st = StorageWs::new();
            (st.sort_key, st.sort_desc, st.map_size, st.storage_h) = keep;
            st.results = Some(Arc::new(results));
            st.meta = meta;
            let how = if !note.is_empty() && note != "Demo scan" {
                note
            } else if local {
                ScanMode::Local.footer_note()
            } else {
                "on disk · aggregated on the server".to_string()
            };
            st.footer = format!("{} files · {} {how}", format_count(files), format_bytes(size));
            refresh_tab(s, tab);
        }
        Err(e) => ws_of(s, tab).scan_error = Some(e),
    }
}

/// Builds a read-only Storage treemap from an inspected local archive and switches to Storage.
pub fn open_archive_treemap(
    s: &mut AppState,
    info: Arc<crate::backend::archive::ArchiveInfo>,
) {
    if s.local.scanning {
        toast(s, "Wait for the current scan to finish before inspecting an archive.");
        return;
    }
    s.tools.reset_scan();
    let archive_path = info.path.clone();
    s.machine_tab = MachineTab::Local;
    s.set_tab(ViewTab::Storage);
    bg(
        s,
        "archive-treemap",
        move || {
            let tree = info.to_scan_tree();
            let files = tree.files(tree.root);
            let size = tree.size(tree.root);
            let note = tree.source_note.clone();
            let (results, mut meta) = keep_scan(&tree, Vec::new(), None)?;
            meta.archive_path = Some(archive_path);
            Ok::<_, String>((results, meta, files, size, note))
        },
        move |s, res| match res {
            Ok((results, meta, files, size, note)) => {
                let st = &mut s.local.storage;
                st.close_results();
                let keep = (st.sort_key, st.sort_desc, st.map_size, st.storage_h);
                *st = StorageWs::new();
                (st.sort_key, st.sort_desc, st.map_size, st.storage_h) = keep;
                st.results = Some(Arc::new(results));
                st.meta = meta;
                st.footer = format!(
                    "{} files · {} · {note}",
                    format_count(files),
                    format_bytes(size)
                );
                refresh_tab(s, MachineTab::Local);
            }
            Err(err) => toast_error(s, err),
        },
    );
}

/// The footer line of the selected tab, as the Go page's footer.
pub fn footer(s: &AppState) -> String {
    let ws = s.active_ws();
    if ws.scanning {
        return "Scanning…".to_string();
    }
    ws.storage.footer.clone()
}

/// Asks before restarting as administrator, as the Go page does.
pub fn ask_restart_admin(s: &mut AppState) {
    let ready = s.local.storage.ready() || s.remote.storage.ready();
    s.storage_ui.confirm = Some(StorageConfirm {
        title: "Restart as administrator?".into(),
        text: format!(
            "The app starts again with administrator rights, so scans of whole NTFS drives read the file table of the drive directly, which takes seconds instead of minutes. It also counts folders closed to your account.{}",
            if ready { " The scan results in this window are closed." } else { "" }
        ),
        detail: String::new(),
        detail_label: String::new(),
        ok: "Restart".into(),
        action: PendingAction::RestartAdmin,
    });
}

fn restart_admin(s: &mut AppState) {
    bg(s, "restart-admin", drives::launch_elevated, |s, res| match res {
        Ok(()) => {
            // The new window takes over: this one's results close with it, and the drive
            // indexes, monitors, history and tray icon are put away first.
            s.local.storage.close_results();
            s.remote.storage.close_results();
            crate::shell::shutdown(s);
            std::process::exit(0);
        }
        Err(e) => toast_error(s, e),
    });
}

// -----------------------------------------------------------------------------------------
// Search (the Files view)

/// Whether the search box is offered: once a scan is shown (or every drive can be searched).
pub fn find_available(s: &AppState) -> bool {
    (sw(s).ready() && !sw(s).partial) || drives_search_available()
}

/// Shows the Files view in place of the folder list and searches.
pub fn enter_files(s: &mut AppState) {
    if !find_available(s) {
        return;
    }
    insights::exit(s);
    let st = sw_mut(s);
    if st.files_mode {
        return;
    }
    st.clean = None;
    if !st.ready() {
        st.scope = FindScope::Drives;
    }
    st.files_mode = true;
    st.ext_open = false;
    start_search(s);
}

/// Back to the folder list.
pub fn exit_files(s: &mut AppState) {
    let st = sw_mut(s);
    if !st.files_mode {
        return;
    }
    st.files_mode = false;
    st.ext_open = false;
    st.searching = false;
    st.cancel_running_search();
    st.search_seq.fetch_add(1, Ordering::Relaxed);
}

/// Esc in the search box: clears the text first, then closes the Files view.
pub fn escape_search(s: &mut AppState) -> bool {
    if sw(s).insights.open {
        insights::exit(s);
        return true;
    }
    if sw(s).ext_open {
        sw_mut(s).ext_open = false;
        return true;
    }
    if !sw(s).files_mode {
        return false;
    }
    if !s.search_edit.text.is_empty() {
        s.search_edit = rune::TextEdit::default();
        sw_mut(s).search_text.clear();
        start_search(s);
    } else {
        exit_files(s);
    }
    true
}

/// Called after every handler: notices typing in the search box and searches after a
/// short pause.
pub fn poll(s: &mut AppState) -> bool {
    let text = s.search_edit.text.clone();
    if text == sw(s).search_text {
        return false;
    }
    sw_mut(s).search_text = text;
    if !find_available(s) {
        return false;
    }
    if !sw(s).files_mode {
        enter_files(s);
    } else {
        schedule_search(s);
    }
    true
}

/// Searches after [`SEARCH_DEBOUNCE`] unless another key comes first.
pub fn schedule_search(s: &mut AppState) {
    if s.handle.is_none() {
        start_search(s);
        return;
    }
    let st = sw_mut(s);
    st.cancel_running_search();
    let seq = st.search_seq.fetch_add(1, Ordering::Relaxed) + 1;
    let seqs = st.search_seq.clone();
    let tab = s.machine_tab;
    let h = s.handle.clone().expect("handle");
    let _ = std::thread::Builder::new().name("search-debounce".into()).spawn(move || {
        std::thread::sleep(SEARCH_DEBOUNCE);
        if seqs.load(Ordering::Relaxed) == seq {
            h.update(move |s, _| {
                if s.machine_tab == tab && sw(s).search_seq.load(Ordering::Relaxed) == seq {
                    start_search(s);
                }
            });
        }
    });
}

/// The query the Files view runs now.
pub fn current_query(s: &AppState) -> Query {
    let st = sw(s);
    let text = s.search_edit.text.trim().to_string();
    let sort = if text.is_empty() { "size" } else { st.find_sort };
    Query {
        text,
        kind: st.kind.to_string(),
        exts: st.exts.clone(),
        sort: sort.to_string(),
        limit: SEARCH_LIMIT,
        types: !st.types_loaded,
        scope: if st.scope == FindScope::Drives { "drives".into() } else { String::new() },
    }
}

/// Runs the search on a worker thread; the newest search wins.
pub fn start_search(s: &mut AppState) {
    if !sw(s).files_mode {
        return;
    }
    let q = current_query(s);
    let tab = s.machine_tab;
    let st = sw_mut(s);
    st.cancel_running_search();
    let seq = st.search_seq.fetch_add(1, Ordering::Relaxed) + 1;
    let drives = st.scope == FindScope::Drives && drives_search_available();
    let results = st.results.clone();
    if results.is_none() && !drives {
        st.search = None;
        return;
    }
    let seqs = st.search_seq.clone();
    // "Searching…" appears only when a search takes a while.
    if let Some(h) = s.handle.clone() {
        let seqs2 = seqs.clone();
        let _ = std::thread::Builder::new().name("search-wait".into()).spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            if seqs2.load(Ordering::Relaxed) == seq {
                h.update(move |s, _| {
                    let st = &mut ws_of(s, tab).storage;
                    if st.search_seq.load(Ordering::Relaxed) == seq {
                        st.searching = true;
                    }
                });
            }
        });
    }
    let Some(results) = results.filter(|_| !drives) else {
        crate::ui::drives_state::start_search(s, q, tab, seq, seqs);
        return;
    };
    let text = q.text.clone();
    if matches!(*results, ScanResults::Remote(_)) {
        // A server scan is searched through its machine, one query at a time.
        crate::ui::server_state::search(s, q, move |s, res, types, ms| apply_search(s, tab, seq, text, res, types, ms));
        return;
    }
    let cancel = Arc::new(AtomicBool::new(false));
    sw_mut(s).search_cancel = Some(cancel.clone());
    bg(
        s,
        "storage-search",
        move || {
            let started = Instant::now();
            // A newer search cancels this one immediately via the shared AtomicBool.
            let r = results.search(&q, Some(&cancel));
            let types = if q.types && !cancel.load(Ordering::Relaxed) {
                results.types(TYPE_LIMIT).ok()
            } else {
                None
            };
            (r, types, started.elapsed().as_secs_f64() * 1000.0)
        },
        move |s, (res, types, ms)| apply_search(s, tab, seq, text, res, types, ms),
    );
}

/// Shows a finished search unless a newer one replaced it.
fn apply_search(
    s: &mut AppState,
    tab: MachineTab,
    seq: u64,
    text: String,
    res: Result<QueryResult, String>,
    types: Option<Vec<TypeStat>>,
    ms: f64,
) {
    let st = &mut ws_of(s, tab).storage;
    if st.search_seq.load(Ordering::Relaxed) != seq || !st.files_mode {
        return;
    }
    st.searching = false;
    if let Some(t) = types {
        st.types = t;
        st.types_loaded = true;
    }
    match res {
        Ok(mut r) => {
            if !r.types.is_empty() {
                st.types = std::mem::take(&mut r.types);
                st.types_loaded = true;
            }
            st.search_error = None;
            st.search_selected = None;
            st.search = Some(ShownSearch { result: r, text, ms, scope: FindScope::Scan });
        }
        Err(e) => {
            st.search = None;
            st.search_error = Some(e);
        }
    }
}

/// A kind chip: the extension list is cleared.
pub fn set_kind(s: &mut AppState, kind: &'static str) {
    let st = sw_mut(s);
    st.kind = kind;
    st.exts.clear();
    start_search(s);
}

/// Chooses or drops an extension in the extension list; choosing one sets the kind to All.
pub fn toggle_ext(s: &mut AppState, ext: &str) {
    let st = sw_mut(s);
    if let Some(i) = st.exts.iter().position(|e| e == ext) {
        st.exts.remove(i);
    } else {
        st.exts.push(ext.to_string());
        st.kind = "all";
    }
    start_search(s);
}

pub fn clear_exts(s: &mut AppState) {
    sw_mut(s).exts.clear();
    start_search(s);
}

/// Best match ("") or Largest ("size").
pub fn set_find_sort(s: &mut AppState, sort: &'static str) {
    if s.search_edit.text.trim().is_empty() {
        return;
    }
    sw_mut(s).find_sort = sort;
    start_search(s);
}

/// The kind chips, as (label, query name).
pub fn kind_filters() -> &'static [(&'static str, &'static str)] {
    &KIND_FILTERS
}

/// Shows a search result in its folder, with its row highlighted.
pub fn show_in_folder(s: &mut AppState, item: &ItemRef) {
    exit_files(s);
    let st = sw_mut(s);
    st.flash = Some(item.name.clone());
    st.selected = Some(item.name.clone());
    if st.view_id == item.parent && st.view.is_some() {
        st.pending_scroll = Some(row_key(&item.name));
        return;
    }
    go(s, item.parent);
}

/// Double-click or Enter on a result: a folder opens in the list, a file with its program.
pub fn open_hit(s: &mut AppState, item: &ItemRef) {
    if crate::ui::drives_state::showing_drive_hits(s) {
        crate::ui::drives_state::open_selected(s);
        return;
    }
    if item.dir {
        exit_files(s);
        go(s, item.id);
    } else {
        open_item(s, item, OpenAction::Open, false);
    }
}

// -----------------------------------------------------------------------------------------
// Opening files and copying paths

/// The path of an item on the scanned machine: a folder's own path when `name` is empty.
pub(super) fn item_path(results: &ScanResults, item: &ItemRef, folder_itself: bool) -> Result<String, String> {
    if folder_itself && item.dir {
        results.path(item.id)
    } else {
        results.item(item.parent, &item.name).map(|i| i.path)
    }
}

/// Opens a file with its program, shows it in the file manager or opens Open with.
/// Programs and scripts are run only after asking. `folder_itself` opens a folder rather
/// than the entry (Open in Explorer).
pub fn open_item(s: &mut AppState, item: &ItemRef, action: OpenAction, folder_itself: bool) {
    let Some(results) = sw(s).results.clone() else { return };
    if sw(s).meta.archive_path.is_some() {
        toast(
            s,
            "Archive entries are read-only here — click Browse archive to preview or extract.",
        );
        return;
    }
    if !results.is_local() {
        crate::ui::server_state::open_item(s, item, action, folder_itself);
        return;
    }
    if sw(s).meta.demo {
        toast(s, DEMO_REFUSED);
        return;
    }
    let item = item.clone();
    bg(
        s,
        "open-file",
        move || -> Result<OpenStatus, String> {
            let path = item_path(&results, &item, folder_itself)?;
            open::open_local(&path, action, false)
        },
        move |s, res| after_open(s, action, res),
    );
}

pub(crate) fn after_open(s: &mut AppState, action: OpenAction, res: Result<OpenStatus, String>) {
    match res {
        Ok(st) if st.confirm == Some(ConfirmKind::Run) => {
            s.storage_ui.confirm = Some(StorageConfirm {
                title: open::run_confirm_title(&st.name),
                text: open::RUN_CONFIRM_TEXT.into(),
                detail: st.path.clone(),
                detail_label: "File".into(),
                ok: open::RUN_CONFIRM_LABEL.into(),
                action: PendingAction::Run { path: st.path },
            });
        }
        Ok(st) => match action {
            OpenAction::Open => toast(s, format!("Opened {}.", st.name)),
            OpenAction::Reveal => hide_toast(s),
            _ => {}
        },
        Err(e) => toast_error(s, e),
    }
}

fn run_confirmed(s: &mut AppState, path: String) {
    bg(s, "open-file", move || open::open_local(&path, OpenAction::Open, true), |s, res| after_open(s, OpenAction::Open, res));
}

/// Puts an item's path on the clipboard.
pub fn copy_path(s: &mut AppState, item: &ItemRef, tx: &mut rune::Tx) {
    let Some(results) = sw(s).results.clone() else { return };
    match item_path(&results, item, true) {
        Ok(p) => {
            tx.copy(p.clone());
            toast(s, format!("Copied {p}"));
        }
        Err(e) => toast_error(s, e),
    }
}

// -----------------------------------------------------------------------------------------
// Deleting

/// Whether items of the selected tab's scan can be deleted.
pub fn can_delete(s: &AppState) -> bool {
    s.machine_tab == MachineTab::Local && !s.local.scanning && sw(s).is_local()
}

/// Asks before moving an item to the Recycle Bin (Trash) or deleting it for good.
pub fn ask_delete(s: &mut AppState, item: &ItemRef, permanent: bool) {
    if s.local.scanning {
        return;
    }
    if !can_delete(s) || item.name.is_empty() {
        return;
    }
    if s.storage_ui.deleting {
        toast(s, "Still deleting the previous item.");
        return;
    }
    let what = if item.dir { "folder" } else { "file" };
    let bin = bin_name();
    let amount = if item.size > 0 { format!(" ({})", format_bytes(item.size)) } else { String::new() };
    let (title, text, ok) = if permanent {
        (
            format!("Delete {} for good?", item.name),
            format!(
                "This {what}{amount} is deleted permanently. It does not go to the {bin} and cannot be restored.{}",
                if item.dir { " Everything inside it is deleted too." } else { "" }
            ),
            "Delete permanently".to_string(),
        )
    } else {
        (
            format!("Move {} to the {bin}?", item.name),
            format!("This {what}{amount} can be restored from the {bin}. It still takes space until the {bin} is emptied."),
            format!("Move to {bin}"),
        )
    };
    s.storage_ui.confirm = Some(StorageConfirm {
        title,
        text,
        detail: item.name.clone(),
        detail_label: if item.dir { "Folder" } else { "File" }.into(),
        ok,
        action: PendingAction::Delete { tab: s.machine_tab, item: item.clone(), permanent },
    });
}

fn run_delete(s: &mut AppState, tab: MachineTab, item: ItemRef, permanent: bool) {
    if ws_of(s, tab).storage.meta.demo {
        toast(s, DEMO_REFUSED);
        return;
    }
    let st = &ws_of(s, tab).storage;
    let Some(results) = st.results.clone() else { return };
    let roots = st.meta.roots.clone();
    let found = results.item(item.parent, &item.name);
    let job = match found {
        Ok(it) => {
            if let Err(e) = check_removable_path(&roots, &it.path) {
                toast_error(s, e);
                return;
            }
            DeleteJob {
                roots,
                items: vec![DeleteItem {
                    node_id: None,
                    name: it.name,
                    path: it.path,
                    size: it.size.max(0) as u64,
                    files: if it.dir { it.files as usize } else { 1 },
                    is_dir: it.dir,
                }],
            }
        }
        Err(e) => {
            toast_error(s, e);
            return;
        }
    };
    s.storage_ui.deleting = true;
    toast_busy(s, format!("{} {}…", if permanent { "Deleting" } else { "Moving" }, item.name), None, None, None);
    bg(
        s,
        "delete",
        move || delete::delete(&job, permanent, &DeleteProgress::default()),
        move |s, out| {
            s.storage_ui.deleting = false;
            let gone = !out.deleted.is_empty();
            if gone && let Some(r) = ws_of(s, tab).storage.results.clone() {
                let _ = r.remove(item.parent, &item.name);
            }
            if let Some(e) = out.error() {
                toast_error(s, e.to_string());
            } else if permanent {
                toast(s, format!("Deleted {}. {} freed.", item.name, format_bytes(out.freed)));
            } else {
                toast(s, format!("Moved {} to the {}.", item.name, bin_name()));
            }
            if gone {
                scan_changed(s, tab);
            }
        },
    );
}

fn run_trash_duplicates(s: &mut AppState, keeper: String, paths: Vec<String>, bytes: u64) {
    if s.local.storage.meta.demo || s.storage_ui.deleting || s.local.scanning {
        return;
    }
    let roots = s.local.storage.meta.roots.clone();
    let Some(results) = s.local.storage.results.clone() else {
        return;
    };
    s.storage_ui.deleting = true;
    toast_busy(s, "Verifying duplicate copies…".into(), None, None, None);
    bg(
        s,
        "trash-duplicates",
        move || {
            let mut moved = Vec::new();
            let env = CleanupEnv::system();
            let result = (|| -> Result<(), String> {
                let ScanResults::Stored(store) = &*results else {
                    return Err("A local scan is required.".into());
                };
                store.local_file(&keeper, &roots)?;
                for path in paths {
                    let (dir, name) = store.local_file(&path, &roots)?;
                    check_removable_path(&roots, &keeper)?;
                    check_removable_path(&roots, &path)?;
                    super::storage::duplicates::verify_pair(&keeper, &path, bytes).map_err(|e| e.to_string())?;
                    (env.trash)(&path)?;
                    store.forget(dir, &name, &path, bytes as i64, 1);
                    moved.push(path);
                }
                Ok(())
            })();
            (result, moved)
        },
        move |s, (result, moved)| {
            s.storage_ui.deleting = false;
            for path in &moved {
                insights::remove_trashed_duplicate(s, path);
            }
            if !moved.is_empty() {
                s.local.storage.types_loaded = false;
                refresh_tab(s, MachineTab::Local);
            }
            let msg = format!("Moved {} copies to {}.", moved.len(), bin_name());
            match result {
                Ok(()) => toast(s, msg),
                Err(e) => toast_error(s, format!("{msg} {e}")),
            }
        },
    );
}

/// Shows the scan again after files were removed from it: the list, the map and the
/// search results.
fn scan_changed(s: &mut AppState, tab: MachineTab) {
    let st = &mut ws_of(s, tab).storage;
    if st.selected.is_some() {
        st.selected = None;
    }
    st.types_loaded = false;
    st.insights.invalidate_duplicates();
    refresh_tab(s, tab);
    if s.machine_tab == tab && sw(s).files_mode {
        start_search(s);
    }
}

// -----------------------------------------------------------------------------------------
// Clean up

/// Whether Clean up is offered: a finished scan of this computer.
pub fn clean_available(s: &AppState) -> bool {
    can_delete(s) && sw(s).meta.exclusions.is_empty()
}

/// Opens Clean up: the plan made at the end of the scan is completed on a worker thread.
pub fn clean_enter(s: &mut AppState) {
    if !clean_available(s) || sw(s).clean.as_ref().is_some_and(CleanView::busy) {
        return;
    }
    insights::exit(s);
    exit_files(s);
    let st = sw_mut(s);
    let cancel = Arc::new(AtomicBool::new(false));
    st.clean = Some(CleanView { finding: true, find_cancel: cancel.clone(), ..Default::default() });
    let plan = st.meta.plan.clone();
    bg(
        s,
        "cleanup-find",
        move || match plan {
            Some(plan) => cleanup::finish_cleanup(plan, &CleanupEnv::system(), &cancel),
            None => Err("Scan this computer first.".to_string()),
        },
        |s, res| {
            let Some(c) = s.local.storage.clean.as_mut() else { return };
            c.finding = false;
            match res {
                Ok(mut r) => {
                    r.select_none();
                    c.report = Some(r);
                }
                Err(e) => {
                    c.error = Some(e.clone());
                    toast_error(s, e);
                }
            }
        },
    );
}

/// Starts Docker, waits until it answers, and lists what it can clear.
pub fn clean_start_docker(s: &mut AppState) {
    let Some(c) = s.local.storage.clean.as_mut() else { return };
    if c.docker_starting || c.busy() || !c.report.as_ref().is_some_and(|r| r.docker_down) {
        return;
    }
    c.docker_starting = true;
    let cancel = c.find_cancel.clone();
    bg(s, "cleanup-docker", move || cleanup::start_docker(&CleanupEnv::system(), &cancel), |s, res| {
        let Some(c) = s.local.storage.clean.as_mut() else { return };
        c.docker_starting = false;
        match res {
            Ok(found) => {
                let n = found.items.len();
                if let Some(r) = c.report.as_mut() {
                    r.take_docker(found);
                }
                toast(s, if n == 0 { "Docker started. It has nothing to clear.".to_string() } else { "Docker started.".to_string() });
            }
            Err(e) => toast_error(s, e),
        }
    });
}

/// Back to the folder list.
pub fn clean_exit(s: &mut AppState) {
    if sw(s).clean.as_ref().is_some_and(|c| c.progress.is_some()) {
        // Clearing goes on; the list comes back when it is opened again.
    }
    sw_mut(s).clean = None;
}

fn clean_report_mut(s: &mut AppState) -> Option<&mut CleanupReport> {
    let c = s.local.storage.clean.as_mut()?;
    if c.busy() {
        return None;
    }
    c.report.as_mut()
}

pub fn clean_toggle(s: &mut AppState, id: &str) {
    if let Some(r) = clean_report_mut(s)
        && let Some(i) = r.items.iter_mut().find(|i| i.id == id)
    {
        i.toggle();
    }
}

/// Ticks or unticks one listed path of an item.
pub fn clean_toggle_path(s: &mut AppState, id: &str, index: usize) {
    if let Some(r) = clean_report_mut(s)
        && let Some(i) = r.items.iter_mut().find(|i| i.id == id)
    {
        i.toggle_target(index);
    }
}

pub fn clean_recommended(s: &mut AppState) {
    if let Some(r) = clean_report_mut(s) {
        r.select_recommended();
    }
}

pub fn clean_none(s: &mut AppState) {
    if let Some(r) = clean_report_mut(s) {
        r.select_none();
    }
}

pub fn clean_toggle_open(s: &mut AppState, id: &str) {
    if let Some(c) = s.local.storage.clean.as_mut()
        && !c.opened.remove(id)
    {
        c.opened.insert(id.to_string());
    }
}

/// Shows one of an item's paths in the file manager.
pub fn clean_reveal(s: &mut AppState, id: String, index: usize) {
    if s.local.storage.meta.demo {
        toast(s, DEMO_REFUSED);
        return;
    }
    let Some(report) = s.local.storage.clean.as_ref().and_then(|c| c.report.clone()) else { return };
    bg(s, "cleanup-reveal", move || report.reveal_path(&id, index), |s, res| {
        if let Err(e) = res {
            toast_error(s, e);
        }
    });
}

/// Asks before clearing the chosen items, naming each.
pub fn clean_ask_clear(s: &mut AppState) {
    let Some(r) = s.local.storage.clean.as_ref().filter(|c| !c.busy()).and_then(|c| c.report.as_ref()) else { return };
    let items: Vec<_> = r.items.iter().filter(|i| i.selected).collect();
    if items.is_empty() {
        return;
    }
    let total: u64 = items.iter().map(|i| i.chosen().1).sum();
    let notes: Vec<String> = items.iter().filter_map(|i| i.warning.as_ref().map(|w| format!("{}: {w}", i.title))).collect();
    s.storage_ui.confirm = Some(StorageConfirm {
        title: format!("Clear {}?", format_bytes(total)),
        text: format!(
            "These are deleted for good and do not go to the {}. Programs download or build them again when they need them.{}",
            bin_name(),
            if notes.is_empty() { String::new() } else { format!(" {}", notes.join(" ")) }
        ),
        detail: items
            .iter()
            .map(|i| {
                let (n, size) = i.chosen();
                if i.partly_chosen() {
                    format!("{} ({} of {}) · {}", i.title, format_count(n), format_count(i.count), format_bytes(size))
                } else {
                    format!("{} · {}", i.title, format_bytes(size))
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        detail_label: if items.len() == 1 { "Item".into() } else { format!("{} items", items.len()) },
        ok: "Clear".into(),
        action: PendingAction::Clear { ids: items.iter().map(|i| i.id.clone()).collect() },
    });
}

fn clean_run(s: &mut AppState, ids: Vec<String>) {
    if s.local.storage.meta.demo {
        toast(s, DEMO_REFUSED);
        return;
    }
    let Some(c) = s.local.storage.clean.as_mut() else { return };
    let Some(report) = c.report.as_ref() else { return };
    let selection = match report.selection(&ids) {
        Ok(sel) => sel,
        Err(e) => {
            toast_error(s, e);
            return;
        }
    };
    let progress = CleanupProgress::new();
    c.progress = Some(progress.clone());
    clean_progress_toast(s, &progress);
    if let Some(h) = s.handle.clone() {
        let p = progress.clone();
        let _ = std::thread::Builder::new().name("cleanup-progress".into()).spawn(move || {
            while !p.finished.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(300));
                let p2 = p.clone();
                h.update(move |s, _| {
                    if !p2.finished.load(Ordering::Relaxed) && s.local.storage.clean.as_ref().and_then(|c| c.progress.as_ref()).is_some_and(|x| Arc::ptr_eq(x, &p2)) {
                        clean_progress_toast(s, &p2);
                    }
                });
            }
        });
    }
    let p = progress.clone();
    bg(s, "cleanup-run", move || cleanup::run_cleanup(selection, &p), move |s, out| clean_finished(s, &progress, out));
}

fn clean_progress_toast(s: &mut AppState, p: &CleanupProgress) {
    let (done, total, _) = p.snapshot();
    let frac = if total > 0 { done as f32 / total as f32 } else { 0.0 };
    let cur = p.current();
    toast_busy(
        s,
        format!("Clearing… {} of {}", format_bytes(done), format_bytes(total)),
        Some(frac),
        (!cur.is_empty()).then_some(cur),
        Some(("Stop".into(), ToastAction::StopCleanup)),
    );
}

fn clean_finished(s: &mut AppState, progress: &Arc<CleanupProgress>, out: CleanupOutcome) {
    // What is gone leaves the results even if the list was closed meanwhile.
    let st = &mut s.local.storage;
    if let Some(r) = st.results.clone() {
        for n in &out.removed {
            if let Some((dir, name)) = st.meta.plan_nodes.get(&n.node_id) {
                let _ = r.remove(*dir, name);
            }
        }
    }
    let failed = out.items.iter().filter(|i| !i.failed.is_empty()).count();
    if let Some(c) = st.clean.as_mut()
        && c.progress.as_ref().is_some_and(|p| Arc::ptr_eq(p, progress))
    {
        c.progress = None;
        if let Some(r) = c.report.as_mut() {
            r.apply_outcome(&out);
            r.select_none();
        }
    }
    if let Some(e) = &out.error {
        toast_error(s, e.clone());
    } else {
        let mut msg = format!("Freed {}.", format_bytes(out.freed));
        if failed > 0 {
            msg.push_str(&if failed == 1 {
                " One item was not cleared completely; the list says why.".to_string()
            } else {
                format!(" {} items were not cleared completely; the list says why.", format_count(failed))
            });
            toast_error(s, msg);
        } else {
            toast(s, msg);
        }
    }
    if !out.removed.is_empty() {
        scan_changed(s, MachineTab::Local);
    }
}

/// Stop: ends looking or clearing after the current target.
pub fn clean_stop(s: &mut AppState) {
    if let Some(c) = s.local.storage.clean.as_ref() {
        c.find_cancel.store(true, Ordering::Relaxed);
        if let Some(p) = &c.progress {
            p.cancel();
        }
    }
}

// -----------------------------------------------------------------------------------------
// The confirmation dialog

/// Confirm: runs what the dialog asked about.
pub fn confirm_ok(s: &mut AppState) {
    let Some(c) = s.storage_ui.confirm.take() else { return };
    match c.action {
        PendingAction::RecycleLive(paths) => super::explorer::recycle(s, paths),
        PendingAction::TrashDuplicates { keeper, paths, bytes } => run_trash_duplicates(s, keeper, paths, bytes),
        PendingAction::Delete { tab, item, permanent } => run_delete(s, tab, item, permanent),
        PendingAction::Run { path } => run_confirmed(s, path),
        PendingAction::Download { path, name } => crate::ui::server_state::download(s, path, name),
        PendingAction::Clear { ids } => clean_run(s, ids),
        PendingAction::RestartAdmin => restart_admin(s),
        PendingAction::SetupIndexer { install } => crate::ui::drives_state::run_setup(s, install),
    }
}

pub fn confirm_cancel(s: &mut AppState) {
    s.storage_ui.confirm = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temporary_history_survives_clearing_the_view_and_expires_on_exit() {
        let mut s = AppState::default();
        assert!(!s.settings.keep_scan_history);
        let cache = tempfile::tempdir().unwrap();
        let tree = crate::ui::state::demo_tree();
        let (results, meta) = keep_scan(&tree, vec!["fixture".into()], Some(cache.path().into())).unwrap();
        let progress = Arc::new(ScanProgress::default());
        s.local.scan_progress = Some(progress.clone());
        finish_local_scan(&mut s, &progress, Ok(LocalScanDone {
            results, meta, tree, files: 1, size: 1, mode: ScanMode::Local, error_count: 0,
            errors: Vec::new(), notes: Vec::new(), secs: 1.0,
        }));
        assert!(s.local.storage.results.is_some());
        assert!(insights::available(&s));
        let dir = s.storage_ui.session_scans.get().unwrap().as_ref().unwrap().path().to_owned();
        clear_results(&mut s);
        assert!(dir.exists());
        drop(s);
        assert!(!dir.exists());
    }

    #[test]
    fn natural_order_ignores_case_and_reads_numbers() {
        let mut v = vec!["file10", "File2", "file1", "alpha"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, vec!["alpha", "file1", "File2", "file10"]);
    }

    #[test]
    fn scan_status_matches_the_go_wording() {
        let mut p = scanner::ProgressSnapshot { files: 0, dirs: 0, bytes: 0, expected_bytes: 0, errors: 0, current_path: String::new(), cancelled: false, done: false };
        assert_eq!(scan_status_text(&p, false).0, "Starting…");
        p.files = 1200;
        p.dirs = 30;
        p.bytes = 2048;
        assert_eq!(scan_status_text(&p, false), ("Scanning…\n1,200 files · 2.0 KiB".to_string(), None));
        p.expected_bytes = 4096;
        assert_eq!(scan_status_text(&p, false), ("Scanning · 50%\n1,200 files · 2.0 KiB".to_string(), Some(50)));
        assert_eq!(scan_detail_text(&p), "1,200 files · 30 folders · 2.0 KiB · about 50%");
        assert_eq!(scan_status_text(&p, true).0, "Cancelling…");
        assert_eq!(took_text(3.25), " in 3.2 s");
        assert_eq!(took_text(12.6), " in 13 s");
    }
}
