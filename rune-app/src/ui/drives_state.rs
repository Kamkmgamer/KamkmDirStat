//! Searching every drive without a scan ("All drives"), ported from the drive parts of the Go
//! page's `ui/search.js` and `ui/menu.js` (`driveMenu`). Windows only, as in Go: elsewhere the
//! mode is never offered.
//!
//! The Files view of the Storage tab (`storage_state`) owns the search box, the kind and
//! extension filters and the result list; this module runs its queries against
//! [`driveindex::search`] when the scope is [`FindScope::Drives`], keeps the bar under the
//! filters current with [`driveindex::current`] (polled every 1.5 seconds on a worker thread,
//! only while the bar is shown, since the first call starts indexing), and runs the bar's
//! buttons: Refresh, Restart as administrator, and the background indexer's Set up, Update,
//! Restart and Remove.
//!
//! Tests and `--snap` scenes never touch the drives: they set [`DrivesUi::demo`], whose
//! status and results stand in for the backend, and without an app handle (headless) and
//! without demo data nothing is searched at all.

use crate::backend::driveindex::{self, DriveState, Status};
use crate::backend::open::{self, OpenAction, file_manager_name};
use crate::backend::search::{CANCELLED, Hit, Query, QueryResult};
use crate::format::format_count;
use crate::ui::state::{AppState, MachineTab};
use crate::ui::storage_state::{self as st, FindScope, PendingAction, ShownSearch, StorageConfirm, StorageWs, sw, sw_mut};
use rune::{PointerPress, PopupItem, PopupMenu, Tx};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// How often the bar asks how the indexes are doing (Go: `setInterval(pollDrives,1500)`).
pub const POLL_EVERY: Duration = Duration::from_millis(1500);

/// Demo data for tests and scenes, in place of the backend.
#[derive(Debug, Clone, Default)]
pub struct DemoDrives {
    pub status: Status,
    pub hits: Vec<Hit>,
    /// What the demo was asked to do: "refresh C:\", "install", "remove".
    pub calls: Vec<String>,
}

/// The every-drive search state of the window (the drives are this computer's, whichever
/// machine tab is shown).
#[derive(Default)]
pub struct DrivesUi {
    /// The last status read, for the bar.
    pub status: Option<Status>,
    /// The poller of the bar is running; cleared to stop it.
    poll_on: Arc<AtomicBool>,
    /// The drives' states when last seen, to search again when one changes.
    seen: String,
    /// A drive is still being read for the first time.
    pub busy: bool,
    /// When the last search started.
    search_at: Option<Instant>,
    last_setup_err: String,
    /// Stops the search that runs.
    cancel: Arc<AtomicBool>,
    pub demo: Option<DemoDrives>,
}

/// Whether "All drives" is offered: on Windows, as Go's `drivesOK`.
pub fn available() -> bool {
    cfg!(windows)
}

fn storage_of(s: &mut AppState, tab: MachineTab) -> &mut StorageWs {
    match tab {
        MachineTab::Local => &mut s.local.storage,
        MachineTab::Remote => &mut s.remote.storage,
    }
}

/// Whether the bar is shown, so its status is polled (Go: `filesMode&&findScope==='drives'`).
pub fn wants_poll(s: &AppState) -> bool {
    let w = sw(s);
    w.files_mode && w.scope == FindScope::Drives
}

/// Whether the results on screen came from the drives.
pub fn showing_drive_hits(s: &AppState) -> bool {
    sw(s).search.as_ref().is_some_and(|r| r.scope == FindScope::Drives)
}

// -----------------------------------------------------------------------------------------
// Searching

/// "This scan" or "All drives": the extension list is read again, and the search runs.
pub fn set_scope(s: &mut AppState, scope: FindScope) {
    let w = sw_mut(s);
    if w.scope == scope {
        return;
    }
    w.scope = scope;
    w.types_loaded = false;
    w.types.clear();
    w.exts.clear();
    w.ext_open = false;
    w.search = None;
    w.search_selected = None;
    st::start_search(s);
}

