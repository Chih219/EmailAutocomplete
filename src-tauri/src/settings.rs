use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

use crate::diagnostics;

const SETTINGS_FILE_NAME: &str = "settings.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BubblePositionMode {
    TopRight,
    FollowInput,
}

impl Default for BubblePositionMode {
    fn default() -> Self {
        Self::TopRight
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "snake_case")]
pub struct AppSettings {
    pub bubble_position: BubblePositionMode,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            bubble_position: BubblePositionMode::default(),
        }
    }
}

#[derive(Clone)]
pub struct SettingsStore {
    inner: Arc<RwLock<AppSettings>>,
    path: Option<PathBuf>,
}

impl SettingsStore {
    pub fn load(app: &AppHandle) -> Self {
        let path = app
            .path()
            .app_config_dir()
            .ok()
            .map(|directory| directory.join(SETTINGS_FILE_NAME));
        Self::from_path(path)
    }

    fn from_path(path: Option<PathBuf>) -> Self {
        let settings = path
            .as_deref()
            .and_then(read_settings)
            .unwrap_or_default();
        Self {
            inner: Arc::new(RwLock::new(settings)),
            path,
        }
    }

    pub fn get(&self) -> AppSettings {
        self.inner
            .read()
            .map(|settings| *settings)
            .unwrap_or_default()
    }

    pub fn bubble_position(&self) -> BubblePositionMode {
        self.get().bubble_position
    }

    pub fn set_bubble_position(&self, mode: BubblePositionMode) -> Result<AppSettings, String> {
        let mut current = self
            .inner
            .write()
            .map_err(|_| "settings lock is poisoned".to_string())?;
        let updated = AppSettings {
            bubble_position: mode,
        };

        let path = self
            .path
            .as_deref()
            .ok_or_else(|| "application config directory is unavailable".to_string())?;
        write_settings(path, &updated)?;
        *current = updated;
        Ok(updated)
    }

    #[cfg(test)]
    fn for_path(path: PathBuf) -> Self {
        Self::from_path(Some(path))
    }
}

fn read_settings(path: &Path) -> Option<AppSettings> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            diagnostics::write(format_args!(
                "settings.read.failed path={:?} error={error}",
                path
            ));
            return None;
        }
    };

    match serde_json::from_slice::<AppSettings>(&bytes) {
        Ok(settings) => Some(settings),
        Err(error) => {
            diagnostics::write(format_args!(
                "settings.parse.failed path={:?} error={error}",
                path
            ));
            None
        }
    }
}

fn write_settings(path: &Path, settings: &AppSettings) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "failed to create settings directory {}: {error}",
                parent.display()
            )
        })?;
    }

    let json = serde_json::to_vec_pretty(settings)
        .map_err(|error| format!("failed to serialize settings: {error}"))?;
    fs::write(path, json)
        .map_err(|error| format!("failed to write settings file {}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temporary_settings_path(test_name: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir()
            .join(format!(
                "email-autocomplete-settings-{test_name}-{}-{nonce}",
                std::process::id()
            ))
            .join(SETTINGS_FILE_NAME)
    }

    #[test]
    fn missing_file_defaults_to_top_right() {
        let path = temporary_settings_path("missing");
        let store = SettingsStore::for_path(path.clone());
        assert_eq!(
            store.get(),
            AppSettings {
                bubble_position: BubblePositionMode::TopRight
            }
        );
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn persists_and_reloads_position_mode() {
        let path = temporary_settings_path("reload");
        let store = SettingsStore::for_path(path.clone());
        let saved = store
            .set_bubble_position(BubblePositionMode::FollowInput)
            .expect("settings should be saved");
        assert_eq!(saved.bubble_position, BubblePositionMode::FollowInput);

        let reloaded = SettingsStore::for_path(path.clone());
        assert_eq!(
            reloaded.bubble_position(),
            BubblePositionMode::FollowInput
        );
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn serializes_mode_names_used_by_the_settings_page() {
        let json = serde_json::to_string(&AppSettings {
            bubble_position: BubblePositionMode::FollowInput,
        })
        .expect("settings should serialize");
        assert_eq!(json, r#"{"bubble_position":"follow_input"}"#);
    }
}
