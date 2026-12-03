#![allow(dead_code)]

//! Daemon logging for `omniput-daemon`.
//!
//! - Windows: writes size-rotated logs to `%LOCALAPPDATA%\omniput\logs\`
//!   (`omniput-daemon.log`, `.1`, `.2`, `.3`) via `omniput_config::logging`
//!   and also echoes to `stderr` when one is attached (for developer runs).
//! - Linux: writes to `stderr` (captured by journald under systemd).
//! - No thread ever holds `stdout`/`stderr` locks for the process lifetime.

use std::path::PathBuf;

use omniput_core::DaemonLogger;

#[allow(unused_imports)]
pub(crate) use omniput_config::logging::{
    DEFAULT_MAX_LOG_BYTES, DEFAULT_MAX_ROTATED_FILES, RotatingFileLogger, windows_log_dir_from_env,
};

pub(crate) const LOG_FILE_NAME: &str = "omniput-daemon.log";

/// Builds the platform-appropriate [`DaemonLogger`] for `omniput-daemon`.
///
/// On Windows, returns `(logger, Some(log_dir))` writing rotated files to
/// `%LOCALAPPDATA%\omniput\logs\` and also writing to `stderr` when attached.
/// On Linux/Unix, returns `(DaemonLogger::stderr(), None)`.
pub(crate) fn init_platform_logger() -> (DaemonLogger, Option<PathBuf>) {
    #[cfg(target_os = "windows")]
    {
        use std::io::{self, Write};
        use std::sync::Arc;

        let stderr_attached = crate::sys::ensure_attached_stderr();
        let log_dir = windows_log_dir_from_env(|k| std::env::var_os(k));
        match log_dir {
            Some(dir) => {
                let file_logger = Arc::new(RotatingFileLogger::new(
                    dir.clone(),
                    LOG_FILE_NAME,
                    DEFAULT_MAX_LOG_BYTES,
                    DEFAULT_MAX_ROTATED_FILES,
                ));
                let log_ref = Arc::clone(&file_logger);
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