/// Searches every drive on a worker thread (called by `storage_state::start_search` in the
/// drives scope); the newest search wins and stops the one before.
pub fn start_search(s: &mut AppState, q: Query, tab: MachineTab, seq: u64, seqs: Arc<AtomicU64>) {
    sync_poll(s);
    let demo = s.drives_ui.demo.as_ref().map(|d| d.hits.clone());
    if demo.is_none() && s.handle.is_none() {
        // Headless without demo data: the drives are never indexed from a test.
        storage_of(s, tab).search = None;
        return;
    }
    s.drives_ui.search_at = Some(Instant::now());
    s.drives_ui.cancel.store(true, Ordering::Relaxed);
    let cancel = Arc::new(AtomicBool::new(false));
    s.drives_ui.cancel = cancel.clone();
    let text = q.text.clone();
    st::bg(
        s,
        "drive-search",
        move || {
            let started = Instant::now();
            let r = match demo {
                Some(hits) => Ok(demo_result(&q, hits)),
                None => driveindex::search(&q, Some(&cancel)),
            };
            (r, started.elapsed().as_secs_f64() * 1000.0)
        },
        move |s, (res, ms)| {
            let w = storage_of(s, tab);
            if seqs.load(Ordering::Relaxed) != seq || !w.files_mode || w.scope != FindScope::Drives {
                return;
            }
            w.searching = false;
            match res {
                Ok(mut r) => {
                    if !r.types.is_empty() {
                        w.types = std::mem::take(&mut r.types);
                        w.types_loaded = true;
                    }
                    w.search_error = None;
                    w.search_selected = None;
                    w.search = Some(ShownSearch { result: r, text, ms, scope: FindScope::Drives });
                }
                Err(e) if e == CANCELLED => {}
                Err(e) => {
                    w.search = None;
                    w.search_error = Some(e);
                }
            }
        },
    );
}

/// The demo's answer to a query: its hits whose names hold the text, largest first.
fn demo_result(q: &Query, hits: Vec<Hit>) -> QueryResult {
    let needle = q.text.to_lowercase();
    let mut hits: Vec<Hit> = hits
        .into_iter()
        .filter(|h| match q.kind.as_str() {
            "folders" => h.dir,
            "all" | "" => true,
            _ => !h.dir,
        })
        .filter(|h| needle.is_empty() || h.name.to_lowercase().contains(&needle))
        .filter(|h| !needle.is_empty() || !h.dir)
        .map(|mut h| {
            if let Some(at) = h.name.to_lowercase().find(&needle).filter(|_| !needle.is_empty()) {
                let start = h.name[..at].chars().count();
                h.matched = (start..start + needle.chars().count()).collect();
            }
            h
        })
        .collect();
    hits.sort_by(|a, b| b.size.cmp(&a.size));
    let total_size = hits.iter().map(|h| h.size.max(0)).sum();
    QueryResult { total: hits.len(), total_size, sort: if needle.is_empty() { "size".into() } else { "match".into() }, files: needle.is_empty(), hits, ..Default::default() }
}

// -----------------------------------------------------------------------------------------
// The bar's status

/// Starts polling the drives' status when the bar is shown and it isn't polled yet.
pub fn sync_poll(s: &mut AppState) {
    if !wants_poll(s) || s.drives_ui.poll_on.load(Ordering::Relaxed) {
        return;
    }
    if let Some(d) = &s.drives_ui.demo {
        // Demo status is read once; buttons read it again (`poll_now`).
        let status = d.status.clone();
        s.drives_ui.poll_on.store(true, Ordering::Relaxed);
        apply(s, status);
        return;
    }
    let Some(h) = s.handle.clone() else { return };
    let flag = Arc::new(AtomicBool::new(true));
    s.drives_ui.poll_on = flag.clone();
    s.drives_ui.seen.clear();
    let _ = std::thread::Builder::new().name("drive-status".into()).spawn(move || {
        while flag.load(Ordering::Relaxed) {
            let status = driveindex::current();
            let f = flag.clone();
            h.update(move |s, _| {
                if !wants_poll(s) || !f.load(Ordering::Relaxed) {
                    f.store(false, Ordering::Relaxed);
                    return;
                }
                apply(s, status);
            });
            std::thread::sleep(POLL_EVERY);
        }
    });
}

