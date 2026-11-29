//! Persistent local settings at `%APPDATA%\dcmod-native\settings.json`.

use crate::model::Settings;
use std::path::{Path, PathBuf};

/// Return the default settings file path (`%APPDATA%\dcmod-native\settings.json`).
pub fn settings_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("dcmod-native").join("settings.json")
}

/// Load settings from disk, falling back to `Settings::default()` if missing or invalid.
pub fn load_settings() -> Settings {
    load_from_path(&settings_path())
}

/// Load settings from a chosen path, using defaults for missing or invalid JSON.
pub fn load_from_path(path: &Path) -> Settings {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Persist settings atomically to disk.
pub fn save_settings(settings: &Settings) -> Result<(), String> {
    save_to_path(&settings_path(), settings)
}

/// Write a complete JSON file before replacing the destination.
pub fn save_to_path(path: &Path, settings: &Settings) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(settings).map_err(|err| err.to_string())?;
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let mut temporary = path.as_os_str().to_os_string();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    std::fs::write(&temporary, bytes).map_err(|err| err.to_string())?;
    std::fs::rename(&temporary, path).map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_replace_and_fallback() {
        let directory = std::env::temp_dir().join(format!(
            "dcmod-settings-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = directory.join("nested/settings.json");
        assert_eq!(load_from_path(&path).ui_scale, Settings::default().ui_scale);
        let mut settings = Settings {
            compact_mode: true,
            ui_scale: 1.5,
            last_guild: Some("guild".into()),
            last_channel: Some("channel".into()),
            ..Settings::default()
        };
        settings.collapsed_categories.insert("category".into());
        save_to_path(&path, &settings).unwrap();
        assert_eq!(
            serde_json::to_value(load_from_path(&path)).unwrap(),
            serde_json::to_value(&settings).unwrap()
        );
        settings.ui_scale = 1.25;
        save_to_path(&path, &settings).unwrap();
        assert_eq!(load_from_path(&path).ui_scale, 1.25);
        assert!(!path.with_extension("json.tmp").exists());
        std::fs::write(&path, b"invalid JSON").unwrap();
        assert_eq!(load_from_path(&path).ui_scale, Settings::default().ui_scale);
        std::fs::write(&path, br#"{"compact_mode":true}"#).unwrap();
        assert!(load_from_path(&path).compact_mode);
        assert_eq!(load_from_path(&path).ui_scale, Settings::default().ui_scale);
        assert!(save_to_path(&path.join("blocked.json"), &settings).is_err());
        std::fs::remove_dir_all(directory).unwrap();
    }
}
