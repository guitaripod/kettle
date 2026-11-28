use crate::launch::Mode;
use crate::paths;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub ui_scale: f32,
    pub launch_mode: Mode,
    pub prefer_native: bool,
    pub install_library: Option<PathBuf>,
    pub cover_width: f32,
    pub filter: Filter,
    pub sort: Sort,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            ui_scale: 0.0,
            launch_mode: Mode::Steam,
            prefer_native: true,
            install_library: None,
            cover_width: 150.0,
            filter: Filter::All,
            sort: Sort::Name,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Filter {
    All,
    Installed,
    Updates,
    NotInstalled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Sort {
    Name,
    LastPlayed,
    Playtime,
    Size,
}

impl Settings {
    pub fn load() -> Self {
        std::fs::read(paths::settings_file())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        if let Ok(bytes) = serde_json::to_vec_pretty(self) {
            let _ = std::fs::write(paths::settings_file(), bytes);
        }
    }
}