/// Reads the status once more now (after a button), off the UI thread.
fn poll_now(s: &mut AppState) {
    if let Some(d) = &s.drives_ui.demo {
        let status = d.status.clone();
        apply(s, status);
        return;
    }
    if s.handle.is_none() {
        return;
    }
    st::bg(s, "drive-status", driveindex::current, |s, status| {
        if wants_poll(s) {
            apply(s, status);
        }
    });
}

/// Takes in a status (Go: `pollDrives` and `renderDriveBar`): searches again when a drive's
/// index changes state, and every few seconds while indexes are still being made, and says
/// once when the background indexer's setup failed.
pub fn apply(s: &mut AppState, status: Status) {
    let sig = format!(
        "{}|{}",
        status.source,
        status.drives.iter().map(|d| format!("{}:{}", d.root, d.state)).collect::<Vec<_>>().join(",")
    );
    let busy = status.drives.iter().any(|d| d.state == "building" || d.state == "loading");
    if !status.setup_err.is_empty() && status.setup_err != s.drives_ui.last_setup_err {
        st::toast_error(s, status.setup_err.clone());
    }
    let d = &mut s.drives_ui;
    d.last_setup_err = status.setup_err.clone();
    d.busy = busy;
    let changed = !d.seen.is_empty() && sig != d.seen;
    let stale = busy && d.search_at.is_some_and(|t| t.elapsed() > Duration::from_secs(3));
    d.seen = sig;
    d.status = Some(status);
    // Searching again moves the list to the top, so not while a result is selected.
    if (changed || stale) && sw(s).search_selected.is_none() {
        st::start_search(s);
    }
}

/// How long ago `ms` was (Go: `ago`).
pub fn ago(ms: i64, now_ms: i64) -> String {
    let s = ((now_ms - ms) as f64 / 1000.0).max(0.0);
    if s < 90.0 {
        "just now".into()
    } else if s < 5400.0 {
        format!("{} min ago", (s / 60.0).round())
    } else if s < 172_800.0 {
        format!("{} h ago", (s / 3600.0).round())
    } else {
        format!("{} days ago", (s / 86400.0).round())
    }
}

/// A drive's name in the bar: `C:` for `C:\`.
pub fn drive_name(d: &DriveState) -> String {
    d.root.trim_end_matches('\\').to_string()
}

/// What the bar says of a drive (Go: `renderDriveBar`'s chip text).
pub fn drive_note(d: &DriveState, now_ms: i64) -> String {
    match d.state.as_str() {
        "building" if d.read > 0 => format!("indexing · {}", format_count(d.read as usize)),
        "building" => "indexing…".into(),
        "loading" => "loading…".into(),
        "error" => "not indexed".into(),
        _ if d.mode == "live" => "live".into(),
        _ if d.built > 0 => format!("read {}", ago(d.built, now_ms)),
        _ => "ready".into(),
    }
}

/// A drive's details (Go: the chip's title).
pub fn drive_details(d: &DriveState) -> String {
    let name = if d.label.is_empty() { d.root.clone() } else { format!("{} ({})", d.label, d.root) };
    let how = if d.mode == "live" {
        " · kept current from the drive's change journal".to_string()
    } else if d.built > 0 {
        let when = chrono::DateTime::from_timestamp_millis(d.built)
            .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_default();
        format!(" · folders read {when}")
    } else {
        String::new()
    };
    let err = if d.error.is_empty() { String::new() } else { format!(" · {}", d.error) };
    format!("{name} · {} files and folders{how}{err}", format_count(d.entries))
}

/// The line beside the drives (Go: `driveHint`).
pub fn hint(st: &Status) -> String {
    if !st.setup.is_empty() {
        return if st.setup == "install" {
            "Setting up the background indexer. Approve the Windows prompt to continue."
        } else {
            "Removing the background indexer. Approve the Windows prompt to continue."
        }
        .into();
    }
    if st.source == "service" {
        return if st.outdated {
            "The background indexer is from another version of this app."
        } else {
            "Kept current by the background indexer."
        }
        .into();
    }
    if st.service == "unreachable" {
        return if st.note.is_empty() {
            "The background indexer is not answering.".into()
        } else {
            format!("The background indexer is not answering: {}", st.note)
        };
    }
    if !st.admin && st.drives.iter().any(|d| d.mode != "live") {
        return "Snapshots can miss recent changes. Live indexes need administrator rights or the background indexer.".into();
    }
    if st.admin && st.drives.iter().any(|d| d.mode == "live") {
        return "Kept current while this window is open.".into();
    }
    String::new()
}

