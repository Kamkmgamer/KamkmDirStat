//! Application state for KamkmDirStat on Rune.
//! Both This PC and SSH server keep independent scan trees, navigation history,
//! and live monitor sessions, so switching tabs never discards background work.

use crate::backend::cleanup::{self, CleanItem};
use crate::backend::delete;
use crate::backend::drives::{self, DriveInfo};
use crate::backend::history::{EventKind, EventSeverity, HistoryStore};
use crate::backend::monitor::{
    self, LocalSampler, MonitorHistoryRing, MonitorSample,
};
use crate::backend::scanner::{self, ScanProgress};
use crate::backend::search::{self, SearchKind, SearchResult, SearchSort};
use crate::backend::ssh::{self, SshConfig};
use crate::backend::tree::{DirView, ScanTree};
use crate::format::{format_bytes, format_count};
use crate::settings::{self, Settings};
use crate::theme::{self, AppearanceMode, Palette, ThemeDef};
use crate::ui::treemap::{RenderedTreemap, render_treemap};
use rune::{AppHandle, TextEdit};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ViewTab {
    #[default]
    Activity,
    Storage,
    History,
    Events,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MachineTab {
    #[default]
    Local,
    Remote,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProcSortCol {
    #[default]
    Cpu,
    Memory,
    Name,
    Pid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HistoryMetric {
    #[default]
    Cpu,
    Memory,
    Gpu,
    Network,
}

#[derive(Debug, Clone)]
pub enum ConfirmAction {
    DeleteTrash { node_id: usize, name: String, path: String, size: u64 },
    DeletePermanent { node_id: usize, name: String, path: String, size: u64 },
    EndProcess { pid: u32, name: String, force: bool },
    ExecuteCleanup { total_size: u64, count: usize },
    DeleteTheme { id: String, label: String },
    ClearHistory { machine: String, label: String },
}

impl ConfirmAction {
    /// Title, body and confirm-button label for the variants the shared confirm dialog
    /// words generically; `None` for the ones it words itself.
    pub fn confirm_text(&self) -> Option<(String, String, &'static str)> {
        match self {
            ConfirmAction::ClearHistory { label, .. } => Some((
                format!("Clear the monitoring history of {label}?"),
                "Its recorded CPU, memory, GPU and network samples and its events are removed. Monitoring keeps recording new ones.".to_string(),
                "Clear history",
            )),
            _ => None,
        }
    }
}

#[derive(Default)]
pub struct MachineWorkspace {
    pub tree: Option<ScanTree>,
    pub current_dir: usize,
    pub current_view: Option<DirView>,
    pub nav_back: Vec<usize>,
    pub nav_forward: Vec<usize>,
    pub scanning: bool,
    pub scan_progress: Option<Arc<ScanProgress>>,
    pub scan_status: String,
    pub scan_error: Option<String>,
    pub treemap: Option<RenderedTreemap>,
    pub treemap_hover: Option<usize>,

    // Search
    pub search_open: bool,
    pub search_query: String,
    pub search_kind: SearchKind,
    pub search_ext: String,
    pub search_sort: SearchSort,
    pub search_result: Option<SearchResult>,

    // Cleanup (local only)
    pub cleanup_open: bool,
    pub cleanup_items: Vec<CleanItem>,

    // Live monitor
    pub monitor_running: bool,
    pub monitor_sample: Option<MonitorSample>,
    pub monitor_ring: MonitorHistoryRing,
    pub monitor_error: Option<String>,

    // Storage layout, in points, reported by the view.
    pub map_size: (u32, u32),
    pub storage_h: f32,
}

impl MachineWorkspace {
    /// The treemap's drawing size: the map's laid-out size once known.
    pub fn map_dims(&self) -> (u32, u32) {
        if self.map_size.0 >= 16 && self.map_size.1 >= 16 {
            self.map_size
        } else {
            (900, 340)
        }
    }

    pub fn set_tree(&mut self, tree: ScanTree, palette: Palette, map_labels: bool) {
        let root = tree.root;
        let view = tree.build_view(root);
        let tm = render_treemap(&view, self.map_dims().0, self.map_dims().1, palette, map_labels, tree.separator);
        self.tree = Some(tree);
        self.current_dir = root;
        self.current_view = Some(view);
        self.treemap = Some(tm);
        self.treemap_hover = None;
        self.nav_back.clear();
        self.nav_forward.clear();
        self.search_open = false;
        self.search_result = None;
        self.cleanup_open = false;
        self.cleanup_items.clear();
    }

    pub fn navigate_to(&mut self, dir_id: usize, palette: Palette, map_labels: bool) {
        let Some(tree) = &self.tree else { return };
        if dir_id >= tree.nodes.len() || !tree.nodes[dir_id].is_dir || dir_id == self.current_dir {
            return;
        }
        self.nav_back.push(self.current_dir);
        self.nav_forward.clear();
        self.current_dir = dir_id;
        self.refresh_view(palette, map_labels);
    }

    pub fn go_back(&mut self, palette: Palette, map_labels: bool) {
        if let Some(prev) = self.nav_back.pop() {
            self.nav_forward.push(self.current_dir);
            self.current_dir = prev;
            self.refresh_view(palette, map_labels);
        }
    }

    pub fn go_forward(&mut self, palette: Palette, map_labels: bool) {
        if let Some(next) = self.nav_forward.pop() {
            self.nav_back.push(self.current_dir);
            self.current_dir = next;
            self.refresh_view(palette, map_labels);
        }
    }

    pub fn go_up(&mut self, palette: Palette, map_labels: bool) {
        let parent = self
            .tree
            .as_ref()
            .and_then(|t| t.nodes.get(self.current_dir))
            .and_then(|n| n.parent);
        if let Some(p) = parent {
            self.navigate_to(p, palette, map_labels);
        }
    }

    pub fn refresh_view(&mut self, palette: Palette, map_labels: bool) {
        let Some(tree) = &self.tree else {
            self.current_view = None;
            self.treemap = None;
            return;
        };
        let view = tree.build_view(self.current_dir);
        let tm = render_treemap(&view, self.map_dims().0, self.map_dims().1, palette, map_labels, tree.separator);
        self.current_view = Some(view);
        self.treemap = Some(tm);
        self.treemap_hover = None;
    }

    pub fn run_search(&mut self) {
        let Some(tree) = &self.tree else { return };
        self.search_result = Some(search::search_tree(
            tree,
            &self.search_query,
            self.search_kind,
            &self.search_ext,
            self.search_sort,
            250,
        ));
    }
}

pub struct AppState {
    pub handle: Option<AppHandle<AppState>>,
    /// Whether the Activity sections show their move and hide tools.
    pub layout_editing: bool,
    /// The machine whose history the History tab shows ("local" or an SSH machine key);
    /// `None` follows the machine selected in the sidebar.
    pub history_machine: Option<String>,
    /// When the history was last reloaded, so the chart ends at that moment.
    pub history_refreshed_ms: i64,
    /// A pop-up menu Rune hands the app to draw itself, where there are no native menus (Linux).
    pub popup_request: Option<rune::PopupMenuRequest>,
    /// The system appearance the last frame was drawn with, so event handlers can redraw
    /// the treemap in the palette that is on screen.
    pub last_system_dark: std::cell::Cell<bool>,
    pub settings: Settings,
    pub themes: Vec<ThemeDef>,
    pub active_tab: ViewTab,
    pub machine_tab: MachineTab,
    pub is_elevated: bool,

    // Local drive selection & folder override
    pub drives: Vec<DriveInfo>,
    pub local_folder_edit: TextEdit,

    // SSH connection form
    pub ssh: SshConfig,
    pub ssh_host_edit: TextEdit,
    pub ssh_user_edit: TextEdit,
    pub ssh_path_edit: TextEdit,

    // Independent workspaces
    pub local: MachineWorkspace,
    pub remote: MachineWorkspace,

    // Search & Process filter inputs
    pub search_edit: TextEdit,
    pub proc_filter_edit: TextEdit,
    pub proc_sort: ProcSortCol,
    pub proc_sort_desc: bool,

    // History & Events
    pub history: HistoryStore,
    pub history_metric: HistoryMetric,
    pub history_range_secs: i64,
    pub event_filter_kind: Option<EventKind>,
    pub event_filter_severity: Option<EventSeverity>,

    // Dialogs & notices
    pub appearance_open: bool,
    pub theme_pane: crate::ui::theme_edit::ThemePane,
    pub theme_draft: crate::ui::theme_edit::ThemeDraft,
    pub theme_file_edit: TextEdit,
    pub theme_file_msg: Option<crate::ui::theme_edit::PaneMsg>,
    pub confirm: Option<ConfirmAction>,
    pub notice: Option<String>,
}

impl Default for AppState {
    fn default() -> Self {
        Self::new(None)
    }
}

impl AppState {
    pub fn new(handle: Option<AppHandle<AppState>>) -> Self {
        let settings = settings::load_settings();
        let mut themes = theme::built_in_themes();
        let mut settings = settings;
        // Stored themes are checked like files, so a damaged settings file cannot break the app.
        settings.custom_themes = settings
            .custom_themes
            .iter()
            .filter_map(theme::stored_theme)
            .filter(|t| !themes.iter().any(|b| b.id == t.id))
            .collect();
        themes.extend(settings.custom_themes.clone());
        if !themes.iter().any(|t| t.id == settings.theme) {
            settings.theme = "graphite".into();
        }
        let drives = drives::list_drives();
        let is_elevated = drives::is_elevated();
        let mut ssh = SshConfig::default();
        ssh.remote_path = "/".to_string();
        ssh.stay_on_fs = true;
        ssh.fast_helper = true;

        let mut ssh_path_edit = TextEdit::default();
        ssh_path_edit.text = "/".to_string();

        Self {
            layout_editing: false,
            history_machine: None,
            history_refreshed_ms: chrono::Utc::now().timestamp_millis(),
            popup_request: None,
            last_system_dark: std::cell::Cell::new(true),
            handle,
            settings,
            themes,
            active_tab: ViewTab::Activity,
            machine_tab: MachineTab::Local,
            is_elevated,
            drives,
            local_folder_edit: TextEdit::default(),
            ssh,
            ssh_host_edit: TextEdit::default(),
            ssh_user_edit: TextEdit::default(),
            ssh_path_edit,
            local: MachineWorkspace::default(),
            remote: MachineWorkspace::default(),
            search_edit: TextEdit::default(),
            proc_filter_edit: TextEdit::default(),
            proc_sort: ProcSortCol::Memory,
            proc_sort_desc: true,
            history: HistoryStore::for_app(),
            history_metric: HistoryMetric::Cpu,
            history_range_secs: 3600,
            event_filter_kind: None,
            event_filter_severity: None,
            appearance_open: false,
            theme_pane: Default::default(),
            theme_draft: Default::default(),
            theme_file_edit: TextEdit::default(),
            theme_file_msg: None,
            confirm: None,
            notice: None,
        }
    }

    pub fn active_ws(&self) -> &MachineWorkspace {
        match self.machine_tab {
            MachineTab::Local => &self.local,
            MachineTab::Remote => &self.remote,
        }
    }

    pub fn active_ws_mut(&mut self) -> &mut MachineWorkspace {
        match self.machine_tab {
            MachineTab::Local => &mut self.local,
            MachineTab::Remote => &mut self.remote,
        }
    }

    pub fn is_dark(&self, system_dark: bool) -> bool {
        match self.settings.mode {
            AppearanceMode::System => system_dark,
            AppearanceMode::Light => false,
            AppearanceMode::Dark => true,
        }
    }

    /// The palette currently on screen.
    pub fn current_palette(&self) -> Palette {
        self.palette(self.last_system_dark.get())
    }

    pub fn palette(&self, system_dark: bool) -> Palette {
        let dark = self.is_dark(system_dark);
        theme::resolve_palette(&self.shown_theme(), dark)
    }

    pub fn save_prefs(&self) {
        settings::save_settings(&self.settings);
    }

    pub fn rerender_treemaps(&mut self, system_dark: bool) {
        let p = self.palette(system_dark);
        let labels = self.settings.map_labels;
        self.local.refresh_view(p, labels);
        self.remote.refresh_view(p, labels);
    }

    pub fn refresh_drives(&mut self) {
        self.drives = drives::list_drives();
    }

    pub fn start_local_monitor(&mut self) {
        if self.local.monitor_running {
            return;
        }
        self.local.monitor_running = true;
        self.local.monitor_error = None;
        let Some(handle) = self.handle.clone() else {
            return;
        };
        std::thread::Builder::new()
            .name("local-monitor".into())
            .spawn(move || {
                let mut sampler = LocalSampler::new();
                std::thread::sleep(std::time::Duration::from_millis(250));
                loop {
                    let sample = sampler.sample();
                    let still_running = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
                    let flag = still_running.clone();
                    handle.update(move |s, _| {
                        if !s.local.monitor_running {
                            flag.store(false, Ordering::Relaxed);
                            return;
                        }
                        s.local.monitor_ring.push(&sample);
                        s.history.record("local", &sample);
                        s.local.monitor_sample = Some(sample);
                    });
                    std::thread::sleep(std::time::Duration::from_millis(1000));
                    if !still_running.load(Ordering::Relaxed) {
                        break;
                    }
                }
            })
            .ok();
    }

    pub fn stop_active_monitor(&mut self) {
        self.active_ws_mut().monitor_running = false;
    }

    pub fn start_local_scan(&mut self, system_dark: bool) {
        if self.local.scanning {
            return;
        }
        let folder = self.local_folder_edit.text.trim();
        let paths: Vec<PathBuf> = if !folder.is_empty() {
            vec![PathBuf::from(folder)]
        } else {
            self.drives
                .iter()
                .filter(|d| d.selected)
                .map(|d| PathBuf::from(&d.path))
                .collect()
        };
        if paths.is_empty() {
            self.local.scan_error = Some("Select at least one drive or enter a folder.".into());
            return;
        }

        let progress = Arc::new(ScanProgress::default());
        self.local.scanning = true;
        self.local.scan_error = None;
        self.local.scan_status = "Scanning local files...".into();
        self.local.scan_progress = Some(progress.clone());
        self.active_tab = ViewTab::Storage;

        let Some(handle) = self.handle.clone() else {
            return;
        };
        let palette = self.palette(system_dark);
        let map_labels = self.settings.map_labels;

        // Progress poller thread
        let prog_poll = progress.clone();
        let h_poll = handle.clone();
        std::thread::spawn(move || {
            while !prog_poll.done.load(Ordering::Relaxed) && !prog_poll.is_cancelled() {
                std::thread::sleep(std::time::Duration::from_millis(180));
                let (files, dirs, bytes, _) = prog_poll.snapshot();
                h_poll.update(move |s, _| {
                    if s.local.scanning {
                        s.local.scan_status = format!(
                            "Scanning: {} files in {} folders ({})",
                            format_count(files),
                            format_count(dirs),
                            format_bytes(bytes)
                        );
                    }
                });
            }
        });

        // Scanner worker thread
        std::thread::Builder::new()
            .name("local-scanner".into())
            .spawn(move || {
                let res = scanner::scan_local_paths(&paths, progress.clone());
                handle.update(move |s, _| {
                    // A cancelled scan, or one replaced by a newer scan, leaves the status alone.
                    let current = s.local.scan_progress.as_ref().is_some_and(|p| Arc::ptr_eq(p, &progress));
                    if progress.is_cancelled() || !current {
                        return;
                    }
                    s.local.scanning = false;
                    s.local.scan_progress = None;
                    match res {
                        Ok(tree) => {
                            let msg = format!(
                                "Scanned {} files ({})",
                                format_count(tree.nodes[tree.root].files),
                                format_bytes(tree.nodes[tree.root].size)
                            );
                            s.local.scan_status = msg;
                            s.local.set_tree(tree, palette, map_labels);
                        }
                        Err(e) => {
                            s.local.scan_error = Some(e);
                        }
                    }
                });
            })
            .ok();
    }

    pub fn sync_ssh_from_edits(&mut self) {
        self.ssh.host = self.ssh_host_edit.text.trim().to_string();
        self.ssh.user = self.ssh_user_edit.text.trim().to_string();
        let rp = self.ssh_path_edit.text.trim();
        self.ssh.remote_path = if rp.is_empty() { "/".to_string() } else { rp.to_string() };
    }

    pub fn start_remote_scan(&mut self, system_dark: bool) {
        if self.remote.scanning {
            return;
        }
        self.sync_ssh_from_edits();
        let cfg = self.ssh.clone();
        if cfg.host.trim().is_empty() {
            self.remote.scan_error = Some("Enter an SSH host or config alias.".into());
            return;
        }
        let progress = Arc::new(ScanProgress::default());
        self.remote.scanning = true;
        self.remote.scan_error = None;
        self.remote.scan_status = format!("Connecting to {}...", cfg.target_spec());
        self.remote.scan_progress = Some(progress.clone());
        self.active_tab = ViewTab::Storage;

        let Some(handle) = self.handle.clone() else {
            return;
        };
        let palette = self.palette(system_dark);
        let map_labels = self.settings.map_labels;

        std::thread::Builder::new()
            .name("ssh-scanner".into())
            .spawn(move || {
                let res = ssh::scan_remote_ssh(&cfg, progress);
                handle.update(move |s, _| {
                    s.remote.scanning = false;
                    s.remote.scan_progress = None;
                    match res {
                        Ok(tree) => {
                            s.remote.scan_status = format!(
                                "Scanned {} ({})",
                                cfg.target_spec(),
                                format_bytes(tree.nodes[tree.root].size)
                            );
                            s.remote.set_tree(tree, palette, map_labels);
                        }
                        Err(e) => {
                            s.remote.scan_error = Some(e);
                        }
                    }
                });
            })
            .ok();
    }

    pub fn start_remote_monitor(&mut self) {
        self.sync_ssh_from_edits();
        let cfg = self.ssh.clone();
        if cfg.host.trim().is_empty() {
            self.remote.monitor_error = Some("Enter an SSH host first.".into());
            return;
        }
        self.remote.monitor_running = true;
        self.remote.monitor_error = None;
        let Some(handle) = self.handle.clone() else {
            return;
        };
        let machine_key = cfg.machine_key();
        std::thread::Builder::new()
            .name("ssh-monitor".into())
            .spawn(move || loop {
                match ssh::sample_remote_linux(&cfg) {
                    Ok(sample) => {
                        let key = machine_key.clone();
                        let keep = Arc::new(std::sync::atomic::AtomicBool::new(true));
                        let flag = keep.clone();
                        handle.update(move |s, _| {
                            if !s.remote.monitor_running {
                                flag.store(false, Ordering::Relaxed);
                                return;
                            }
                            s.remote.monitor_ring.push(&sample);
                            s.history.record(&key, &sample);
                            s.remote.monitor_sample = Some(sample);
                        });
                        if !keep.load(Ordering::Relaxed) {
                            break;
                        }
                    }
                    Err(e) => {
                        handle.update(move |s, _| {
                            s.remote.monitor_running = false;
                            s.remote.monitor_error = Some(e);
                        });
                        break;
                    }
                }
                std::thread::sleep(std::time::Duration::from_secs(2));
            })
            .ok();
    }

    pub fn cancel_active_scan(&mut self) {
        if let Some(p) = &self.active_ws().scan_progress {
            p.cancel();
        }
        self.active_ws_mut().scanning = false;
        self.active_ws_mut().scan_status = "Scan cancelled.".into();
    }

    pub fn open_cleanup(&mut self) {
        if self.machine_tab != MachineTab::Local {
            return;
        }
        let items = self
            .local
            .tree
            .as_ref()
            .and_then(|t| cleanup::analyze_cleanup(t).ok())
            .map(|r| r.items)
            .unwrap_or_default();
        self.local.cleanup_items = items;
        self.local.cleanup_open = true;
        self.local.search_open = false;
    }

    pub fn execute_confirmed(&mut self, system_dark: bool) {
        let Some(action) = self.confirm.take() else {
            return;
        };
        let palette = self.palette(system_dark);
        let map_labels = self.settings.map_labels;
        match action {
            ConfirmAction::DeleteTrash { node_id, path, .. } => {
                let res = match &mut self.local.tree {
                    Some(tree) => delete::delete_node(tree, node_id, false),
                    None => Err("Scan this computer first.".to_string()),
                };
                match res {
                    Ok(_) => {
                        self.local.refresh_view(palette, map_labels);
                        self.notice = Some(format!("Moved {path} to Recycle Bin."));
                    }
                    Err(e) => self.notice = Some(e),
                }
            }
            ConfirmAction::DeletePermanent { node_id, path, .. } => {
                let res = match &mut self.local.tree {
                    Some(tree) => delete::delete_node(tree, node_id, true),
                    None => Err("Scan this computer first.".to_string()),
                };
                match res {
                    Ok(_) => {
                        self.local.refresh_view(palette, map_labels);
                        self.notice = Some(format!("Permanently deleted {path}."));
                    }
                    Err(e) => self.notice = Some(e),
                }
            }
            ConfirmAction::EndProcess { pid, name, force } => {
                match monitor::end_local_process(pid, force) {
                    Ok(()) => {
                        self.notice = Some(format!(
                            "{} process {name} (PID {pid}).",
                            if force { "Force ended" } else { "Ended" }
                        ));
                    }
                    Err(e) => self.notice = Some(e),
                }
            }
            ConfirmAction::ExecuteCleanup { .. } => {
                if let Some(tree) = &mut self.local.tree {
                    let items = self.local.cleanup_items.clone();
                    let (freed, removed, errs) = cleanup::execute_cleanup(&items, tree);
                    self.local.cleanup_items = cleanup::analyze_cleanup(tree).map(|r| r.items).unwrap_or_default();
                    self.local.refresh_view(palette, map_labels);
                    if errs.is_empty() {
                        self.notice = Some(format!(
                            "Cleared {removed} items and freed {}.",
                            format_bytes(freed)
                        ));
                    } else {
                        self.notice = Some(format!(
                            "Freed {} ({removed} removed, {} errors).",
                            format_bytes(freed),
                            errs.len()
                        ));
                    }
                }
            }
            ConfirmAction::ClearHistory { machine, label } => {
                self.history.clear_machine(&machine);
                self.history_refreshed_ms = chrono::Utc::now().timestamp_millis();
                self.notice = Some(format!("Cleared the history of {label}."));
            }
            ConfirmAction::DeleteTheme { id, .. } => {
                self.delete_custom_theme(&id);
            }
        }
    }

    /// The status bar line under the window, worded like the original app's footer.
    pub fn footer_line(&self) -> String {
        let ws = self.active_ws();
        if ws.scanning {
            return "Scanning…".to_string();
        }
        let Some(tree) = &ws.tree else {
            return String::new();
        };
        let root = &tree.nodes[tree.root];
        let how = match self.machine_tab {
            MachineTab::Local => "(file sizes) · scanned on this pc",
            MachineTab::Remote => "on disk · aggregated on the server",
        };
        format!("{} files · {} {how}", format_count(root.files), format_bytes(root.size))
    }

    /// Populates realistic sample data for headless `--snap` scenes and visual tests.
    pub fn load_demo_data(&mut self, system_dark: bool) {
        let mut t = ScanTree::new_root("C:\\".into(), "C:\\".into(), true);
        let users = t.add_node(0, "Users".into(), "C:\\Users".into(), 0, true, false);
        let dev = t.add_node(users, "Projects".into(), "C:\\Users\\Projects".into(), 0, true, false);
        let nm = t.add_node(dev, "node_modules".into(), "C:\\Users\\Projects\\node_modules".into(), 0, true, false);
        t.add_node(nm, "bundle.js".into(), "C:\\Users\\Projects\\node_modules\\bundle.js".into(), 4_200_000_000, false, false);
        let target = t.add_node(dev, "target".into(), "C:\\Users\\Projects\\target".into(), 0, true, false);
        t.add_node(target, "debug.pdb".into(), "C:\\Users\\Projects\\target\\debug.pdb".into(), 6_800_000_000, false, false);
        let media = t.add_node(users, "Videos".into(), "C:\\Users\\Videos".into(), 0, true, false);
        t.add_node(media, "demo_4k.mp4".into(), "C:\\Users\\Videos\\demo_4k.mp4".into(), 18_500_000_000, false, false);
        t.add_node(media, "capture.mkv".into(), "C:\\Users\\Videos\\capture.mkv".into(), 11_200_000_000, false, false);
        let games = t.add_node(0, "Games".into(), "C:\\Games".into(), 0, true, false);
        t.add_node(games, "assets.pak".into(), "C:\\Games\\assets.pak".into(), 32_400_000_000, false, false);
        t.add_node(games, "textures.bin".into(), "C:\\Games\\textures.bin".into(), 14_100_000_000, false, false);
        let win = t.add_node(0, "Windows".into(), "C:\\Windows".into(), 0, true, false);
        t.add_node(win, "WinSxS.dat".into(), "C:\\Windows\\WinSxS.dat".into(), 9_400_000_000, false, false);
        t.add_node(0, "hiberfil.sys".into(), "C:\\hiberfil.sys".into(), 12_800_000_000, false, false);
        t.add_node(0, "pagefile.sys".into(), "C:\\pagefile.sys".into(), 8_000_000_000, false, false);
        t.finalize();
        t.source_note = "Demo scan".into();

        let p = self.palette(system_dark);
        let labels = self.settings.map_labels;
        self.local.set_tree(t, p, labels);

        // Demo monitor sample + sparkline
        for i in 0..40 {
            let cpu = 22.0 + ((i as f32 * 0.35).sin() * 14.0) + (i as f32 * 0.2);
            let sample = MonitorSample {
                timestamp_ms: chrono::Utc::now().timestamp_millis() - (40 - i) * 1000,
                host_name: "WORKSTATION".into(),
                os_name: "Windows 11 Pro 26H2 (build 26300)".into(),
                uptime_secs: 2 * 86400 + 18 * 3600,
                cpu_brand: "AMD Ryzen 5 3400G with Radeon Vega Graphics".into(),
                cpu_pct: cpu,
                cpu_user_pct: cpu * 0.62,
                cpu_kernel_pct: cpu * 0.38,
                per_core: (0..8)
                    .map(|c| (cpu + ((c as f32 * 1.1 + i as f32 * 0.3).sin() * 22.0)).clamp(3.0, 96.0))
                    .collect(),
                mem_total: 16 * 1024 * 1024 * 1024,
                mem_used: 9 * 1024 * 1024 * 1024 + (i as u64 * 12_000_000),
                mem_available: 7 * 1024 * 1024 * 1024,
                mem_cached: 4 * 1024 * 1024 * 1024,
                swap_total: 27 * 1024 * 1024 * 1024,
                swap_used: 15 * 1024 * 1024 * 1024,
                gpus: vec![monitor::GpuSample {
                    name: "NVIDIA Quadro K2200".into(),
                    vendor: "NVIDIA".into(),
                    util_pct: 12.0 + (i as f32 * 0.25).cos() * 8.0,
                    mem_used_mb: 2048,
                    mem_total_mb: 4096,
                    temp_c: None,
                    power_w: None,
                    ..Default::default()
                }],
                net_rx_bps: 10_500.0 + ((i as f64 * 0.9).sin().abs() * 35_000.0),
                net_tx_bps: 345.0 + ((i as f64 * 0.7).cos().abs() * 1_800.0),
                interfaces: vec![
                    monitor::NetIfaceSample {
                        name: "Ethernet".into(),
                        rx_bps: 10_500.0,
                        tx_bps: 345.0,
                        total_rx: 18_800_000_000,
                        total_tx: 24_800_000_000,
                    },
                    monitor::NetIfaceSample {
                        name: "Tailscale".into(),
                        rx_bps: 0.0,
                        tx_bps: 0.0,
                        total_rx: 580_000_000,
                        total_tx: 784_000_000,
                    },
                    monitor::NetIfaceSample {
                        name: "vEthernet (Default Switch)".into(),
                        rx_bps: 0.0,
                        tx_bps: 0.0,
                        total_rx: 0,
                        total_tx: 566_000,
                    },
                ],
                total_process_count: 226,
                processes: vec![
                    monitor::ProcessSample {
                        pid: 4120,
                        name: "rustc.exe".into(),
                        user: "Lenovo".into(),
                        cpu_pct: 18.4,
                        mem_bytes: 2_450_000_000,
                        start_time: 100,
                        ..Default::default()
                    },
                    monitor::ProcessSample {
                        pid: 8824,
                        name: "chrome.exe".into(),
                        user: "Lenovo".into(),
                        cpu_pct: 6.2,
                        mem_bytes: 3_810_000_000,
                        start_time: 100,
                        ..Default::default()
                    },
                    monitor::ProcessSample {
                        pid: 2210,
                        name: "kamkmdirstat-rune.exe".into(),
                        user: "Lenovo".into(),
                        cpu_pct: 1.4,
                        mem_bytes: 112_000_000,
                        start_time: 100,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            };
            self.local.monitor_ring.push(&sample);
            self.history.record("local", &sample);
            self.local.monitor_sample = Some(sample);
        }
        self.local.monitor_running = true;
    }
}
