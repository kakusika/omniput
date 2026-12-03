#![allow(dead_code)]

//! Daemon logging for `omniput-daemon`.
//!
//! - Windows: writes size-rotated logs to `%LOCALAPPDATA%\omniput\logs\`
//!   (`omniput-daemon.log`, `.1`, `.2`, `.3`) and also echoes to `stderr` when
//!   one is attached (for developer runs).
//! - Linux: writes to `stderr` (captured by journald under systemd).
//! - No thread ever holds `stdout`/`stderr` locks for the process lifetime.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use omniput_core::DaemonLogger;

pub(crate) const LOG_FILE_NAME: &str = "omniput-daemon.log";
pub(crate) const DEFAULT_MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;
pub(crate) const DEFAULT_MAX_ROTATED_FILES: usize = 3;

/// Resolves the Windows log directory `%LOCALAPPDATA%\omniput\logs` using the
/// provided environment lookup.
pub(crate) fn windows_log_dir_from_env<F>(get_env: F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<OsString>,
{
    if let Some(local) = get_env("LOCALAPPDATA")
        && !local.is_empty()
    {
        return Some(PathBuf::from(local).join("omniput").join("logs"));
    }
    directories::BaseDirs::new().map(|b| b.data_local_dir().join("omniput").join("logs"))
}

struct FileState {
    dir: PathBuf,
    file_name: String,
    file: Option<File>,
    current_size: u64,
    max_bytes: u64,
    max_rotated: usize,
}

impl FileState {
    fn active_path(&self) -> PathBuf {
        self.dir.join(&self.file_name)
    }

    fn rotated_path(&self, index: usize) -> PathBuf {
        self.dir.join(format!("{}.{index}", self.file_name))
    }

    fn ensure_open(&mut self) -> io::Result<()> {
        if self.file.is_some() {
            return Ok(());
        }
        fs::create_dir_all(&self.dir)?;
        let path = self.active_path();
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        self.current_size = len;
        self.file = Some(file);
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file.take();
        if self.max_rotated == 0 {
            let active = self.active_path();
            if active.exists() {
                let _ = fs::remove_file(&active);
            }
            self.current_size = 0;
            return self.ensure_open();
        }

        let oldest = self.rotated_path(self.max_rotated);
        if oldest.exists() {
            let _ = fs::remove_file(&oldest);
        }
        for idx in (1..self.max_rotated).rev() {
            let src = self.rotated_path(idx);
            let dst = self.rotated_path(idx + 1);
            if src.exists() {
                let _ = fs::rename(&src, &dst);
            }
        }
        let active = self.active_path();
        if active.exists() {
            let _ = fs::rename(&active, self.rotated_path(1));
        }
        self.current_size = 0;
        self.ensure_open()
    }

    fn write_line(&mut self, formatted_line: &str) -> io::Result<()> {
        self.ensure_open()?;
        let bytes = formatted_line.as_bytes();
        if self.current_size > 0
            && self.current_size.saturating_add(bytes.len() as u64) > self.max_bytes
        {
            self.rotate()?;
        }
        if let Some(file) = self.file.as_mut() {
            file.write_all(bytes)?;
            file.flush()?;
            self.current_size = self.current_size.saturating_add(bytes.len() as u64);
        }
        Ok(())
    }
}

/// Thread-safe size-rotating file logger (used on Windows; testable on all OSes).
pub(crate) struct RotatingFileLogger {
    state: Mutex<FileState>,
}

impl RotatingFileLogger {
    pub(crate) fn new(dir: PathBuf, max_bytes: u64, max_rotated: usize) -> Self {
        Self {
            state: Mutex::new(FileState {
                dir,
                file_name: LOG_FILE_NAME.to_string(),
                file: None,
                current_size: 0,
                max_bytes: max_bytes.max(1),
                max_rotated,
            }),
        }
    }

    pub(crate) fn log_line(&self, msg: &str) -> io::Result<()> {
        let ts = format_utc_timestamp(SystemTime::now());
        let line = format!("[{ts}] {msg}\n");
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.write_line(&line)
    }

    pub(crate) fn flush(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(file) = guard.file.as_mut() {
            let _ = file.flush();
            let _ = file.sync_data();
        }
    }

    #[cfg(test)]
    fn active_log_path(&self) -> PathBuf {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active_path()
    }
}

/// Formats `t` as `YYYY-MM-DDTHH:MM:SSZ` in UTC without external crates.
fn format_utc_timestamp(t: SystemTime) -> String {
    let secs = t
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let sod = secs % 86_400;
    let hour = sod / 3_600;
    let min = (sod % 3_600) / 60;
    let sec = sod % 60;

    // Howard Hinnant's civil-from-days algorithm (Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + if m <= 2 { 1 } else { 0 };

    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

/// Builds the platform-appropriate [`DaemonLogger`] for `omniput-daemon`.
///
/// On Windows, returns `(logger, Some(log_dir))` writing rotated files to
/// `%LOCALAPPDATA%\omniput\logs\` and also writing to `stderr` when attached.
/// On Linux/Unix, returns `(DaemonLogger::stderr(), None)`.
pub(crate) fn init_platform_logger() -> (DaemonLogger, Option<PathBuf>) {
    #[cfg(target_os = "windows")]
    {
        let stderr_attached = crate::sys::ensure_attached_stderr();
        let log_dir = windows_log_dir_from_env(|k| std::env::var_os(k));
        match log_dir {
            Some(dir) => {
                let file_logger = std::sync::Arc::new(RotatingFileLogger::new(
                    dir.clone(),
                    DEFAULT_MAX_LOG_BYTES,
                    DEFAULT_MAX_ROTATED_FILES,
                ));
                let log_ref = std::sync::Arc::clone(&file_logger);
                let flush_ref = file_logger;
                let logger = DaemonLogger::with_flush(
                    move |msg| {
                        let _ = log_ref.log_line(msg);
                        if stderr_attached {
                            let _ = writeln!(io::stderr(), "{msg}");
                        }
                    },
                    move || {
                        flush_ref.flush();
                        if stderr_attached {
                            let _ = io::stderr().flush();
                        }
                    },
                );
                (logger, Some(dir))
            }
            None => {
                let logger = DaemonLogger::with_flush(
                    move |msg| {
                        if stderr_attached {
                            let _ = writeln!(io::stderr(), "{msg}");
                        }
                    },
                    move || {
                        if stderr_attached {
                            let _ = io::stderr().flush();
                        }
                    },
                );
                (logger, None)
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        (DaemonLogger::stderr(), None)
    }
}

/// Helper used in unit tests to verify log directory resolution on any platform.
#[allow(dead_code)]
pub(crate) fn log_file_in(dir: &Path) -> PathBuf {
    dir.join(LOG_FILE_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_log_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "omniput-daemon-log-test-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[test]
    fn windows_log_dir_prefers_localappdata_env() {
        let dir = windows_log_dir_from_env(|k| match k {
            "LOCALAPPDATA" => Some(OsString::from("C:\\Users\\alice\\AppData\\Local")),
            _ => None,
        })
        .unwrap();
        assert_eq!(
            dir,
            PathBuf::from("C:\\Users\\alice\\AppData\\Local")
                .join("omniput")
                .join("logs")
        );
    }

    #[test]
    fn rotating_logger_rotates_by_size_and_keeps_bounded_backups() {
        let dir = temp_log_dir("rotate");
        let logger = RotatingFileLogger::new(dir.clone(), 80, 2);

        for i in 0..10 {
            logger
                .log_line(&format!("entry-{i:02}: testing size rotation payload"))
                .unwrap();
        }

        let active = logger.active_log_path();
        assert!(active.exists());
        assert!(dir.join("omniput-daemon.log.1").exists());
        assert!(dir.join("omniput-daemon.log.2").exists());
        assert!(!dir.join("omniput-daemon.log.3").exists());

        let active_text = fs::read_to_string(&active).unwrap();
        assert!(active_text.contains("entry-09"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn timestamp_formats_unix_epoch_cleanly() {
        assert_eq!(format_utc_timestamp(UNIX_EPOCH), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn rotating_logger_flush_persists_logged_lines() {
        let dir = temp_log_dir("flush");
        let logger = RotatingFileLogger::new(dir.clone(), 1024, 1);
        logger.flush();
        logger.log_line("fatal test line").unwrap();
        logger.flush();

        let text = fs::read_to_string(logger.active_log_path()).unwrap();
        assert!(text.contains("fatal test line"));
        let _ = fs::remove_dir_all(&dir);
    }
}
