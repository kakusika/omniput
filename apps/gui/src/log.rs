//! Lightweight size-rotated logger for `omniput-gui`.
//!
//! Writes to `stderr` on Linux (captured by journald when launched as a user
//! service) and to `%LOCALAPPDATA%\omniput\logs\omniput-gui.log` on Windows
//! where the binary runs with `windows_subsystem = "windows"`.

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const LOG_FILE_NAME: &str = "omniput-gui.log";
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const MAX_LOG_BYTES: u64 = 1_048_576;
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const MAX_ROTATED_FILES: usize = 3;

static LOGGER: OnceLock<Mutex<GuiLogger>> = OnceLock::new();

struct GuiLogger {
    #[cfg(target_os = "windows")]
    file_path: Option<PathBuf>,
    #[cfg(not(target_os = "windows"))]
    _unused: Option<PathBuf>,
}

impl GuiLogger {
    fn new() -> Self {
        #[cfg(target_os = "windows")]
        let file_path = windows_log_path();
        #[cfg(not(target_os = "windows"))]
        let _unused = None;

        Self {
            #[cfg(target_os = "windows")]
            file_path,
            #[cfg(not(target_os = "windows"))]
            _unused,
        }
    }

    fn write_line(&self, line: &str) {
        let _ = writeln!(std::io::stderr(), "{line}");

        #[cfg(target_os = "windows")]
        if let Some(path) = &self.file_path {
            write_rotated_line(path, line);
        }
    }
}

#[cfg(target_os = "windows")]
fn windows_log_path() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    Some(
        PathBuf::from(base)
            .join("omniput")
            .join("logs")
            .join(LOG_FILE_NAME),
    )
}

#[cfg(target_os = "windows")]
fn write_rotated_line(path: &PathBuf, line: &str) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(meta) = std::fs::metadata(path)
        && meta.len() >= MAX_LOG_BYTES
    {
        for idx in (1..=MAX_ROTATED_FILES).rev() {
            let from = if idx == 1 {
                path.clone()
            } else {
                PathBuf::from(format!("{}.{}", path.display(), idx - 1))
            };
            let to = PathBuf::from(format!("{}.{}", path.display(), idx));
            if from.exists() {
                let _ = std::fs::rename(&from, &to);
            }
        }
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{line}");
    }
}

pub fn init() {
    let _ = LOGGER.get_or_init(|| Mutex::new(GuiLogger::new()));
}

pub fn log_line(level: &str, msg: &str) {
    let logger = LOGGER.get_or_init(|| Mutex::new(GuiLogger::new()));
    if let Ok(guard) = logger.lock() {
        guard.write_line(&format!("[omniput-gui][{level}] {msg}"));
    }
}

#[macro_export]
macro_rules! gui_info {
    ($($arg:tt)*) => {
        $crate::log::log_line("INFO", &format!($($arg)*))
    };
}

#[macro_export]
macro_rules! gui_warn {
    ($($arg:tt)*) => {
        $crate::log::log_line("WARN", &format!($($arg)*))
    };
}
