//! Size-rotating file logger and Windows log directory resolution shared by
//! background executables (`omniput-daemon`, `omniput-clipboard`).

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Default maximum size per active log file before rotation (`5 MiB`).
pub const DEFAULT_MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

/// Default number of rotated backup files retained (`.1` through `.3`).
pub const DEFAULT_MAX_ROTATED_FILES: usize = 3;

/// Resolves the Windows log directory `%LOCALAPPDATA%\omniput\logs` using the
/// provided environment lookup.
pub fn windows_log_dir_from_env<F>(get_env: F) -> Option<PathBuf>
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
pub struct RotatingFileLogger {
    state: Mutex<FileState>,
}

impl RotatingFileLogger {
    /// Creates a rotating logger writing into `dir/file_name`.
    #[must_use]
    pub fn new(
        dir: PathBuf,
        file_name: impl Into<String>,
        max_bytes: u64,
        max_rotated: usize,
    ) -> Self {
        Self {
            state: Mutex::new(FileState {
                dir,
                file_name: file_name.into(),
                file: None,
                current_size: 0,
                max_bytes: max_bytes.max(1),
                max_rotated,
            }),
        }
    }

    /// Appends a UTC-timestamped line, rotating when the size limit is exceeded.
    pub fn log_line(&self, msg: &str) -> io::Result<()> {
        let ts = format_utc_timestamp(SystemTime::now());
        let line = format!("[{ts}] {msg}\n");
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.write_line(&line)
    }

    /// Flushes and syncs the currently open active log file, if any.
    pub fn flush(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(file) = guard.file.as_mut() {
            let _ = file.flush();
            let _ = file.sync_data();
        }
    }

    /// Returns the path of the active log file.
    #[must_use]
    pub fn active_log_path(&self) -> PathBuf {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active_path()
    }
}

/// Returns `dir.join(file_name)`.
#[must_use]
pub fn log_file_in(dir: &Path, file_name: &str) -> PathBuf {
    dir.join(file_name)
}

/// Formats `t` as `YYYY-MM-DDTHH:MM:SSZ` in UTC without external crates.
#[must_use]
pub fn format_utc_timestamp(t: SystemTime) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_log_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "omniput-log-test-{tag}-{}-{}",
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
        let logger = RotatingFileLogger::new(dir.clone(), "omniput-test.log", 80, 2);

        for i in 0..10 {
            logger
                .log_line(&format!("entry-{i:02}: testing size rotation payload"))
                .unwrap();
        }

        let active = logger.active_log_path();
        assert!(active.exists());
        assert!(dir.join("omniput-test.log.1").exists());
        assert!(dir.join("omniput-test.log.2").exists());
        assert!(!dir.join("omniput-test.log.3").exists());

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
        let logger = RotatingFileLogger::new(dir.clone(), "omniput-test.log", 1024, 1);
        logger.flush();
        logger.log_line("fatal test line").unwrap();
        logger.flush();

        let text = fs::read_to_string(logger.active_log_path()).unwrap();
        assert!(text.contains("fatal test line"));
        let _ = fs::remove_dir_all(&dir);
    }
}
