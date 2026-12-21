//! Shared core daemon types, helpers, and constants compiled in both
//! local-only and networked (`feature = "network"`) builds.

use std::path::PathBuf;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use omniput_backend::EdgeMonitor;
#[cfg(not(feature = "network"))]
use omniput_config::{ConfigError, ValueOrigin};
use omniput_ipc::IpcError;
#[cfg(not(feature = "network"))]
use omniput_proto::ipc_wire::ipc::{ConfigErrorInfo, ConfigValueSource};
use omniput_proto::ipc_wire::ipc::{
    DaemonResponse, ErrorResponse, OkResponse, daemon_response,
};
use omniput_proto::{EvdevBitset, KeyCode};
use thiserror::Error;

pub(crate) const DAEMON_SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const DEFAULT_IDLE_STEP: Duration = Duration::from_millis(25);
#[cfg(feature = "network")]
pub(crate) const DEFAULT_GRAB_STEP: Duration = Duration::from_millis(25);
pub(crate) const MAX_INJECT_KEY_CHORD_LEN: usize = 8;

/// Joins `handle` up to `timeout` using short exponential backoff sleeps so
/// daemon shutdown stays bounded even if a backend thread is wedged.
pub(crate) fn join_thread_bounded(handle: JoinHandle<()>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let mut step = Duration::from_micros(50);
    while !handle.is_finished() {
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        thread::sleep((deadline - now).min(step));
        step = (step * 2).min(Duration::from_millis(5));
    }
    let _ = handle.join();
}

/// Errors returned by [`CoreDaemon`](crate::CoreDaemon).
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("configuration error: {0}")]
    Config(#[from] omniput_config::ConfigError),
    #[cfg(feature = "network")]
    #[error("network error: {0}")]
    Net(#[from] omniput_net::NetError),
    #[error("local IPC error: {0}")]
    Ipc(#[from] IpcError),
    #[error("backend initialization failed: {0}")]
    Backend(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Thread-safe diagnostic logger used by [`CoreDaemon`](crate::CoreDaemon) off
/// the input hot path.
#[derive(Clone)]
pub struct DaemonLogger {
    log: Arc<dyn Fn(&str) + Send + Sync>,
    flush: Arc<dyn Fn() + Send + Sync>,
}

impl DaemonLogger {
    /// Creates a logger backed by a custom thread-safe sink.
    pub fn new<F>(f: F) -> Self
    where
        F: Fn(&str) + Send + Sync + 'static,
    {
        Self {
            log: Arc::new(f),
            flush: Arc::new(|| {}),
        }
    }

    /// Creates a logger backed by custom line-emit and flush callbacks.
    pub fn with_flush<F, G>(log: F, flush: G) -> Self
    where
        F: Fn(&str) + Send + Sync + 'static,
        G: Fn() + Send + Sync + 'static,
    {
        Self {
            log: Arc::new(log),
            flush: Arc::new(flush),
        }
    }

    /// Creates a logger that writes each line to `stderr`.
    #[must_use]
    pub fn stderr() -> Self {
        Self::with_flush(
            |msg| eprintln!("{msg}"),
            || {
                use std::io::Write as _;
                let _ = std::io::stderr().flush();
            },
        )
    }

    /// Emits a single diagnostic line.
    pub fn log(&self, msg: &str) {
        (self.log)(msg);
    }

    /// Flushes buffered log output to durable storage if supported.
    pub fn flush(&self) {
        (self.flush)();
    }
}

impl Default for DaemonLogger {
    fn default() -> Self {
        Self::stderr()
    }
}

impl std::fmt::Debug for DaemonLogger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DaemonLogger(..)")
    }
}

/// Callback invoked once when a daemon worker terminates with a fatal error or panic.
pub type FatalCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// Callback invoked when the daemon initiates an orderly shutdown cleanly.
pub type ShutdownCallback = Arc<dyn Fn() + Send + Sync>;

pub(crate) fn normalize_config_path(path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        return path;
    }
    match std::env::current_dir() {
        Ok(cwd) => cwd.join(path),
        Err(_) => path,
    }
}

pub(crate) fn ok_resp(request_id: u64) -> DaemonResponse {
    DaemonResponse {
        request_id,
        result: Some(daemon_response::Result::Ok(OkResponse {})),
    }
}

pub(crate) fn error_resp(request_id: u64, message: &str) -> DaemonResponse {
    DaemonResponse {
        request_id,
        result: Some(daemon_response::Result::Error(ErrorResponse {
            message: message.to_string(),
            ..Default::default()
        })),
    }
}

#[cfg(not(feature = "network"))]
pub(crate) fn origin_to_proto(
    origin: &ValueOrigin,
    config_path: Option<&PathBuf>,
) -> (ConfigValueSource, String) {
    match origin {
        ValueOrigin::Default => (ConfigValueSource::Default, String::new()),
        ValueOrigin::Base(path) => (ConfigValueSource::Base, path.display().to_string()),
        ValueOrigin::Top(path) => (
            ConfigValueSource::Config,
            path.as_ref()
                .or(config_path)
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        ),
    }
}

#[cfg(not(feature = "network"))]
pub(crate) fn config_error_to_ipc(
    err: &ConfigError,
    fallback_path: Option<&PathBuf>,
) -> ConfigErrorInfo {
    let file_path = err
        .file_path()
        .map(|p| p.display().to_string())
        .or_else(|| fallback_path.map(|p| p.display().to_string()))
        .unwrap_or_default();
    let (line, column, has_location) = match err.location() {
        Some((l, c)) => (
            u32::try_from(l).unwrap_or(u32::MAX),
            u32::try_from(c).unwrap_or(u32::MAX),
            true,
        ),
        None => (0, 0, false),
    };
    ConfigErrorInfo {
        file_path,
        line,
        column,
        has_location,
        message: err.to_string(),
    }
}

pub(crate) fn sync_local_remap_keys<C: EdgeMonitor>(
    backend: &mut C,
    local_remap_keys: &EvdevBitset,
    paused: bool,
) -> Result<(), C::Error> {
    if paused {
        return backend.set_local_remap_keys(&[]);
    }
    let mut raw_codes = Vec::new();
    local_remap_keys.collect_u32_into(&mut raw_codes);
    let keys: Vec<KeyCode> = raw_codes
        .into_iter()
        .filter_map(|c| u16::try_from(c).ok().map(KeyCode::from_raw))
        .collect();
    backend.set_local_remap_keys(&keys)
}
