use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

use crate::diagnostics;

const SETTINGS_FILE_NAME: &str = "settings.json";
pub const BUBBLE_AUTO_CLOSE_SECONDS_OPTIONS: [u32; 4] = [3, 5, 10, 20];
pub const DEFAULT_BUBBLE_AUTO_CLOSE_SECONDS: u32 = 5;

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

pub fn is_valid_bubble_auto_close_seconds(seconds: u32) -> bool {
    BUBBLE_AUTO_CLOSE_SECONDS_OPTIONS.contains(&seconds)
}

fn default_bubble_auto_close_seconds() -> u32 {
    DEFAULT_BUBBLE_AUTO_CLOSE_SECONDS
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "snake_case")]
pub struct AppSettings {
    pub bubble_position: BubblePositionMode,
    #[serde(default = "default_bubble_auto_close_seconds")]
    pub bubble_auto_close_seconds: u32,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            bubble_position: BubblePositionMode::default(),
            bubble_auto_close_seconds: DEFAULT_BUBBLE_AUTO_CLOSE_SECONDS,
        }
    }
}

impl AppSettings {
    fn normalized(mut self) -> Self {
        if !is_valid_bubble_auto_close_seconds(self.bubble_auto_close_seconds) {
            self.bubble_auto_close_seconds = DEFAULT_BUBBLE_AUTO_CLOSE_SECONDS;
        }
        self
    }

    pub fn auto_close_duration(self) -> Duration {
        Duration::from_secs(self.bubble_auto_close_seconds as u64)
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
            .unwrap_or_default()
            .normalized();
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

    pub fn auto_close_duration(&self) -> Duration {
        self.get().auto_close_duration()
    }

    pub fn set(&self, settings: AppSettings) -> Result<AppSettings, String> {
        if !is_valid_bubble_auto_close_seconds(settings.bubble_auto_close_seconds) {
            return Err(format!(
                "bubble_auto_close_seconds must be one of {:?}",
                BUBBLE_AUTO_CLOSE_SECONDS_OPTIONS
            ));
        }

        let mut current = self
            .inner
            .write()
            .map_err(|_| "settings lock is poisoned".to_string())?;
        let path = self
            .path
            .as_deref()
            .ok_or_else(|| "application config directory is unavailable".to_string())?;
        write_settings(path, &settings)?;
        *current = settings;
        Ok(settings)
    }

    pub fn set_bubble_position(&self, mode: BubblePositionMode) -> Result<AppSettings, String> {
        self.set(AppSettings {
            bubble_position: mode,
            bubble_auto_close_seconds: self.get().bubble_auto_close_seconds,
        })
    }

    pub fn set_bubble_auto_close_seconds(&self, seconds: u32) -> Result<AppSettings, String> {
        self.set(AppSettings {
            bubble_position: self.bubble_position(),
            bubble_auto_close_seconds: seconds,
        })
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
                bubble_position: BubblePositionMode::TopRight,
                bubble_auto_close_seconds: DEFAULT_BUBBLE_AUTO_CLOSE_SECONDS,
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
        assert_eq!(
            reloaded.get().bubble_auto_close_seconds,
            DEFAULT_BUBBLE_AUTO_CLOSE_SECONDS
        );
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn serializes_mode_names_used_by_the_settings_page() {
        let json = serde_json::to_string(&AppSettings {
            bubble_position: BubblePositionMode::FollowInput,
            bubble_auto_close_seconds: 10,
        })
        .expect("settings should serialize");
        assert_eq!(
            json,
            r#"{"bubble_position":"follow_input","bubble_auto_close_seconds":10}"#
        );
    }

    #[test]
    fn legacy_settings_default_to_five_seconds() {
        let path = temporary_settings_path("legacy");
        fs::create_dir_all(path.parent().unwrap()).expect("test directory");
        fs::write(&path, r#"{"bubble_position":"follow_input"}"#).expect("legacy settings");

        let store = SettingsStore::for_path(path.clone());
        assert_eq!(
            store.get(),
            AppSettings {
                bubble_position: BubblePositionMode::FollowInput,
                bubble_auto_close_seconds: 5,
            }
        );
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn invalid_auto_close_value_normalizes_to_default() {
        let path = temporary_settings_path("invalid-timeout");
        fs::create_dir_all(path.parent().unwrap()).expect("test directory");
        fs::write(
            &path,
            r#"{"bubble_position":"top_right","bubble_auto_close_seconds":99}"#,
        )
        .expect("invalid settings");

        let store = SettingsStore::for_path(path.clone());
        assert_eq!(store.get().bubble_auto_close_seconds, 5);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn persists_auto_close_seconds() {
        let path = temporary_settings_path("timeout-reload");
        let store = SettingsStore::for_path(path.clone());
        let saved = store
            .set_bubble_auto_close_seconds(20)
            .expect("timeout should be saved");
        assert_eq!(saved.bubble_auto_close_seconds, 20);

        let reloaded = SettingsStore::for_path(path.clone());
        assert_eq!(reloaded.get().bubble_auto_close_seconds, 20);
        assert_eq!(reloaded.auto_close_duration(), Duration::from_secs(20));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn accepts_only_supported_auto_close_values() {
        for seconds in BUBBLE_AUTO_CLOSE_SECONDS_OPTIONS {
            assert!(is_valid_bubble_auto_close_seconds(seconds));
        }
        for seconds in [0, 1, 2, 4, 6, 15, 30, 99] {
            assert!(!is_valid_bubble_auto_close_seconds(seconds));
        }
    }
}