/// Refresh is offered while a drive has a finished snapshot (Go: `driveRefresh`).
pub fn can_refresh(st: &Status) -> bool {
    st.drives.iter().any(|d| d.mode == "snapshot" && d.state == "ready")
}

/// Whether a drive's folders can be read again on its own.
pub fn can_refresh_drive(d: &DriveState) -> bool {
    d.mode == "snapshot" && d.state == "ready"
}

/// Restart as administrator is offered without rights, the indexer, or a setup running.
pub fn offers_admin(st: &Status) -> bool {
    !(st.admin || st.source == "service" || !st.setup.is_empty())
}

/// The background indexer button's label (Go: `driveService`).
pub fn service_label(st: &Status) -> &'static str {
    if st.service.is_empty() {
        "Set up background indexer"
    } else if st.outdated {
        "Update background indexer"
    } else {
        "Restart background indexer"
    }
}

/// Whether the indexer button is shown: not while setting up, nor while it answers as it should.
pub fn offers_service(st: &Status) -> bool {
    !(!st.setup.is_empty() || !st.service.is_empty() && !st.outdated && st.service == "running" && st.source == "service")
}

/// Remove is offered once the indexer is set up.
pub fn offers_remove(st: &Status) -> bool {
    !st.service.is_empty() && st.setup.is_empty()
}

// -----------------------------------------------------------------------------------------
// The bar's buttons

pub const SETUP_TITLE: &str = "Set up the background indexer?";
pub const SETUP_TEXT: &str = "A Windows service keeps an index of the name of every file on this PC's drives, so searching every drive is instant and current without administrator rights. It is copied to Program Files, runs as the system account and starts with Windows. Only you and administrators can search through it, and its results include the names of files in every account on this PC. Windows asks for administrator approval.";
pub const REMOVE_TITLE: &str = "Remove the background indexer?";
pub const REMOVE_TEXT: &str = "The service, its copy in Program Files and the indexes it saved are deleted. Windows asks for administrator approval.";

fn confirm(s: &mut AppState, title: &str, text: String, ok: &str, action: PendingAction) {
    s.storage_ui.confirm = Some(StorageConfirm {
        title: title.into(),
        text,
        detail: String::new(),
        detail_label: String::new(),
        ok: ok.into(),
        action,
    });
}

/// Refresh: reads the folders of every drive without a live index again.
pub fn refresh_all(s: &mut AppState) {
    refresh(s, String::new());
}

/// Reads one drive's folders again.
pub fn refresh_drive(s: &mut AppState, root: &str) {
    refresh(s, root.to_string());
}

fn refresh(s: &mut AppState, root: String) {
    if let Some(d) = s.drives_ui.demo.as_mut() {
        d.calls.push(format!("refresh {root}"));
        st::toast(s, "Reading the drives' folders again…");
        return;
    }
    let all = root.is_empty();
    let name = root.trim_end_matches('\\').to_string();
    st::bg(s, "drive-refresh", move || driveindex::refresh(&root), move |s, res| match res {
        Ok(()) => {
            st::toast(s, if all { "Reading the drives' folders again…".to_string() } else { format!("Reading the folders of {name} again…") });
            poll_now(s);
        }
        Err(e) => st::toast_error(s, e),
    });
}

/// Restart as administrator from the bar, worded for the drive indexes (Go: `driveAdmin`).
pub fn ask_admin(s: &mut AppState) {
    let ready = s.local.storage.ready() || s.remote.storage.ready();
    confirm(
        s,
        "Restart as administrator?",
        format!(
            "The app starts again with administrator rights, so it can read each drive's file table directly and keep the index current from the drive's change journal.{}",
            if ready { " The scan results in this window are closed." } else { "" }
        ),
        "Restart",
        PendingAction::RestartAdmin,
    );
}

