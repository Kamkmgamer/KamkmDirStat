//! Application state for KamkmDirStat on Rune.
//! Both This PC and SSH server keep independent scan trees, navigation history,
//! and live monitor sessions, so switching tabs never discards background work.

use crate::backend::drives::{self, DriveInfo};
use crate::backend::history::{EventKind, EventSeverity, HistoryStore};
use crate::backend::monitor::{
    self, LocalSampler, MonitorHistoryRing, MonitorSample,
};
use crate::backend::scanner::ScanProgress;
use crate::backend::ssh::{self, SshConfig};
use crate::backend::tree::ScanTree;
use crate::format::format_bytes;
use crate::settings::{self, Settings};
use crate::theme::{self, AppearanceMode, Palette, ThemeDef};
use crate::ui::storage_state::{self, StorageUi, StorageWs};
use rune::{AppHandle, TextEdit};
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
    EndProcess { pid: u32, name: String, force: bool },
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
    pub scanning: bool,
    pub scan_progress: Option<Arc<ScanProgress>>,
    pub scan_status: String,
    pub scan_error: Option<String>,

    /// The Storage view of this machine: its scan results, open folder, map, search and
    /// Clean up (see `storage_state`).
    pub storage: StorageWs,

    // Live monitor
    pub monitor_running: bool,
    pub monitor_sample: Option<MonitorSample>,
    pub monitor_ring: MonitorHistoryRing,
    pub monitor_error: Option<String>,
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
    /// The Storage view's confirmation dialog and toast (see `storage_state`).
    pub storage_ui: StorageUi,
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
            storage_ui: StorageUi::default(),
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
        self.last_system_dark.set(system_dark);
        storage_state::rerender_maps(self);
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

    /// Scans the ticked drives or the typed folder (see `storage_state::start_local_scan`).
    /// The map is drawn in the palette on screen when the results arrive.
    pub fn start_local_scan(&mut self) {
        storage_state::start_local_scan(self);
    }

    pub fn sync_ssh_from_edits(&mut self) {
        self.ssh.host = self.ssh_host_edit.text.trim().to_string();
        self.ssh.user = self.ssh_user_edit.text.trim().to_string();
        let rp = self.ssh_path_edit.text.trim();
        self.ssh.remote_path = if rp.is_empty() { "/".to_string() } else { rp.to_string() };
    }

    pub fn start_remote_scan(&mut self, _system_dark: bool) {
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
                            storage_state::set_tree(s, MachineTab::Remote, tree, None);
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
        storage_state::cancel_scan(self);
    }

    pub fn execute_confirmed(&mut self, _system_dark: bool) {
        let Some(action) = self.confirm.take() else {
            return;
        };
        match action {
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
        storage_state::footer(self)
    }

    /// Populates realistic sample data for headless `--snap` scenes and visual tests.
    /// The demo scan uses this platform's paths, so Clean up finds its node_modules and
    /// Cargo target folders on Windows, Linux and macOS alike.
    /// Shows a local scan in progress, for the scanning scene: nothing is read from disk.
    pub fn demo_scanning(&mut self) {
        let progress = Arc::new(ScanProgress::default());
        progress.files.store(184_233, Ordering::Relaxed);
        progress.dirs.store(21_906, Ordering::Relaxed);
        progress.bytes.store(96 * 1024 * 1024 * 1024, Ordering::Relaxed);
        progress.expected_bytes.store(240 * 1024 * 1024 * 1024, Ordering::Relaxed);
        let root = if cfg!(windows) { "C:\\" } else { "/" };
        let sep = std::path::MAIN_SEPARATOR.to_string();
        progress.set_current_path(&format!("{root}{}", ["Users", "Projects", "node_modules", "typescript", "lib"].join(&sep)));
        self.local.scanning = true;
        self.local.scan_status = "Scanning…".into();
        self.local.scan_progress = Some(progress);
        self.local.storage.placeholder =
            Some(storage_state::Placeholder { text: format!("Scanning {}…", storage_state::local_name_lower()), done: false });
    }

    pub fn load_demo_data(&mut self, _system_dark: bool) {
        let tree = demo_tree();
        let dir = std::env::temp_dir().join("kamkmdirstat-demo-scans");
        storage_state::set_tree(self, MachineTab::Local, tree, Some(dir));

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

/// The demo scan: a drive with projects, videos, games and system files, with this
/// platform's root and separators.
pub fn demo_tree() -> ScanTree {
    let sep = std::path::MAIN_SEPARATOR.to_string();
    let root = if cfg!(windows) { "C:\\".to_string() } else { "/".to_string() };
    let mut t = ScanTree::new_root(root.clone(), root.clone(), true);
    let path = |parts: &[&str]| format!("{root}{}", parts.join(&sep));
    let users = t.add_node(0, "Users".into(), path(&["Users"]), 0, true, false);
    let dev = t.add_node(users, "Projects".into(), path(&["Users", "Projects"]), 0, true, false);
    t.add_node(dev, "Cargo.toml".into(), path(&["Users", "Projects", "Cargo.toml"]), 1_200, false, false);
    let nm = t.add_node(dev, "node_modules".into(), path(&["Users", "Projects", "node_modules"]), 0, true, false);
    t.add_node(nm, "bundle.js".into(), path(&["Users", "Projects", "node_modules", "bundle.js"]), 4_200_000_000, false, false);
    let target = t.add_node(dev, "target".into(), path(&["Users", "Projects", "target"]), 0, true, false);
    t.add_node(target, "debug.pdb".into(), path(&["Users", "Projects", "target", "debug.pdb"]), 6_800_000_000, false, false);
    let media = t.add_node(users, "Videos".into(), path(&["Users", "Videos"]), 0, true, false);
    t.add_node(media, "demo_4k.mp4".into(), path(&["Users", "Videos", "demo_4k.mp4"]), 18_500_000_000, false, false);
    t.add_node(media, "capture.mkv".into(), path(&["Users", "Videos", "capture.mkv"]), 11_200_000_000, false, false);
    let games = t.add_node(0, "Games".into(), path(&["Games"]), 0, true, false);
    t.add_node(games, "assets.pak".into(), path(&["Games", "assets.pak"]), 32_400_000_000, false, false);
    t.add_node(games, "textures.bin".into(), path(&["Games", "textures.bin"]), 14_100_000_000, false, false);
    let sys = t.add_node(0, "System files".into(), path(&["System files"]), 0, true, false);
    t.add_node(sys, "WinSxS.dat".into(), path(&["System files", "WinSxS.dat"]), 9_400_000_000, false, false);
    t.add_node(0, "hiberfil.sys".into(), path(&["hiberfil.sys"]), 12_800_000_000, false, false);
    t.add_node(0, "pagefile.sys".into(), path(&["pagefile.sys"]), 8_000_000_000, false, false);
    t.finalize();
    t.source_note = "Demo scan".into();
    t
}
