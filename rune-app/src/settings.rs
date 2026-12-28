//! The app's preferences, kept as one JSON object in `settings-rune.json` in the user's
//! configuration folder (`<config>/KamkmDirStat`, beside the Go app's `settings.json`, whose
//! shape differs).
//!
//! Saving writes a temporary file beside the old one and renames it over it, so an
//! interrupted save leaves the previous settings intact (Go: `saveSettings`). Loading is
//! tolerant: a value of the wrong type falls back to its default without losing the rest,
//! a damaged theme in the list is dropped alone, and keys this version does not know are
//! kept and written back.

use crate::theme::{AppearanceMode, ThemeDef};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The largest settings file that is read or written (Go: `settingsLimit`).
pub const SETTINGS_LIMIT: usize = 512 << 10;
/// The settings file's name.
pub const SETTINGS_FILE: &str = "settings-rune.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Renderer {
    Auto,
    Cpu,
    Gpu,
}

impl Default for Renderer {
    fn default() -> Self {
        // Let Rune promote the window to hardware rendering when available.
        // Respect explicit CPU and GPU choices from previously saved settings.
        Self::Auto
    }
}

impl Renderer {
    pub fn startup(self) -> rune::CpuFirst {
        match self {
            Self::Auto => rune::CpuFirst::Auto,
            Self::Cpu => rune::CpuFirst::Only,
            Self::Gpu => rune::CpuFirst::Off,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExplorerLayout {
    List,
    Grid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "StoredView")]
pub struct ExplorerView {
    pub layout: ExplorerLayout,
    pub zoom: u16,
}

impl Default for ExplorerView {
    fn default() -> Self {
        Self { layout: ExplorerLayout::List, zoom: 100 }
    }
}

impl ExplorerView {
    const SIZES: [u16; 9] = [70, 85, 100, 115, 130, 150, 175, 200, 225];
    const FIRST_GRID: usize = 3;

    fn at(index: usize) -> Self {
        let layout = if index < Self::FIRST_GRID { ExplorerLayout::List } else { ExplorerLayout::Grid };
        Self { layout, zoom: Self::SIZES[index] }
    }

    pub fn switch_to(self, layout: ExplorerLayout) -> Self {
        if layout == self.layout {
            return self;
        }
        match layout {
            ExplorerLayout::List => Self::default(),
            ExplorerLayout::Grid => Self::at(Self::FIRST_GRID),
        }
    }

    pub fn step(self, delta: i32) -> Self {
        let current = Self::SIZES.iter().position(|&size| size == self.zoom).unwrap_or(2);
        let next = current.saturating_add_signed(delta as isize).min(Self::SIZES.len() - 1);
        if next == current {
            return self;
        }
        Self::at(next)
    }
}

// The same conversion applies to saved macros and the last open folder view.
#[derive(Deserialize)]
#[serde(untagged)]
enum StoredView {
    Sized { layout: ExplorerLayout, zoom: u16 },
    Legacy(String),
}

impl TryFrom<StoredView> for ExplorerView {
    type Error = &'static str;

    fn try_from(stored: StoredView) -> Result<Self, Self::Error> {
        use ExplorerLayout::*;
        let (layout, zoom) = match stored {
            StoredView::Sized { layout, zoom } => (layout, zoom),
            StoredView::Legacy(name) => match name.as_str() {
                "Details" => (List, 100),
                "Compact" => (List, 70),
                "Tiles" => (Grid, 100),
                "Gallery" => (Grid, 175),
                _ => return Err("unknown Explorer view"),
            },
        };
        // Earlier versions allowed any size in either layout. Preserve the
        // chosen layout at its closest supported size, including in macros.
        let index = (0..Self::SIZES.len()).min_by_key(|&i| Self::SIZES[i].abs_diff(zoom)).unwrap();
        Ok(Self::at(index).switch_to(layout))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExplorerMacro {
    pub path: String,
    pub filter: String,
    pub sort: crate::backend::explorer::Sort,
    pub descending: bool,
    pub view: ExplorerView,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExplorerSession {
    pub name: String,
    pub tabs: Vec<String>,
    #[serde(default)]
    pub active: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpdatePolicy {
    Off,
    #[default]
    Notify,
    Automatic,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChartSmoothing {
    Raw,
    #[default]
    Balanced,
    Smooth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PerformanceProfile {
    PowerSaver,
    Balanced,
    Performance,
}

impl PerformanceProfile {
    pub const ALL: [Self; 3] = [Self::PowerSaver, Self::Balanced, Self::Performance];

    /// Activity and live History refresh intervals in milliseconds.
    pub const fn intervals(self) -> (u64, u64) {
        match self {
            Self::PowerSaver => (5000, 10000),
            Self::Balanced => (1000, 5000),
            Self::Performance => (100, 100),
        }
    }
}

fn default_history_refresh() -> u64 { PerformanceProfile::Balanced.intervals().1 }
fn default_activity_refresh() -> u64 { PerformanceProfile::Balanced.intervals().0 }

/// Milliseconds, rounded to one tenth of a second.
pub fn refresh_ms(value: u64) -> u64 {
    (value.clamp(100, 10_000) + 50) / 100 * 100
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    #[serde(default)]
    pub storage_tools: StorageTools,
    #[serde(default)]
    pub chart_smoothing: ChartSmoothing,
    #[serde(default)]
    pub restore_session: bool,
    #[serde(default = "default_true")]
    pub close_to_tray: bool,
    #[serde(default)]
    pub keybindings: BTreeMap<String, String>,
    #[serde(default)]
    pub show_fps: bool,
    #[serde(default)]
    pub keep_scan_history: bool,
    #[serde(default)]
    pub remember_folder_views: bool,
    #[serde(default)]
    pub folder_views: BTreeMap<String, ExplorerView>,
    #[serde(default)]
    pub renderer: Renderer,
    #[serde(default = "default_activity_refresh")]
    pub activity_refresh_ms: u64,
    #[serde(default = "default_history_refresh")]
    pub history_refresh_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    custom_refresh_ms: Option<(u64, u64)>,
    #[serde(default)]
    pub updates: UpdatePolicy,
    #[serde(default)]
    pub explorer_view: ExplorerView,
    #[serde(default = "default_true")]
    pub thumbnails: bool,
    #[serde(default)]
    pub explorer_macros: BTreeMap<u8, ExplorerMacro>,
    #[serde(default)]
    pub file_tags: BTreeMap<String, String>,
    #[serde(default)]
    pub explorer_sessions: Vec<ExplorerSession>,
    #[serde(default)]
    pub mode: AppearanceMode,
    #[serde(default = "default_theme_id")]
    pub theme: String,
    #[serde(default)]
    pub custom_themes: Vec<ThemeDef>,
    #[serde(default = "default_true")]
    pub map_labels: bool,
    #[serde(default = "default_split")]
    pub split: f32,
    #[serde(default = "default_true")]
    pub sidebar_open: bool,
    #[serde(default)]
    pub favorites: Vec<String>,
    /// The last connection: "local" or "remote" (Go: `target`).
    #[serde(default = "default_target")]
    pub last_target: String,
    #[serde(default)]
    pub activity_layout: ActivityLayout,
    /// The last view tab shown (such as "Activity" or "History"); empty for the default.
    #[serde(default)]
    pub last_tab: String,
    /// The History chart's metric: "cpu", "memory", "gpu" or "network" (Go: `historyMetric`).
    #[serde(default = "default_history_metric")]
    pub history_metric: String,
    /// Pop up first-run alerts (Go: `alertFirstRun`). Events are recorded either way.
    #[serde(default = "default_true")]
    pub alert_first_run: bool,
    /// Pop up unsigned-program alerts (Go: `alertUnsigned`).
    #[serde(default = "default_true")]
    pub alert_unsigned: bool,
    /// Pop up high CPU/memory/GPU alerts (Go: `alertResource`).
    #[serde(default = "default_true")]
    pub alert_resource: bool,
    /// How the app last coloured the window, so the frame can match the theme before the
    /// first frame is drawn (Go: `window`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowLook>,
    /// Keys this version does not know, kept so a save does not drop them.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// The order, visibility and sizes of the Activity sections, as the original's
/// `activityLayout`. An empty order means the default one.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ActivityLayout {
    #[serde(default)]
    pub order: Vec<String>,
    #[serde(default)]
    pub hidden: Vec<String>,
    /// The layout version; 2 stores sizes in grid cells (Go: `v`).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub v: u32,
    /// Section sizes in grid columns and rows, by section id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sizes: BTreeMap<String, CardSize>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardSize {
    pub w: i32,
    pub h: i32,
}

/// The window's colours (Go: `windowLook`), each `#rrggbb`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowLook {
    pub dark: bool,
    pub background: String,
    pub caption: String,
    pub text: String,
}

fn is_zero(v: &u32) -> bool {
    *v == 0
}

fn default_theme_id() -> String {
    "graphite".to_string()
}

fn default_true() -> bool {
    true
}

fn default_split() -> f32 {
    0.44
}

fn default_target() -> String {
    "local".to_string()
}

fn default_history_metric() -> String {
    "cpu".to_string()
}

impl Settings {
    // Derive the selection from the live values so older files and manual
    // adjustments never leave a stale profile name in the UI.
    pub fn performance_profile(&self) -> Option<PerformanceProfile> {
        PerformanceProfile::ALL.into_iter().find(|p| {
            p.intervals() == (self.activity_refresh_ms, self.history_refresh_ms)
        })
    }

    pub fn has_custom_refresh(&self) -> bool {
        self.custom_refresh_ms.is_some() || self.performance_profile().is_none()
    }

    pub fn set_performance_profile(&mut self, profile: Option<PerformanceProfile>) {
        if self.performance_profile().is_none() {
            self.custom_refresh_ms = Some((self.activity_refresh_ms, self.history_refresh_ms));
        }
        if let Some((activity, history)) = profile.map(PerformanceProfile::intervals).or(self.custom_refresh_ms) {
            self.activity_refresh_ms = refresh_ms(activity);
            self.history_refresh_ms = refresh_ms(history);
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            renderer: Renderer::default(),
            chart_smoothing: ChartSmoothing::default(),
            restore_session: false,
            close_to_tray: true,
            keybindings: BTreeMap::new(),
            show_fps: false,
            storage_tools: StorageTools::default(),
            keep_scan_history: false,
            remember_folder_views: false,
            folder_views: BTreeMap::new(),
            activity_refresh_ms: default_activity_refresh(),
            history_refresh_ms: default_history_refresh(),
            custom_refresh_ms: None,
            updates: UpdatePolicy::default(),
            explorer_view: ExplorerView::default(),
            thumbnails: true,
            explorer_macros: BTreeMap::new(),
            file_tags: BTreeMap::new(),
            explorer_sessions: Vec::new(),
            mode: AppearanceMode::System,
            theme: default_theme_id(),
            custom_themes: Vec::new(),
            map_labels: true,
            split: 0.44,
            sidebar_open: true,
            favorites: Vec::new(),
            last_target: default_target(),
            activity_layout: ActivityLayout::default(),
            last_tab: String::new(),
            history_metric: default_history_metric(),
            alert_first_run: true,
            alert_unsigned: true,
            alert_resource: true,
            window: None,
            extra: Map::new(),
        }
    }
}

pub fn settings_dir() -> PathBuf {
    // Tests press buttons that save settings; keep them away from the user's own file.
    if cfg!(test) {
        return std::env::temp_dir().join("kamkmdirstat-rune-tests");
    }
    user_config_dir().unwrap_or_else(|| PathBuf::from(".")).join("KamkmDirStat")
}

/// The per-user configuration folder, as Go's `os.UserConfigDir`: `%AppData%` on Windows (read
/// from the environment, so both apps follow it the same way), `~/Library/Application Support`
/// on macOS, `$XDG_CONFIG_HOME` or `~/.config` elsewhere.
fn user_config_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        if let Some(d) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(d));
        }
    }
    dirs::config_dir()
}

pub fn settings_path() -> PathBuf {
    settings_dir().join(SETTINGS_FILE)
}

/// Tests and headless screenshot runs (`KAMKM_THEME`/`KAMKM_MODE`) use default settings and
/// never write the user's settings file.
fn settings_isolated() -> bool {
    cfg!(test) || std::env::var_os("KAMKM_THEME").is_some() || std::env::var_os("KAMKM_MODE").is_some()
}

/// The saved settings, or the defaults when there are none or they cannot be used.
pub fn load_settings() -> Settings {
    if settings_isolated() {
        return Settings::default();
    }
    load_settings_from(&settings_path())
}

enum PrefsMessage {
    Save(Box<Settings>),
    Flush(std::sync::mpsc::Sender<()>),
}

static WRITER: std::sync::OnceLock<Option<std::sync::mpsc::Sender<PrefsMessage>>> = std::sync::OnceLock::new();

/// Keep disk flushes off the input thread. A burst of changes needs only the latest snapshot.
pub fn save_settings(s: &Settings) {
    if settings_isolated() { return; }
    let writer = WRITER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new().name("preferences".into()).spawn(move || {
            while let Ok(msg) = rx.recv() {
                let mut latest = None;
                let mut flush = None;
                let mut current = msg;
                let max_wait = std::time::Instant::now() + std::time::Duration::from_millis(500);
                loop {
                    match current {
                        PrefsMessage::Save(s) => latest = Some(s),
                        PrefsMessage::Flush(ack) => { flush = Some(ack); break; }
                    }
                    let remaining = max_wait.saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() { break; }
                    let wait = remaining.min(std::time::Duration::from_millis(60));
                    let Ok(next) = rx.recv_timeout(wait) else { break };
                    current = next;
                }
                if let Some(settings) = latest {
                    let _ = try_save_settings(&settings);
                }
                if let Some(ack) = flush { let _ = ack.send(()); }
            }
        }).ok()?;
        Some(tx)
    });
    if !writer.as_ref().is_some_and(|w| w.send(PrefsMessage::Save(Box::new(s.clone()))).is_ok()) {
        let _ = try_save_settings(s);
    }
}

pub fn flush_settings() {
    if let Some(Some(writer)) = WRITER.get() {
        let (tx, rx) = std::sync::mpsc::channel();
        if writer.send(PrefsMessage::Flush(tx)).is_ok() { let _ = rx.recv(); }
    }
}

/// Saves the settings and says why it failed, if it did.
pub fn try_save_settings(s: &Settings) -> Result<(), String> {
    if settings_isolated() {
        return Ok(());
    }
    save_settings_to(&settings_dir(), s)
}

/// Reads settings from a file: the defaults when it is missing, too large or not a JSON
/// object, and otherwise every value that can be used (see [`parse_settings`]).
pub fn load_settings_from(path: &Path) -> Settings {
    match fs::read(path) {
        Ok(bytes) => parse_settings(&bytes).unwrap_or_default(),
        Err(_) => Settings::default(),
    }
}

/// Reads settings tolerantly. Returns None when the text is too large or not a JSON object.
/// A value that cannot be used is replaced by its default; in a list (such as the custom
/// themes) only the entries that cannot be used are dropped.
pub fn parse_settings(bytes: &[u8]) -> Option<Settings> {
    if bytes.len() > SETTINGS_LIMIT {
        return None;
    }
    let Ok(Value::Object(mut loaded)) = serde_json::from_slice::<Value>(bytes) else { return None };
    for (old, key) in [("activityRefresh", "activityRefreshMs"), ("historyRefresh", "historyRefreshMs")] {
        let seconds = loaded.remove(old).and_then(|v| v.as_u64());
        if let Some(ms) = loaded.get(key).and_then(Value::as_u64).or_else(|| seconds.map(|v| v.saturating_mul(1000))) {
            loaded.insert(key.into(), refresh_ms(ms).into());
        }
    }
    // The fast path: everything is usable.
    if let Ok(s) = serde_json::from_value::<Settings>(Value::Object(loaded.clone())) {
        return Some(s);
    }
    let Ok(Value::Object(mut base)) = serde_json::to_value(Settings::default()) else {
        return Some(Settings::default());
    };
    let usable = |m: &Map<String, Value>| serde_json::from_value::<Settings>(Value::Object(m.clone())).is_ok();
    for (key, value) in loaded {
        let mut candidate = base.clone();
        candidate.insert(key.clone(), value.clone());
        if usable(&candidate) {
            base = candidate;
            continue;
        }
        if let Value::Array(items) = value {
            let mut kept = Vec::new();
            for item in items {
                kept.push(item);
                candidate.insert(key.clone(), Value::Array(kept.clone()));
                if !usable(&candidate) {
                    kept.pop();
                }
            }
            candidate.insert(key, Value::Array(kept));
            if usable(&candidate) {
                base = candidate;
            }
        }
    }
    serde_json::from_value(Value::Object(base)).ok()
}

static SAVE_LOCK: Mutex<()> = Mutex::new(());

/// Writes the settings into `dir`: a temporary file beside the old one, flushed to disk and
/// renamed over it, so an interrupted save leaves the previous settings intact.
pub fn save_settings_to(dir: &Path, s: &Settings) -> Result<(), String> {
    let json = serde_json::to_string_pretty(s).map_err(|e| e.to_string())?;
    if json.len() > SETTINGS_LIMIT {
        return Err("the settings are too large to save".into());
    }
    let _guard = SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let tmp = dir.join(format!(
        "settings-rune-{}-{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let result = (|| -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(json.as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, dir.join(SETTINGS_FILE))
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(())
}

/// Reads a colour written as `#rrggbb` (Go: `parseHexColor`).
#[allow(dead_code)] // used when the window frame follows the saved look (later round)
pub fn parse_hex_color(s: &str) -> Option<(u8, u8, u8)> {
    let hex = s.strip_prefix('#')?;
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let v = u32::from_str_radix(hex, 16).ok()?;
    Some(((v >> 16) as u8, (v >> 8) as u8, v as u8))
}

#[allow(dead_code)]
impl WindowLook {
    /// The background colour, when it is a valid `#rrggbb`.
    pub fn background_rgb(&self) -> Option<(u8, u8, u8)> {
        parse_hex_color(&self.background)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(s: &Settings) -> Value {
        serde_json::to_value(s).unwrap()
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static N: AtomicU64 = AtomicU64::new(0);
            let p = std::env::temp_dir().join(format!(
                "kds-settings-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&p);
            Self(p.join("KamkmDirStat"))
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            if let Some(parent) = self.0.parent() {
                let _ = fs::remove_dir_all(parent);
            }
        }
    }

    #[test]
    fn zoom_crosses_the_layout_boundary_in_both_directions() {
        let list = ExplorerView::default();
        let grid = list.step(1);
        assert_eq!(grid, ExplorerView { layout: ExplorerLayout::Grid, zoom: 115 });
        assert_eq!(grid.step(-1), list);
        assert_eq!(list.step(-2).step(8), grid.step(5));
        assert_eq!(grid.step(5).step(-8), list.step(-2));
        assert_eq!(list.step(i32::MAX).zoom, 225);
        assert_eq!(grid.step(i32::MIN).zoom, 70);
        for (old, expected) in [
            (r#"{"layout":"List","zoom":150}"#, list),
            (r#"{"layout":"Grid","zoom":85}"#, grid),
        ] {
            assert_eq!(serde_json::from_str::<ExplorerView>(old).unwrap(), expected);
        }
    }

    #[test]
    fn legacy_folder_views_migrate_in_settings_and_macros() {
        for (name, layout, zoom) in [
            ("Compact", ExplorerLayout::List, 70),
            ("Details", ExplorerLayout::List, 100),
            ("Tiles", ExplorerLayout::Grid, 115),
            ("Gallery", ExplorerLayout::Grid, 175),
        ] {
            let old = serde_json::json!({
                "explorerView": name,
                "explorerMacros": { "1": {
                    "path": "sample", "filter": "", "sort": "Name", "descending": false, "view": name
                }}
            });
            let settings = parse_settings(&serde_json::to_vec(&old).unwrap()).unwrap();
            let expected = ExplorerView { layout, zoom };
            assert_eq!(settings.explorer_view, expected);
            assert_eq!(settings.explorer_macros[&1].view, expected);
            let restored = parse_settings(&serde_json::to_vec(&settings).unwrap()).unwrap();
            assert_eq!(restored.explorer_view, expected);
            assert_eq!(restored.explorer_macros[&1].view, expected);
        }
    }

    #[test]
    fn profiles_keep_existing_custom_intervals_across_restarts() {
        use PerformanceProfile::*;
        let mut s = parse_settings(br#"{"renderer":"Cpu","activityRefresh":1,"historyRefresh":2,"thumbnails":false}"#).unwrap();
        assert_eq!(s.performance_profile(), None);
        for (profile, rates) in [(Performance, (100, 100)), (Balanced, (1000, 5000)), (PowerSaver, (5000, 10000))] {
            s.set_performance_profile(Some(profile));
            s = parse_settings(&serde_json::to_vec(&s).unwrap()).unwrap();
            assert_eq!(s.performance_profile(), Some(profile));
            assert_eq!((s.activity_refresh_ms, s.history_refresh_ms), rates);
        }
        s.set_performance_profile(None);
        assert_eq!((s.activity_refresh_ms, s.history_refresh_ms), (1000, 2000));
        assert_eq!(s.renderer, Renderer::Cpu);
        assert!(!s.thumbnails);
    }

    #[test]
    fn refresh_intervals_migrate_seconds_and_limit_invalid_values() {
        let old = parse_settings(br#"{"activityRefresh":2,"historyRefresh":30}"#).unwrap();
        assert_eq!((old.activity_refresh_ms, old.history_refresh_ms), (2000, 10000));
        let s = parse_settings(br#"{"activityRefreshMs":1,"historyRefreshMs":1032}"#).unwrap();
        assert_eq!((s.activity_refresh_ms, s.history_refresh_ms), (100, 1000));
    }

    #[test]
    fn save_and_load() {
        let dir = TempDir::new("save");
        let path = dir.0.join(SETTINGS_FILE);
        assert_eq!(json(&load_settings_from(&path)), json(&Settings::default()), "settings before any were saved");
        let mut s = Settings { theme: "ocean".into(), mode: AppearanceMode::Dark, ..Default::default() };
        s.window = Some(WindowLook { dark: true, background: "#0f1012".into(), ..Default::default() });
        s.alert_unsigned = false;
        s.history_metric = "memory".into();
        save_settings_to(&dir.0, &s).unwrap();
        assert_eq!(json(&load_settings_from(&path)), json(&s));
        let s2 = Settings { theme: "mono".into(), ..Default::default() };
        save_settings_to(&dir.0, &s2).unwrap();
        assert_eq!(load_settings_from(&path).theme, "mono", "after a second save");
        let entries: Vec<String> =
            fs::read_dir(&dir.0).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(entries, vec![SETTINGS_FILE.to_string()], "the settings folder holds only the settings file");
    }

    #[test]
    fn rejects_what_is_not_an_object_or_too_large() {
        for s in ["", "null", "[]", "\"text\"", "{", "{\"a\":1} trailing"] {
            assert!(parse_settings(s.as_bytes()).is_none(), "parsed {s:?}");
        }
        let big = format!("{{\"theme\":\"{}\"}}", "x".repeat(SETTINGS_LIMIT));
        assert!(parse_settings(big.as_bytes()).is_none(), "accepted settings over the size limit");
        let dir = TempDir::new("big");
        let huge = Settings { theme: "x".repeat(SETTINGS_LIMIT), ..Default::default() };
        assert!(save_settings_to(&dir.0, &huge).is_err(), "saved settings over the size limit");
        assert!(!dir.0.join(SETTINGS_FILE).exists(), "a rejected save left settings behind");
    }

    #[test]
    fn ignores_a_damaged_file() {
        let dir = TempDir::new("damaged");
        fs::create_dir_all(&dir.0).unwrap();
        let path = dir.0.join(SETTINGS_FILE);
        fs::write(&path, "{\"theme\":").unwrap();
        assert_eq!(json(&load_settings_from(&path)), json(&Settings::default()));
    }

    #[test]
    fn keeps_good_values_beside_bad_ones() {
        let text = r##"{
            "theme": "ocean",
            "split": "wide",
            "mapLabels": false,
            "alertResource": 3,
            "activityLayout": {"order": ["cpu"], "hidden": [], "v": 2, "sizes": {"cpu": {"w": 6, "h": 2}}},
            "window": {"dark": true, "background": "#0f1012", "caption": "#16171a", "text": "#ececee"},
            "futureOption": {"x": 1}
        }"##;
        let s = parse_settings(text.as_bytes()).unwrap();
        assert_eq!(s.theme, "ocean");
        assert_eq!(s.split, 0.44, "a value of the wrong type falls back to its default");
        assert!(!s.map_labels);
        assert!(s.alert_resource);
        assert_eq!(s.activity_layout.sizes["cpu"], CardSize { w: 6, h: 2 });
        assert_eq!(s.window.as_ref().unwrap().background_rgb(), Some((0x0f, 0x10, 0x12)));
        assert_eq!(s.extra["futureOption"], serde_json::json!({"x": 1}));
        // Unknown keys survive a save.
        let dir = TempDir::new("extra");
        save_settings_to(&dir.0, &s).unwrap();
        let again = load_settings_from(&dir.0.join(SETTINGS_FILE));
        assert_eq!(again.extra["futureOption"], serde_json::json!({"x": 1}));
    }

    #[test]
    fn drops_only_the_damaged_theme() {
        let good = serde_json::to_value(crate::theme::built_in_themes()[0].clone()).unwrap();
        let text = serde_json::json!({"theme": "x", "customThemes": [good.clone(), {"id": 5}, good]}).to_string();
        let s = parse_settings(text.as_bytes()).unwrap();
        assert_eq!(s.custom_themes.len(), 2);
        assert_eq!(s.theme, "x");
    }

    #[test]
    fn older_files_load_with_new_defaults() {
        let s = parse_settings(br#"{"theme":"mono","sidebarOpen":false}"#).unwrap();
        assert!(!s.sidebar_open);
        assert!(s.alert_first_run && s.alert_unsigned && s.alert_resource);
        assert_eq!(s.history_metric, "cpu");
        assert_eq!(s.last_target, "local");
        assert!(s.window.is_none());
        assert!(s.file_tags.is_empty());
        assert!(s.explorer_sessions.is_empty());
    }

    #[test]
    fn file_tags_and_explorer_sessions_round_trip() {
        let mut s = Settings::default();
        s.file_tags.insert("c:\\work\\notes.txt".into(), "blue".into());
        s.explorer_sessions.push(ExplorerSession {
            name: "Dev".into(),
            tabs: vec!["C:\\Projects".into(), "C:\\Docs".into()],
            active: 1,
            split: Some("C:\\Exports".into()),
        });
        let raw = serde_json::to_vec(&s).unwrap();
        let restored = parse_settings(&raw).unwrap();
        assert_eq!(restored.file_tags.get("c:\\work\\notes.txt").map(String::as_str), Some("blue"));
        assert_eq!(restored.explorer_sessions, s.explorer_sessions);
    }

    #[test]
    fn hex_colors() {
        assert_eq!(parse_hex_color("#0F10a2"), Some((0x0f, 0x10, 0xa2)));
        for s in ["", "#fff", "0f1012", "#0f101", "#0f10123", "#0g1012", "#+f1012", "rgb(1,2,3)"] {
            assert_eq!(parse_hex_color(s), None, "parsed {s:?}");
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct StorageTools {
    pub operation_log: bool,
    pub recent_operations: Vec<String>,
    pub exclusions: String,
    pub queries: Vec<String>,
    pub tag_colors: BTreeMap<String, String>,
    pub limits: [u8; 3],
    pub free_percent: u8,
    pub schedule_days: u8,
    pub roots: Vec<String>,
    pub due: i64,
}
impl Default for StorageTools {
    fn default() -> Self {
        Self {
            operation_log: false,
            recent_operations: Vec::new(),
            exclusions: String::new(),
            queries: Vec::new(),
            tag_colors: BTreeMap::new(),
            limits: [90, 90, 95],
            free_percent: 0,
            schedule_days: 0,
            roots: vec![],
            due: 0,
        }
    }
}