/// The indexer button: Set up asks first; Update and Restart run at once (Go: `driveService`).
pub fn ask_service(s: &mut AppState) {
    let fresh = s.drives_ui.status.as_ref().is_none_or(|st| service_label(st).starts_with("Set up"));
    if fresh {
        confirm(s, SETUP_TITLE, SETUP_TEXT.into(), "Set up", PendingAction::SetupIndexer { install: true });
    } else {
        run_setup(s, true);
    }
}

/// Remove asks first (Go: `driveRemove`).
pub fn ask_remove(s: &mut AppState) {
    confirm(s, REMOVE_TITLE, REMOVE_TEXT.into(), "Remove", PendingAction::SetupIndexer { install: false });
}

/// Sets the background indexer up or removes it, in the background: Windows asks for
/// approval, and the bar shows the progress and any error (`Status::setup`, `setup_err`).
pub fn run_setup(s: &mut AppState, install: bool) {
    if let Some(d) = s.drives_ui.demo.as_mut() {
        d.calls.push(if install { "install" } else { "remove" }.into());
        d.status.setup = if install { "install" } else { "remove" }.into();
        poll_now(s);
        return;
    }
    st::bg(s, "indexer-setup", move || driveindex::setup_service(install), |s, res| match res {
        Ok(()) => poll_now(s),
        Err(e) => st::toast_error(s, e),
    });
}

// -----------------------------------------------------------------------------------------
// Results

/// The result at `i` of the drive search on screen.
pub fn hit(s: &AppState, i: usize) -> Option<Hit> {
    sw(s).search.as_ref().filter(|r| r.scope == FindScope::Drives)?.result.hits.get(i).cloned()
}

/// Opens a result's path: a file with its program, a folder in the file manager, or shows it
/// there (Go: `openEntry(null,name,action,path)`). Programs ask first.
pub fn open_path(s: &mut AppState, path: String, action: OpenAction) {
    if s.drives_ui.demo.is_some() {
        st::toast(s, "This is demo data, so nothing on this computer was changed.");
        return;
    }
    st::bg(s, "open-file", move || open::open_local(&path, action, false), move |s, res| st::after_open(s, action, res));
}

/// Opens the selected result (double-click, Enter).
pub fn open_selected(s: &mut AppState) {
    let Some(i) = sw(s).search_selected else { return };
    if let Some(h) = hit(s, i) {
        open_path(s, h.path, OpenAction::Open);
    }
}

/// Show in Explorer (Finder, the file manager).
pub fn reveal(s: &mut AppState, i: usize) {
    if let Some(h) = hit(s, i) {
        open_path(s, h.path, OpenAction::Reveal);
    }
}

/// The menu of a result, as (id, label) (Go: `driveMenu`).
pub fn menu_entries(h: &Hit) -> Vec<(&'static str, String)> {
    let fm = file_manager_name();
    vec![
        ("open", if h.dir { format!("Open in {fm}") } else { "Open".into() }),
        ("reveal", format!("Show in {fm}")),
        ("browse", "Browse in KamkmDirStat".into()),
        ("-", String::new()),
        ("copy-path", "Copy path".into()),
    ]
}

/// Runs a menu entry of result `h`.
pub fn run_menu(s: &mut AppState, h: &Hit, id: &str, tx: &mut Tx) {
    match id {
        "open" => open_path(s, h.path.clone(), OpenAction::Open),
        "reveal" => open_path(s, h.path.clone(), OpenAction::Reveal),
        "browse" => super::explorer::browse_hit(s, &h.path, h.dir),
        "copy-path" => {
            tx.copy(h.path.clone());
            st::toast(s, format!("Copied {}", h.path));
        }
        _ => {}
    }
}

/// Opens the menu of result `i` at the pointer.
pub fn show_menu(s: &mut AppState, i: usize, at: PointerPress, tx: &mut Tx) {
    let Some(h) = hit(s, i) else { return };
    sw_mut(s).search_selected = Some(i);
    let mut m = PopupMenu::new();
    for (id, label) in menu_entries(&h) {
        m = if id == "-" { m.separator() } else { m.item(PopupItem::new(id, label)) };
    }
    tx.popup_menu(m, at, move |s: &mut AppState, picked, tx| {
        if let Some(id) = picked {
            run_menu(s, &h, id, tx);
        }
    });
}

