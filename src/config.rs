use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

pub const DEFAULT_SCALE: f32 = 0.75;
pub const DEFAULT_IDLE_SPEED: f32 = 1.0;
pub const DEFAULT_PET_ID: &str = "xiao-xiao-monthly-salary-meow";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    #[serde(default = "default_pet_id")]
    pub selected_pet: String,
    #[serde(default)]
    pub x: Option<i32>,
    #[serde(default)]
    pub y: Option<i32>,
    #[serde(default = "default_scale")]
    pub scale: f32,
    #[serde(default = "default_idle_speed")]
    pub idle_speed: f32,
    #[serde(default = "default_true")]
    pub show_bubble: bool,
    #[serde(default = "default_true")]
    pub always_on_top: bool,
    #[serde(default = "default_true")]
    pub visible: bool,
    #[serde(default = "default_language")]
    pub language: String,
}

fn default_pet_id() -> String {
    DEFAULT_PET_ID.to_string()
}

fn default_scale() -> f32 {
    DEFAULT_SCALE
}

fn default_idle_speed() -> f32 {
    DEFAULT_IDLE_SPEED
}

fn default_true() -> bool {
    true
}

fn default_language() -> String {
    "zh".to_string()
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            selected_pet: default_pet_id(),
            x: None,
            y: None,
            scale: default_scale(),
            idle_speed: default_idle_speed(),
            show_bubble: true,
            always_on_top: true,
            visible: true,
            language: default_language(),
        }
    }
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn config_path() -> PathBuf {
    home_dir()
        .join(".gemini")
        .join("config")
        .join("agy-mini-pet")
        .join("config.json")
}

pub fn load_config() -> AppConfig {
    let path = config_path();
    if let Ok(raw) = fs::read_to_string(&path) {
        return serde_json::from_str(&raw).unwrap_or_default();
    }
    let legacy = home_dir()
        .join(".gemini")
        .join("config")
        .join("copet-rs")
        .join("config.json");
    let Ok(raw) = fs::read_to_string(legacy) else {
        return AppConfig::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save_config(cfg: &AppConfig) {
    let path = config_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(cfg) {
        let _ = fs::write(&path, json);
    }
}
