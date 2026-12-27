use std::{
    fmt::Arguments,
    fs::{self, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        OnceLock,
    },
    time::{SystemTime, UNIX_EPOCH},
};

static ENABLED: AtomicBool = AtomicBool::new(false);
static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();
static MARKER_PATH: OnceLock<PathBuf> = OnceLock::new();

pub fn init() {
    let base_dir = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("EmailAutocomplete");
    let log_dir = base_dir.join("logs");
    let log_path = log_dir.join("diagnostics.log");
    let marker_path = base_dir.join("diagnostics.enabled");
    let _ = LOG_PATH.set(log_path);
    let _ = MARKER_PATH.set(marker_path.clone());

    let cli_enabled = std::env::args_os().any(|argument| argument == "--diagnostics");
    let env_enabled = std::env::var("EMAIL_AUTOCOMPLETE_DIAGNOSTICS")
        .map(|value| {
            matches!(
                value.to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false);
    let persisted_enabled = marker_path.is_file();

    ENABLED.store(cli_enabled || env_enabled || persisted_enabled, Ordering::Release);
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Release);

    if let Some(marker) = MARKER_PATH.get() {
        if enabled {
            if let Some(parent) = marker.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::write(marker, b"enabled\n");
        } else if let Err(error) = fs::remove_file(marker) {
            if error.kind() != std::io::ErrorKind::NotFound {
                eprintln!("[diagnostics] failed to remove marker file: {error}");
            }
        }
    }
}

pub fn write(arguments: Arguments<'_>) {
    if !enabled() {
        return;
    }

    let message = format!("[{}] {arguments}", unix_millis());
    eprintln!("{message}");

    let Some(path) = LOG_PATH.get() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{message}");
    }
}

pub fn log_path() -> Option<&'static PathBuf> {
    LOG_PATH.get()
}

fn unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}