/// Stops polling and searching and saves this window's indexes (the app is exiting).
pub fn shutdown(s: &mut AppState) {
    s.drives_ui.poll_on.store(false, Ordering::Relaxed);
    s.drives_ui.cancel.store(true, Ordering::Relaxed);
    if s.drives_ui.demo.is_none() && s.handle.is_some() {
        driveindex::stop();
    }
}

// -----------------------------------------------------------------------------------------
// Demo data

/// Drives in every state the bar knows, for the scenes and tests.
pub fn demo_status(kind: &str) -> Status {
    let now = chrono::Utc::now().timestamp_millis();
    let drive = |root: &str, label: &str, mode: &str, state: &str, entries: usize, read: i64, built: i64, error: &str| DriveState {
        root: root.into(),
        label: label.into(),
        mode: mode.into(),
        state: state.into(),
        entries,
        read,
        built,
        error: error.into(),
    };
    let mut st = Status { supported: true, ..Default::default() };
    match kind {
        "live" => {
            st.admin = true;
            st.source = "app".into();
            st.drives = vec![
                drive("C:\\", "Windows", "live", "ready", 1_284_311, 0, now - 4_000, ""),
                drive("D:\\", "Data", "live", "ready", 412_906, 0, now - 4_000, ""),
            ];
        }
        "service" => {
            st.source = "service".into();
            st.service = "running".into();
            st.drives = vec![
                drive("C:\\", "Windows", "live", "ready", 1_284_311, 0, now, ""),
                drive("D:\\", "Data", "live", "ready", 412_906, 0, now, ""),
            ];
        }
        "outdated" => {
            st.source = "service".into();
            st.service = "running".into();
            st.outdated = true;
            st.drives = vec![drive("C:\\", "Windows", "live", "ready", 1_284_311, 0, now, "")];
        }
        "setup" => {
            st.source = "app".into();
            st.setup = "install".into();
            st.drives = vec![drive("C:\\", "Windows", "snapshot", "ready", 1_284_311, 0, now - 25 * 60_000, "")];
        }
        "unreachable" => {
            st.source = "app".into();
            st.service = "unreachable".into();
            st.note = "the pipe is busy".into();
            st.drives = vec![drive("C:\\", "Windows", "snapshot", "ready", 1_284_311, 0, now - 3 * 3_600_000, "")];
        }
        "empty" => {}
        // "indexing": the first read of each drive, with one that failed.
        _ => {
            st.source = "app".into();
            st.drives = vec![
                drive("C:\\", "Windows", "snapshot", "building", 0, 318_442, 0, ""),
                drive("D:\\", "Data", "", "loading", 0, 0, 0, ""),
                drive("E:\\", "Backup", "snapshot", "ready", 96_120, 0, now - 2 * 86_400_000 - 3_600_000, ""),
                drive("F:\\", "", "", "error", 0, 0, 0, "Access is denied."),
            ];
        }
    }
    st
}

/// Results of every drive, for the scenes and tests.
pub fn demo_hits() -> Vec<Hit> {
    let h = |name: &str, path: &str, size: i64, dir: bool| Hit {
        name: name.into(),
        path: path.into(),
        size,
        dir,
        id: 0,
        parent: 0,
        matched: Vec::new(),
    };
    vec![
        h("report-2026.pdf", r"C:\Users\Lenovo\Documents\report-2026.pdf", 4_812_000, false),
        h("report-draft.docx", r"C:\Users\Lenovo\Documents\Drafts\report-draft.docx", 812_400, false),
        h("reports", r"D:\Work\reports", 0, true),
        h("quarterly report.xlsx", r"D:\Work\reports\quarterly report.xlsx", 2_210_000, false),
        h("crash-report.dmp", r"C:\Windows\Minidump\crash-report.dmp", 268_000_000, false),
        h("holiday.mp4", r"E:\Videos\holiday.mp4", 3_400_000_000, false),
        h("setup.exe", r"D:\Downloads\setup.exe", 98_000_000, false),
    ]
}

