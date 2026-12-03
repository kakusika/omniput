//! Local IPC endpoint addressing, default per-user endpoint discovery, and
//! shared IPC error types.

use std::fmt;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use thiserror::Error;

use crate::framing::IpcFrameError;

/// Platform-native local IPC endpoint identifier.
///
/// On Unix this is a filesystem socket path; on Windows it is a named-pipe
/// path (`\\.\pipe\<name>`, with relative names normalized automatically).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcEndpoint(PathBuf);

impl IpcEndpoint {
    /// Creates an [`IpcEndpoint`] from a filesystem path (Unix) or pipe name /
    /// path (Windows; relative names are normalized to `\\.\pipe\<name>`).
    #[must_use]
    pub fn from_path(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }

    /// Returns the underlying path representation.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

impl From<PathBuf> for IpcEndpoint {
    fn from(value: PathBuf) -> Self {
        Self(value)
    }
}

impl fmt::Display for IpcEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.display())
    }
}

/// Candidate member returned when a PC target query matches multiple members.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmbiguousTargetCandidate {
    pub name: String,
    pub fingerprint: String,
    pub online: bool,
    pub is_local: bool,
}

/// Errors produced by local IPC client/server operations.
#[derive(Debug, Error)]
pub enum IpcError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("IPC framing error: {0}")]
    Frame(#[from] IpcFrameError),
    #[error("another omniput daemon is already running at `{0}`")]
    AlreadyRunning(String),
    #[error(
        "the omniput daemon is not running (nothing is listening at `{0}`); start it with `omniput service start` or `omniput-daemon`"
    )]
    DaemonNotRunning(String),
    #[error("failed to determine default IPC endpoint: {0}")]
    EndpointUnavailable(String),
    #[error("{message}")]
    AmbiguousTarget {
        query: String,
        candidates: Vec<AmbiguousTargetCandidate>,
        message: String,
    },
    #[error("{message}")]
    UnknownTarget { query: String, message: String },
    #[error("{message}")]
    ConfigPathUnavailable { message: String },
    #[error("{message}")]
    ConfigInvalid { path: String, message: String },
    #[error("{message}")]
    ConfigWriteFailed { path: String, message: String },
    #[error("{0}")]
    ModuleInvalidName(String),
    #[error("{message}")]
    ModuleAlreadyRegistered { name: String, message: String },
    #[error("{0}")]
    ModuleNotRegistered(String),
    #[error("{message}")]
    ModulePeerOffline { peer: String, message: String },
    #[error("{message}")]
    ModulePeerAbsent {
        peer: String,
        module: String,
        message: String,
    },
    #[error("{0}")]
    ModuleQueueFull(String),
    #[error("{0}")]
    ModulePayloadTooLarge(String),
    #[error("{0}")]
    ModuleTransferNotFound(String),
    #[error("{0}")]
    ModuleBusy(String),
    #[error("daemon returned error: {0}")]
    Remote(String),
    #[error("IPC connection closed unexpectedly")]
    Disconnected,
    #[error("unexpected IPC response variant")]
    UnexpectedResponse,
}

/// Returns the default OS-appropriate per-user IPC endpoint:
///
/// - **Unix:** `$XDG_RUNTIME_DIR/omniput/omniput.sock` (falling back to
///   `$XDG_STATE_HOME/omniput/omniput.sock` or the local data directory).
/// - **Windows:** `\\.\pipe\omniput-ipc-<user>` (protected by a current-user
///   DACL).
pub fn default_ipc_endpoint() -> Result<IpcEndpoint, IpcError> {
    #[cfg(unix)]
    {
        let proj = ProjectDirs::from("", "", "omniput").ok_or_else(|| {
            IpcError::EndpointUnavailable("could not determine per-user directories".to_string())
        })?;
        let dir = proj
            .runtime_dir()
            .map(Path::to_path_buf)
            .or_else(|| proj.state_dir().map(|p| p.to_path_buf()))
            .unwrap_or_else(|| proj.data_local_dir().to_path_buf());
        Ok(IpcEndpoint(dir.join("omniput.sock")))
    }
    #[cfg(target_os = "windows")]
    {
        let _ = ProjectDirs::from("", "", "omniput");
        Ok(IpcEndpoint(PathBuf::from(
            crate::win_pipe::default_pipe_name(),
        )))
    }
}
