//! `omniput-clipboard`: bidirectional clipboard sharing module for `omniput`.
//!
//! Connects to `omniput-core` via `omniput-module-sdk` and bridges the shared
//! clipboard state machine (`omniput-clipboard-core`) to the platform clipboard
//! backend:
//! - Linux: Wayland `ext-data-control-v1` / `zwlr-data-control-unstable-v1`.
//! - Windows: `windows_subsystem = "windows"` binary using a message-only
//!   `HWND_MESSAGE` window with `AddClipboardFormatListener` and delayed
//!   rendering (`WM_RENDERFORMAT` / `WM_RENDERALLFORMATS`), logging non-content
//!   metadata with size rotation to `%LOCALAPPDATA%\omniput\logs\omniput-clipboard.log`.

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use clap::Parser;
use omniput_clipboard_core::LogSink;
#[cfg(any(target_os = "linux", target_os = "windows"))]
use omniput_clipboard_core::{ClipboardRunner, clipboard_module_options};
#[cfg(any(target_os = "linux", target_os = "windows"))]
use omniput_module_sdk::IpcEndpoint;

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod sys;
#[cfg(target_os = "linux")]
mod wayland;
mod windows;

const MARKER_MAGIC: [u8; 16] = *b"OMNIPUT_BIN_V1\x00\x01";
const MARKER_KIND_CLIPBOARD: u8 = b'L';

const fn build_binary_marker(kind: u8, version: &[u8]) -> [u8; 64] {
    let mut buf = [0u8; 64];
    let mut i = 0;
    while i < 16 {
        buf[i] = MARKER_MAGIC[i];
        i += 1;
    }
    buf[16] = kind;
    let ver_len = if version.len() > 42 {
        42
    } else {
        version.len()
    };
    buf[17] = ver_len as u8;
    let mut j = 0;
    while j < ver_len {
        buf[18 + j] = version[j];
        j += 1;
    }
    let mut hash: u32 = 0x811c_9dc5;
    let mut k = 0;
    while k < 60 {
        hash ^= buf[k] as u32;
        hash = hash.wrapping_mul(0x0100_0193);
        k += 1;
    }
    let hash_bytes = hash.to_be_bytes();
    buf[60] = hash_bytes[0];
    buf[61] = hash_bytes[1];
    buf[62] = hash_bytes[2];
    buf[63] = hash_bytes[3];
    buf
}

#[used]
static OMNIPUT_BINARY_MARKER: [u8; 64] =
    build_binary_marker(MARKER_KIND_CLIPBOARD, env!("CARGO_PKG_VERSION").as_bytes());

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const LOG_FILE_NAME: &str = "omniput-clipboard.log";

#[derive(Debug, Parser)]
#[command(
    name = "omniput-clipboard",
    version,
    about = "Clipboard sharing module for omniput"
)]
struct ClipboardCli {
    /// Override local IPC socket (Unix) or named pipe (Windows).
    #[arg(long, value_name = "PATH")]
    ipc: Option<PathBuf>,
}

#[cfg(not(target_os = "windows"))]
fn init_platform_logger() -> (LogSink, Arc<dyn Fn() + Send + Sync>) {
    let lock = Arc::new(Mutex::new(()));
    let log: LogSink = Arc::new(move |line: &str| {
        let _g = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(stderr, "{line}");
    });
    let flush = Arc::new(|| {
        let _ = std::io::stderr().flush();
    });
    (log, flush)
}