/// Puts demo drives and results in place of the backend.
pub fn use_demo(s: &mut AppState, kind: &str) {
    s.drives_ui.demo = Some(DemoDrives { status: demo_status(kind), hits: demo_hits(), calls: Vec::new() });
    s.drives_ui.poll_on.store(false, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bar_words_each_state_as_go_does() {
        let now = 1_000_000_000_000;
        let d = |mode: &str, state: &str, read: i64, built: i64| DriveState {
            root: "C:\\".into(),
            mode: mode.into(),
            state: state.into(),
            read,
            built,
            ..Default::default()
        };
        assert_eq!(drive_note(&d("snapshot", "building", 1234, 0), now), "indexing · 1,234");
        assert_eq!(drive_note(&d("", "building", 0, 0), now), "indexing…");
        assert_eq!(drive_note(&d("", "loading", 0, 0), now), "loading…");
        assert_eq!(drive_note(&d("", "error", 0, 0), now), "not indexed");
        assert_eq!(drive_note(&d("live", "ready", 0, now), now), "live");
        assert_eq!(drive_note(&d("snapshot", "ready", 0, now - 30 * 60_000), now), "read 30 min ago");
        assert_eq!(drive_note(&d("snapshot", "ready", 0, 0), now), "ready");
        assert_eq!(drive_name(&d("", "", 0, 0)), "C:");
        assert_eq!(ago(now - 10_000, now), "just now");
        assert_eq!(ago(now - 3 * 3_600_000, now), "3 h ago");
        assert_eq!(ago(now - 3 * 86_400_000, now), "3 days ago");
    }

    #[test]
    fn the_hint_and_buttons_follow_the_status() {
        let st = demo_status("indexing");
        assert!(hint(&st).starts_with("Snapshots can miss recent changes."));
        assert!(can_refresh(&st) && offers_admin(&st) && offers_service(&st) && !offers_remove(&st));
        assert_eq!(service_label(&st), "Set up background indexer");

        let st = demo_status("service");
        assert_eq!(hint(&st), "Kept current by the background indexer.");
        assert!(!offers_admin(&st) && !offers_service(&st) && offers_remove(&st) && !can_refresh(&st));

        let st = demo_status("outdated");
        assert_eq!(service_label(&st), "Update background indexer");
        assert!(offers_service(&st));

        let st = demo_status("setup");
        assert_eq!(hint(&st), "Setting up the background indexer. Approve the Windows prompt to continue.");
        assert!(!offers_service(&st) && !offers_remove(&st) && !offers_admin(&st));

        let st = demo_status("unreachable");
        assert_eq!(hint(&st), "The background indexer is not answering: the pipe is busy");
        assert_eq!(service_label(&st), "Restart background indexer");

        let st = demo_status("live");
        assert_eq!(hint(&st), "Kept current while this window is open.");
        assert!(!offers_admin(&st));
    }

    #[test]
    fn the_menu_offers_go_entries() {
        let hits = demo_hits();
        let file: Vec<_> = menu_entries(&hits[0]).into_iter().map(|(id, l)| (id, l)).collect();
        assert_eq!(file[0].1, "Open");
        assert_eq!(file[1].1, format!("Show in {}", file_manager_name()));
        assert_eq!(file[2].0, "browse");
        assert_eq!(file[4].1, "Copy path");
        let folder = menu_entries(&hits[2]);
        assert_eq!(folder[0].1, format!("Open in {}", file_manager_name()));
    }

    #[test]
    fn demo_search_matches_names_and_lists_largest_files_without_text() {
        let q = Query { text: "report".into(), kind: "all".into(), ..Default::default() };
        let r = demo_result(&q, demo_hits());
        assert_eq!(r.total, 5);
        assert!(r.hits.iter().all(|h| h.name.contains("report")));
        let q = Query { kind: "all".into(), ..Default::default() };
        let r = demo_result(&q, demo_hits());
        assert!(r.hits.iter().all(|h| !h.dir));
        assert_eq!(r.hits[0].name, "holiday.mp4");
    }
}
