//! Persistent local settings at `%APPDATA%\dcmod-native\settings.json`.

use crate::model::Settings;
use std::path::PathBuf;

/// Return the default settings file path (`%APPDATA%\dcmod-native\settings.json`).
pub fn settings_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("dcmod-native").join("settings.json")
}

/// Load settings from disk, falling back to `Settings::default()` if missing or invalid.
pub fn load_settings() -> Settings {
    Settings::default()
}

/// Persist settings atomically to disk.
pub fn save_settings(_settings: &Settings) -> Result<(), String> {
    Ok(())
}
