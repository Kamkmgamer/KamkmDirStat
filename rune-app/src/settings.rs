use crate::theme::{AppearanceMode, ThemeDef};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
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
    pub last_target: String,
    #[serde(default)]
    pub activity_layout: ActivityLayout,
}

/// The order and visibility of the Activity sections, as the original's `activityLayout`.
/// An empty order means the default one.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ActivityLayout {
    #[serde(default)]
    pub order: Vec<String>,
    #[serde(default)]
    pub hidden: Vec<String>,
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

impl Default for Settings {
    fn default() -> Self {
        Self {
            mode: AppearanceMode::System,
            theme: default_theme_id(),
            custom_themes: Vec::new(),
            map_labels: true,
            split: 0.44,
            sidebar_open: true,
            last_target: "local".to_string(),
            activity_layout: ActivityLayout::default(),
        }
    }
}

pub fn settings_dir() -> PathBuf {
    // Tests press buttons that save settings; keep them away from the user's own file.
    if cfg!(test) {
        return std::env::temp_dir().join("kamkmdirstat-rune-tests");
    }
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("KamkmDirStat")
}

pub fn settings_path() -> PathBuf {
    settings_dir().join("settings-rune.json")
}

/// Tests and headless screenshot runs (`KAMKM_THEME`/`KAMKM_MODE`) use default settings and
/// never write the user's settings file.
fn settings_isolated() -> bool {
    cfg!(test) || std::env::var_os("KAMKM_THEME").is_some() || std::env::var_os("KAMKM_MODE").is_some()
}

pub fn load_settings() -> Settings {
    if settings_isolated() {
        return Settings::default();
    }
    let path = settings_path();
    let Ok(bytes) = fs::read(&path) else {
        return Settings::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

pub fn save_settings(s: &Settings) {
    if settings_isolated() {
        return;
    }
    let dir = settings_dir();
    let _ = fs::create_dir_all(&dir);
    if let Ok(json) = serde_json::to_string_pretty(s) {
        let _ = fs::write(settings_path(), json);
    }
}