#[cfg(target_os = "windows")]
fn init_platform_logger() -> (LogSink, Arc<dyn Fn() + Send + Sync>) {
    use omniput_config::logging::{
        DEFAULT_MAX_LOG_BYTES, DEFAULT_MAX_ROTATED_FILES, RotatingFileLogger,
        windows_log_dir_from_env,
    };

    let stderr_attached = sys::ensure_attached_stderr();
    let stderr_lock = Arc::new(Mutex::new(()));
    let log_dir = windows_log_dir_from_env(|k| std::env::var_os(k));
    match log_dir {
        Some(dir) => {
            let file_logger = Arc::new(RotatingFileLogger::new(
                dir,
                LOG_FILE_NAME,
                DEFAULT_MAX_LOG_BYTES,
                DEFAULT_MAX_ROTATED_FILES,
            ));
            let log_ref = Arc::clone(&file_logger);
            let flush_ref = file_logger;
            let lock_log = Arc::clone(&stderr_lock);
            let log: LogSink = Arc::new(move |line: &str| {
                let _ = log_ref.log_line(line);
                if stderr_attached {
                    let _g = lock_log
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let _ = writeln!(std::io::stderr(), "{line}");
                }
            });
            let lock_flush = stderr_lock;
            let flush: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                flush_ref.flush();
                if stderr_attached {
                    let _g = lock_flush
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let _ = std::io::stderr().flush();
                }
            });
            (log, flush)
        }
        None => {
            let lock_log = Arc::clone(&stderr_lock);
            let log: LogSink = Arc::new(move |line: &str| {
                if stderr_attached {
                    let _g = lock_log
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let _ = writeln!(std::io::stderr(), "{line}");
                }
            });
            let lock_flush = stderr_lock;
            let flush: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                if stderr_attached {
                    let _g = lock_flush
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let _ = std::io::stderr().flush();
                }
            });
            (log, flush)
        }
    }
}

#[cfg(target_os = "linux")]
fn run(cli: ClipboardCli, logger: LogSink) -> Result<(), String> {
    wayland::validate_wayland_env()?;
    let (backend, events_rx) = wayland::WaylandClipboardBackend::connect(Arc::clone(&logger))
        .map_err(|e| e.to_string())?;

    let mut opts = clipboard_module_options();
    if let Some(path) = cli.ipc {
        opts = opts.with_endpoint(IpcEndpoint::from_path(path));
    }

    let mut runner = ClipboardRunner::start(
        opts,
        backend,
        events_rx,
        Arc::clone(&logger),
        omniput_clipboard_core::DEFAULT_FETCH_TIMEOUT,
    )
    .map_err(|e| format!("failed to connect to omniput-core: {e}"))?;

    runner.join()
}

#[cfg(target_os = "windows")]
fn run(cli: ClipboardCli, logger: LogSink) -> Result<(), String> {
    let (backend, events_rx) = windows::WindowsClipboardBackend::connect(Arc::clone(&logger))?;

    let mut opts = clipboard_module_options();
    if let Some(path) = cli.ipc {
        opts = opts.with_endpoint(IpcEndpoint::from_path(path));
    }

    let mut runner = ClipboardRunner::start(
        opts,
        backend,
        events_rx,
        Arc::clone(&logger),
        windows::WINDOWS_FETCH_TIMEOUT,
    )
    .map_err(|e| format!("failed to connect to omniput-core: {e}"))?;

    runner.join()
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn run(_cli: ClipboardCli, _logger: LogSink) -> Result<(), String> {
    Err("omniput-clipboard is only supported on Linux (Wayland) and Windows".to_string())
}

fn main() -> ExitCode {
    std::hint::black_box(&OMNIPUT_BINARY_MARKER);
    let (logger, flush_log) = init_platform_logger();

    let cli = match ClipboardCli::try_parse() {
        Ok(c) => c,
        Err(err) => {
            use clap::error::ErrorKind;
            let is_info = matches!(
                err.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            );
            if is_info {
                let _ = err.print();
                return ExitCode::SUCCESS;
            }
            logger(&format!("omniput-clipboard error: {err}"));
            flush_log();
            return ExitCode::FAILURE;
        }
    };

    match run(cli, logger.clone()) {
        Ok(()) => {
            flush_log();
            ExitCode::SUCCESS
        }
        Err(reason) => {
            logger(&format!("omniput-clipboard exiting: {reason}"));
            flush_log();
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_binary_marker_has_valid_magic_kind_and_checksum() {
        assert_eq!(&OMNIPUT_BINARY_MARKER[..16], &MARKER_MAGIC);
        assert_eq!(OMNIPUT_BINARY_MARKER[16], MARKER_KIND_CLIPBOARD);
        let ver_len = OMNIPUT_BINARY_MARKER[17] as usize;
        assert_eq!(
            &OMNIPUT_BINARY_MARKER[18..18 + ver_len],
            env!("CARGO_PKG_VERSION").as_bytes()
        );
        let mut hash: u32 = 0x811c_9dc5;
        for &b in &OMNIPUT_BINARY_MARKER[..60] {
            hash ^= b as u32;
            hash = hash.wrapping_mul(0x0100_0193);
        }
        assert_eq!(&OMNIPUT_BINARY_MARKER[60..64], &hash.to_be_bytes());
    }
}
