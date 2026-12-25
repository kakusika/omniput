//! Client SDK for external `omniput` modules.
//!
//! Modules are standalone OS processes managed independently from `omniput-core`
//! (e.g., via `systemd --user` or Windows Task Scheduler). They connect to the
//! running daemon over local IPC (`omniput-ipc`) and link against this crate.
//!
//! # Features
//!
//! - **Startup wait & automatic reconnect:** If `omniput-core` is not running yet
//!   when [`ModuleClient::connect`] is called, the SDK waits and retries with
//!   capped exponential backoff until core accepts registration (unless aborted by
//!   duplicate-name rejection, invalid module name, or a stop signal). If core
//!   restarts while connected, the SDK emits [`ConnectionState::Disconnected`],
//!   retries with capped backoff, re-registers automatically, and emits
//!   [`ConnectionState::Connected`].
//! - **Unique live registration:** Only one live registration per module name is
//!   permitted per core daemon; a second live registration fails immediately with
//!   [`ModuleError::AlreadyRegistered`].
//! - **Declarative module config sections:** Receives the module's merged opaque
//!   `cotomet::Value` section plus per-layer origins (`base`, `config`), supports
//!   `serde` deserialization, and reports structured validation errors back to
//!   core for `omniput status` and `omniput config check`.
//! - **Small reliable messages & chunked blobs:** Sends small (`<= 4 KiB`)
//!   ordered messages and multi-MiB (`<= 64 MiB` core cap) blobs streamed over IPC
//!   with progress, completion/failure outcomes, bilateral cancellation, and
//!   bounded memory. Payloads are never logged or included in `Debug` output.
//! - **Presence & focus events:** Tracks connected peers and which modules each
//!   peer runs, and delivers typed [`ModuleEvent::FocusChanged`] transitions
//!   (`from`, `to`, `reason`).
//! - **Displays:** Delivers the displays of every known PC on registration and
//!   again whenever they change ([`ModuleEvent::OutputsChanged`]), and where the
//!   PCs of the group are placed ([`ModuleEvent::LayoutChanged`]).

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

mod borders;

pub use borders::{SharedBorder, shared_borders};
pub use cotomet;
pub use omniput_config::LayoutDirection;
use omniput_config::{is_core_config_key, parse_module_section_value};
use omniput_ipc::{IpcClient, IpcClientWriter, IpcEventReceiver};
pub use omniput_ipc::{IpcEndpoint, IpcError, control, default_ipc_endpoint};
use omniput_proto::ipc_wire::ipc::{
    self, ConfigValueSource, FocusKind, ModuleBlobOutcome as ProtoBlobOutcome,
    ModuleConfigError as ProtoConfigError, ModuleConfigSection as ProtoConfigSection,
    ModuleNoticeSeverity as ProtoNoticeSeverity, RegisterModuleResponse, ipc_event,
};
pub use omniput_proto::ipc_wire::ipc::{LayoutDisplay, LayoutPc, PcOutputs, ScreenOutputInfo};
pub use omniput_proto::{
    IPC_BLOB_CHUNK_BYTES, MAX_BLOB_BYTES, MAX_MODULE_MESSAGE_BYTES, ModuleNameError,
    validate_module_name,
};
use thiserror::Error;

/// Callback invoked automatically when module configuration arrives or when
/// `omniput config check` requests dry-run validation.
pub type ModuleValidator =
    Arc<dyn Fn(&ModuleConfigSection) -> Vec<ModuleValidationError> + Send + Sync>;

/// Exponential reconnect backoff parameters when waiting for core startup or
/// recovering from a core restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconnectPolicy {
    /// Delay before the first reconnect attempt.
    pub base_delay: Duration,
    /// Upper bound on backoff between retries.
    pub max_delay: Duration,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            base_delay: Duration::from_millis(100),
            max_delay: Duration::from_secs(10),
        }
    }
}

impl ReconnectPolicy {
    /// Returns the capped exponential delay for 0-based retry `attempt`.
    #[must_use]
    pub fn delay_for_attempt(&self, attempt: u32) -> Duration {
        let base_ms = u64::try_from(self.base_delay.as_millis()).unwrap_or(u64::MAX);
        let max_ms = u64::try_from(self.max_delay.as_millis())
            .unwrap_or(u64::MAX)
            .max(base_ms);
        let shift = attempt.min(20);
        let mult = 1u64.checked_shl(shift).unwrap_or(u64::MAX);
        Duration::from_millis(base_ms.saturating_mul(mult).min(max_ms))
    }
}

/// Options used to connect and register a module with `omniput-core`.
#[derive(Clone)]
pub struct ModuleOptions {
    /// Unique module name (`1..=32` chars, lowercase ASCII `a-z`, `0-9`, `-`).
    pub name: String,
    /// Module-defined protocol version advertised to peers.
    pub protocol_version: u32,
    /// Optional local IPC endpoint override (`None` uses [`default_ipc_endpoint`]).
    pub endpoint: Option<IpcEndpoint>,
    /// Maximum blob payload size accepted by this module (clamped by core's
    /// [`MAX_BLOB_BYTES`]).
    pub max_blob_bytes: u64,
    /// Retry/reconnect backoff timing when waiting for `omniput-core`.
    pub reconnect_policy: ReconnectPolicy,
    /// Optional validator invoked automatically on initial config, hot reloads,
    /// and interactive `omniput config check` requests.
    pub validator: Option<ModuleValidator>,
}

impl ModuleOptions {
    /// Creates options for `name` and `protocol_version` using default endpoint,
    /// core maximum blob limit ([`MAX_BLOB_BYTES`]), and default backoff.
    #[must_use]
    pub fn new(name: impl Into<String>, protocol_version: u32) -> Self {
        Self {
            name: name.into(),
            protocol_version,
            endpoint: None,
            max_blob_bytes: MAX_BLOB_BYTES as u64,
            reconnect_policy: ReconnectPolicy::default(),
            validator: None,
        }
    }

    /// Overrides the local IPC endpoint (useful for isolated tests or multi-instance setups).
    #[must_use]
    pub fn with_endpoint(mut self, endpoint: IpcEndpoint) -> Self {
        self.endpoint = Some(endpoint);
        self
    }

    /// Caps the maximum inbound and outbound blob size for this module.
    #[must_use]
    pub const fn with_max_blob_bytes(mut self, max_blob_bytes: u64) -> Self {
        self.max_blob_bytes = max_blob_bytes;
        self
    }

    /// Overrides the capped exponential backoff policy.
    #[must_use]
    pub const fn with_reconnect_policy(mut self, policy: ReconnectPolicy) -> Self {
        self.reconnect_policy = policy;
        self
    }

    /// Installs an automatic configuration validator callback.
    #[must_use]
    pub fn with_validator<F>(mut self, validator: F) -> Self
    where
        F: Fn(&ModuleConfigSection) -> Vec<ModuleValidationError> + Send + Sync + 'static,
    {
        self.validator = Some(Arc::new(validator));
        self
    }
}

/// Source layer category for a module configuration contribution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigLayerSource {
    Default,
    Base,
    Config,
    Runtime,
}

/// One layer's contribution to a module's configuration section.
#[derive(Debug, Clone, PartialEq)]
pub struct ModuleConfigLayer {
    pub source: ConfigLayerSource,
    pub file_path: String,
    pub ctmt: String,
    pub value: Option<cotomet::Value>,
}

/// Merged module configuration section delivered by core along with its layer
/// provenance.
#[derive(Debug, Clone, PartialEq)]
pub struct ModuleConfigSection {
    pub module_name: String,
    pub generation: u64,
    pub present: bool,
    pub merged_ctmt: String,
    pub value: Option<cotomet::Value>,
    pub layers: Vec<ModuleConfigLayer>,
}

impl ModuleConfigSection {
    /// Deserializes the merged opaque [`cotomet::Value`] into `T`, returning
    /// `Ok(None)` when the module section is absent from configuration.
    pub fn deserialize<T: serde::de::DeserializeOwned>(
        &self,
    ) -> Result<Option<T>, cotomet::SerdeError> {
        match &self.value {
            Some(v) => cotomet::from_value(v.clone()).map(Some),
            None => Ok(None),
        }
    }

    /// Returns the highest-priority non-empty source file path that contributed
    /// to this section, if any.
    #[must_use]
    pub fn primary_source_file(&self) -> Option<&str> {
        self.layers
            .iter()
            .rev()
            .find_map(|l| (!l.file_path.is_empty()).then_some(l.file_path.as_str()))
    }
}

/// Structured validation error reported back to core for `omniput status` and
/// `omniput config check`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleValidationError {
    pub file_path: String,
    pub key_path: String,
    pub message: String,
}

impl ModuleValidationError {
    /// Constructs a structured validation error.
    #[must_use]
    pub fn new(
        file_path: impl Into<String>,
        key_path: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            file_path: file_path.into(),
            key_path: key_path.into(),
            message: message.into(),
        }
    }
}

/// Live registration info for a module running on a PC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleInfo {
    pub name: String,
    pub protocol_version: u32,
}

/// Snapshot of a peer's connectivity and live running modules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerState {
    pub name: String,
    pub fingerprint: String,
    pub connected: bool,
    pub modules: Vec<ModuleInfo>,
    /// Reachable socket addresses for this peer (active address first).
    pub peer_addrs: Vec<String>,
    /// 32-byte module-specific symmetric key derived from the peer Noise session.
    pub module_key: Option<[u8; 32]>,
}

impl PeerState {
    /// Returns the protocol version if this peer currently has `module_name` registered.
    #[must_use]
    pub fn has_module(&self, module_name: &str) -> Option<u32> {
        self.modules
            .iter()
            .find(|m| m.name == module_name)
            .map(|m| m.protocol_version)
    }
}

/// Local PC identity reported upon registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalIdentity {
    pub name: String,
    pub fingerprint: String,
}

/// Origin or destination PC in a focus-change event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FocusEndpoint {
    pub name: String,
    pub fingerprint: String,
    pub is_local: bool,
}

/// Reason keyboard/mouse focus moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusChangeReason {
    Unspecified,
    EdgeCrossing,
    Hotkey,
    CliOrIpc,
    EmergencyMouse,
    EmergencyKeyboard,
    PeerTimeout,
    TargetHigherIntegrity,
    TargetEmitFailed,
    TargetShutdown,
    TargetDisconnected,
    CaptureFailed,
    MaxGrab,
    DaemonShutdown,
    TargetLocked,
    RemoteEnter,
    RemoteLeave,
}

/// Severity level for a module-emitted IPC-visible notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleNoticeSeverity {
    Info,
    Warning,
    Error,
}

/// Terminal outcome of an inbound or outbound blob transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlobOutcome {
    Completed,
    CancelledLocal,
    CancelledByPeer,
    PeerOffline,
    PeerModuleAbsent,
    TimedOut,
    TooLarge,
    Rejected,
    ProtocolError,
}

/// Local IPC connection lifecycle state exposed to the module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Connected {
        local_name: String,
        local_fingerprint: String,
    },
    Disconnected {
        reason: String,
    },
}

/// Events delivered to a registered module over [`ModuleClient::events`].
///
/// The [`fmt::Debug`] implementation intentionally redacts message and blob
/// payload contents so secrets cannot leak into logs.
#[derive(Clone, PartialEq)]
pub enum ModuleEvent {
    ConnectionState(ConnectionState),
    ConfigUpdated(ModuleConfigSection),
    /// Emitted for interactive `omniput config check` requests when no automatic
    /// [`ModuleOptions::validator`] was installed. Call
    /// [`ModuleClient::reply_config_validation`] with the matching `validation_id`.
    ValidateConfig {
        validation_id: u64,
        config: ModuleConfigSection,
    },
    PeerPresence {
        peer: PeerState,
        same_module_present: bool,
    },
    FocusChanged {
        from: FocusEndpoint,
        to: FocusEndpoint,
        reason: FocusChangeReason,
        detail: String,
    },
    /// The displays of one PC became known or changed. Sent for every known PC
    /// right after registration, then on each change, always with the complete
    /// list. A PC going offline is reported by [`ModuleEvent::PeerPresence`].
    OutputsChanged(PcOutputs),
    /// The complete placement of the group's PCs in their shared plane. Sent
    /// right after registration and on each change.
    LayoutChanged(Vec<LayoutPc>),
    MessageReceived {
        peer_name: String,
        peer_fingerprint: String,
        payload: Vec<u8>,
    },
    BlobIncoming {
        transfer_id: u64,
        peer_name: String,
        peer_fingerprint: String,
        total_bytes: u64,
    },
    BlobProgress {
        transfer_id: u64,
        peer_fingerprint: String,
        is_outbound: bool,
        bytes_transferred: u64,
        total_bytes: u64,
    },
    /// A blob has arrived. `transfer_id` is this PC's own number for it, not
    /// the one [`ModuleHandle::send_blob`] returned on the other PC: put into
    /// the blob whatever is needed to recognise it.
    BlobReceived {
        transfer_id: u64,
        peer_name: String,
        peer_fingerprint: String,
        data: Vec<u8>,
    },
    BlobFinished {
        transfer_id: u64,
        peer_name: String,
        peer_fingerprint: String,
        is_outbound: bool,
        outcome: BlobOutcome,
        reason: String,
    },
    DaemonStopping,
}

impl fmt::Debug for ModuleEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConnectionState(s) => f.debug_tuple("ConnectionState").field(s).finish(),
            Self::ConfigUpdated(c) => f.debug_tuple("ConfigUpdated").field(c).finish(),
            Self::ValidateConfig {
                validation_id,
                config,
            } => f
                .debug_struct("ValidateConfig")
                .field("validation_id", validation_id)
                .field("config", config)
                .finish(),
            Self::PeerPresence {
                peer,
                same_module_present,
            } => f
                .debug_struct("PeerPresence")
                .field("peer", peer)
                .field("same_module_present", same_module_present)
                .finish(),
            Self::FocusChanged {
                from,
                to,
                reason,
                detail,
            } => f
                .debug_struct("FocusChanged")
                .field("from", from)
                .field("to", to)
                .field("reason", reason)
                .field("detail", detail)
                .finish(),
            Self::OutputsChanged(pc) => f.debug_tuple("OutputsChanged").field(pc).finish(),
            Self::LayoutChanged(pcs) => f.debug_tuple("LayoutChanged").field(pcs).finish(),
            Self::MessageReceived {
                peer_name,
                peer_fingerprint,
                payload,
            } => f
                .debug_struct("MessageReceived")
                .field("peer_name", peer_name)
                .field("peer_fingerprint", peer_fingerprint)
                .field("payload_len", &payload.len())
                .finish(),
            Self::BlobIncoming {
                transfer_id,
                peer_name,
                peer_fingerprint,
                total_bytes,
            } => f
                .debug_struct("BlobIncoming")
                .field("transfer_id", transfer_id)
                .field("peer_name", peer_name)
                .field("peer_fingerprint", peer_fingerprint)
                .field("total_bytes", total_bytes)
                .finish(),
            Self::BlobProgress {
                transfer_id,
                peer_fingerprint,
                is_outbound,
                bytes_transferred,
                total_bytes,
            } => f
                .debug_struct("BlobProgress")
                .field("transfer_id", transfer_id)
                .field("peer_fingerprint", peer_fingerprint)
                .field("is_outbound", is_outbound)
                .field("bytes_transferred", bytes_transferred)
                .field("total_bytes", total_bytes)
                .finish(),
            Self::BlobReceived {
                transfer_id,
                peer_name,
                peer_fingerprint,
                data,
            } => f
                .debug_struct("BlobReceived")
                .field("transfer_id", transfer_id)
                .field("peer_name", peer_name)
                .field("peer_fingerprint", peer_fingerprint)
                .field("data_len", &data.len())
                .finish(),
            Self::BlobFinished {
                transfer_id,
                peer_name,
                peer_fingerprint,
                is_outbound,
                outcome,
                reason,
            } => f
                .debug_struct("BlobFinished")
                .field("transfer_id", transfer_id)
                .field("peer_name", peer_name)
                .field("peer_fingerprint", peer_fingerprint)
                .field("is_outbound", is_outbound)
                .field("outcome", outcome)
                .field("reason", reason)
                .finish(),
            Self::DaemonStopping => write!(f, "DaemonStopping"),
        }
    }
}

/// Typed errors returned by [`ModuleClient`] operations.
#[derive(Debug, Error)]
pub enum ModuleError {
    #[error(transparent)]
    InvalidName(#[from] ModuleNameError),
    #[error("module name `{module}` collides with a reserved core configuration key")]
    ReservedName { module: String },
    #[error("module `{module}` is already registered on core: {message}")]
    AlreadyRegistered { module: String, message: String },
    #[error("not currently connected to omniput-core")]
    NotConnected,
    #[error("module registration rejected or missing: {0}")]
    NotRegistered(String),
    #[error("peer `{peer}` is offline: {message}")]
    PeerOffline { peer: String, message: String },
    #[error("module `{module}` is not running on peer `{peer}`: {message}")]
    PeerModuleAbsent {
        peer: String,
        module: String,
        message: String,
    },
    #[error("outbound module queue full: {0}")]
    QueueFull(String),
    #[error("payload size {size} bytes exceeds limit {max} bytes")]
    PayloadTooLarge { size: usize, max: usize },
    #[error("unknown blob transfer `{0}`")]
    TransferNotFound(u64),
    #[error("transfer subsystem busy: {0}")]
    Busy(String),
    #[error("connection attempt cancelled before reaching omniput-core")]
    Cancelled,
    #[error("IPC error: {0}")]
    Ipc(IpcError),
}

impl From<IpcError> for ModuleError {
    fn from(err: IpcError) -> Self {
        match err {
            IpcError::ModuleInvalidName(msg) => {
                Self::NotRegistered(format!("invalid module name: {msg}"))
            }
            IpcError::ModuleAlreadyRegistered { name, message } => Self::AlreadyRegistered {
                module: name,
                message,
            },
            IpcError::ModuleNotRegistered(msg) => Self::NotRegistered(msg),
            IpcError::ModulePeerOffline { peer, message } => Self::PeerOffline { peer, message },
            IpcError::ModulePeerAbsent {
                peer,
                module,
                message,
            } => Self::PeerModuleAbsent {
                peer,
                module,
                message,
            },
            IpcError::ModuleQueueFull(msg) => Self::QueueFull(msg),
            IpcError::ModulePayloadTooLarge(msg) => Self::NotRegistered(msg),
            IpcError::ModuleTransferNotFound(msg) => {
                let id = msg
                    .split_whitespace()
                    .last()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                Self::TransferNotFound(id)
            }
            IpcError::ModuleBusy(msg) => Self::Busy(msg),
            IpcError::Disconnected => Self::NotConnected,
            other => Self::Ipc(other),
        }
    }
}

struct SharedState {
    connected: bool,
    local_identity: Option<LocalIdentity>,
    peers: HashMap<String, PeerState>,
    focus: Option<FocusEndpoint>,
    writer: Option<IpcClientWriter>,
}

struct InboundBlobBuf {
    peer_name: String,
    peer_fingerprint: String,
    total_bytes: u64,
    data: Vec<u8>,
}

/// Thread-safe cloneable handle for sending module commands and reading cached
/// state while another thread consumes [`ModuleClient::events`].
#[derive(Clone)]
pub struct ModuleHandle {
    module_name: String,
    max_blob_bytes: u64,
    shared: Arc<Mutex<SharedState>>,
}

impl ModuleHandle {
    /// Registered module name.
    #[must_use]
    pub fn module_name(&self) -> &str {
        &self.module_name
    }

    /// Configured maximum blob size in bytes.
    #[must_use]
    pub const fn max_blob_bytes(&self) -> u64 {
        self.max_blob_bytes
    }

    /// Returns `true` when currently connected and registered with core.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.shared.lock().unwrap().connected
    }

    /// Returns the local PC identity reported by core during registration.
    #[must_use]
    pub fn local_identity(&self) -> Option<LocalIdentity> {
        self.shared.lock().unwrap().local_identity.clone()
    }

    /// Returns the current known peer snapshot sorted by name/fingerprint.
    #[must_use]
    pub fn peers(&self) -> Vec<PeerState> {
        let mut list: Vec<PeerState> = self
            .shared
            .lock()
            .unwrap()
            .peers
            .values()
            .cloned()
            .collect();
        list.sort_by(|a, b| a.name.cmp(&b.name).then(a.fingerprint.cmp(&b.fingerprint)));
        list
    }

    /// Returns currently online peers running this same module name.
    #[must_use]
    pub fn peers_with_module(&self) -> Vec<PeerState> {
        self.peers()
            .into_iter()
            .filter(|p| p.connected && p.has_module(&self.module_name).is_some())
            .collect()
    }

    /// Returns the latest known PC holding keyboard/mouse focus, if known.
    #[must_use]
    pub fn current_focus(&self) -> Option<FocusEndpoint> {
        self.shared.lock().unwrap().focus.clone()
    }

    /// Sends a small (`<= 4 KiB`) reliable ordered message to the same module
    /// on `peer_fingerprint`.
    pub fn send_message(&self, peer_fingerprint: &str, payload: &[u8]) -> Result<(), ModuleError> {
        if payload.len() > MAX_MODULE_MESSAGE_BYTES {
            return Err(ModuleError::PayloadTooLarge {
                size: payload.len(),
                max: MAX_MODULE_MESSAGE_BYTES,
            });
        }
        let writer = self.active_writer()?;
        writer
            .module_send_message(peer_fingerprint, payload.to_vec())
            .map_err(ModuleError::from)
    }

    /// Initiates a reliable, rate-capped blob transfer to the same module on
    /// `peer_fingerprint`, streaming chunks to core over IPC and returning the
    /// transfer ID used in subsequent progress, completion, and cancellation APIs.
    pub fn send_blob(&self, peer_fingerprint: &str, data: &[u8]) -> Result<u64, ModuleError> {
        let max_u64 = self.max_blob_bytes.min(MAX_BLOB_BYTES as u64);
        if (data.len() as u64) > max_u64 {
            return Err(ModuleError::PayloadTooLarge {
                size: data.len(),
                max: usize::try_from(max_u64).unwrap_or(MAX_BLOB_BYTES),
            });
        }
        let writer = self.active_writer()?;
        let started = writer
            .module_start_blob(peer_fingerprint, data.len() as u64)
            .map_err(ModuleError::from)?;
        let transfer_id = started.transfer_id;
        let mut offset = 0usize;
        for chunk in data.chunks(IPC_BLOB_CHUNK_BYTES) {
            writer
                .module_send_blob_chunk(transfer_id, offset as u64, chunk.to_vec())
                .map_err(ModuleError::from)?;
            offset += chunk.len();
        }
        Ok(transfer_id)
    }

    /// Cancels an active inbound or outbound blob transfer.
    pub fn cancel_blob(&self, transfer_id: u64, reason: &str) -> Result<(), ModuleError> {
        let writer = self.active_writer()?;
        writer
            .module_cancel_blob(transfer_id, reason)
            .map_err(ModuleError::from)
    }

    /// Emits a typed IPC-visible notice to subscribers (for example CLI/GUI).
    pub fn emit_notice(
        &self,
        event_kind: &str,
        severity: ModuleNoticeSeverity,
        peer_fingerprint: &str,
        reason: &str,
    ) -> Result<(), ModuleError> {
        let writer = self.active_writer()?;
        let proto_sev = match severity {
            ModuleNoticeSeverity::Info => ProtoNoticeSeverity::Info,
            ModuleNoticeSeverity::Warning => ProtoNoticeSeverity::Warning,
            ModuleNoticeSeverity::Error => ProtoNoticeSeverity::Error,
        };
        writer
            .module_emit_notice(event_kind, proto_sev, peer_fingerprint, reason)
            .map_err(ModuleError::from)
    }

    /// Reports configuration validation errors for the currently active config
    /// generation back to core (`omniput status`).
    pub fn report_config_errors(
        &self,
        generation: u64,
        errors: Vec<ModuleValidationError>,
    ) -> Result<(), ModuleError> {
        let writer = self.active_writer()?;
        writer
            .report_module_config_errors(generation, to_proto_errors(errors))
            .map_err(ModuleError::from)
    }

    /// Answers an interactive [`ModuleEvent::ValidateConfig`] request triggered
    /// by `omniput config check`.
    pub fn reply_config_validation(
        &self,
        validation_id: u64,
        errors: Vec<ModuleValidationError>,
    ) -> Result<(), ModuleError> {
        let writer = self.active_writer()?;
        writer
            .reply_module_config_validation(validation_id, to_proto_errors(errors))
            .map_err(ModuleError::from)
    }

    fn active_writer(&self) -> Result<IpcClientWriter, ModuleError> {
        self.shared
            .lock()
            .unwrap()
            .writer
            .clone()
            .ok_or(ModuleError::NotConnected)
    }
}

/// Live client handle for an external module registered with `omniput-core`.
pub struct ModuleClient {
    handle: ModuleHandle,
    events_rx: mpsc::Receiver<ModuleEvent>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl ModuleClient {
    /// Connects to `omniput-core`, waits with capped backoff if core is not
    /// running yet, registers the module, and spawns the background supervisor
    /// loop that delivers events and reconnects if core restarts.
    pub fn connect(options: ModuleOptions) -> Result<Self, ModuleError> {
        Self::connect_with_stop(options, Arc::new(AtomicBool::new(false)))
    }

    /// Like [`ModuleClient::connect`], allowing `stop` to cancel waiting while
    /// core is unavailable.
    pub fn connect_with_stop(
        mut options: ModuleOptions,
        stop: Arc<AtomicBool>,
    ) -> Result<Self, ModuleError> {
        validate_module_name(&options.name)?;
        if is_core_config_key(&options.name) {
            return Err(ModuleError::ReservedName {
                module: options.name,
            });
        }
        if options.max_blob_bytes == 0 || options.max_blob_bytes > MAX_BLOB_BYTES as u64 {
            options.max_blob_bytes = MAX_BLOB_BYTES as u64;
        }
        let endpoint = match &options.endpoint {
            Some(ep) => ep.clone(),
            None => default_ipc_endpoint().map_err(ModuleError::Ipc)?,
        };

        let (writer, event_rx, reg) = connect_and_register(&endpoint, &options, &stop)?;
        let initial_peers: HashMap<String, PeerState> = reg
            .peers
            .iter()
            .map(|p| {
                let ps = PeerState {
                    name: p.name.clone(),
                    fingerprint: p.fingerprint.clone(),
                    connected: p.connected,
                    modules: p
                        .modules
                        .iter()
                        .map(|m| ModuleInfo {
                            name: m.name.clone(),
                            protocol_version: m.protocol_version,
                        })
                        .collect(),
                    peer_addrs: p.peer_addrs.clone(),
                    module_key: p.module_key.as_slice().try_into().ok(),
                };
                (p.fingerprint.clone(), ps)
            })
            .collect();
        let initial_focus =
            focus_state_to_endpoint(reg.focus.as_ref(), &reg.local_name, &reg.local_fingerprint);
        let local_id = LocalIdentity {
            name: reg.local_name.clone(),
            fingerprint: reg.local_fingerprint.clone(),
        };

        let shared = Arc::new(Mutex::new(SharedState {
            connected: true,
            local_identity: Some(local_id),
            peers: initial_peers,
            focus: Some(initial_focus),
            writer: Some(writer.clone()),
        }));
        let (ev_tx, ev_rx) = mpsc::channel::<ModuleEvent>();

        emit_initial_registration(&options, &writer, &reg, &ev_tx);

        let worker_shared = Arc::clone(&shared);
        let worker_stop = Arc::clone(&stop);
        let worker_opts = options.clone();
        let worker = thread::Builder::new()
            .name(format!("omniput-mod-{}", options.name))
            .spawn(move || {
                supervisor_loop(
                    worker_opts,
                    endpoint,
                    writer,
                    event_rx,
                    worker_shared,
                    ev_tx,
                    worker_stop,
                );
            })
            .map_err(|err| ModuleError::Ipc(IpcError::Io(err)))?;

        Ok(Self {
            handle: ModuleHandle {
                module_name: options.name,
                max_blob_bytes: options.max_blob_bytes,
                shared,
            },
            events_rx: ev_rx,
            stop,
            worker: Some(worker),
        })
    }

    /// Returns a cloneable [`ModuleHandle`] that can be sent to other threads
    /// for sending commands while this thread reads [`ModuleClient::events`].
    #[must_use]
    pub fn handle(&self) -> ModuleHandle {
        self.handle.clone()
    }

    /// Registered module name.
    #[must_use]
    pub fn module_name(&self) -> &str {
        self.handle.module_name()
    }

    /// Configured maximum blob size in bytes.
    #[must_use]
    pub const fn max_blob_bytes(&self) -> u64 {
        self.handle.max_blob_bytes()
    }

    /// Receiver of asynchronous [`ModuleEvent`] notifications.
    #[must_use]
    pub const fn events(&self) -> &mpsc::Receiver<ModuleEvent> {
        &self.events_rx
    }

    /// Blocks until the next [`ModuleEvent`] arrives or the client shuts down.
    pub fn recv_event(&self) -> Result<ModuleEvent, mpsc::RecvError> {
        self.events_rx.recv()
    }

    /// Attempts to receive the next queued [`ModuleEvent`] without blocking.
    pub fn try_recv_event(&self) -> Result<ModuleEvent, mpsc::TryRecvError> {
        self.events_rx.try_recv()
    }

    /// Waits up to `timeout` for the next [`ModuleEvent`].
    pub fn recv_event_timeout(
        &self,
        timeout: Duration,
    ) -> Result<ModuleEvent, mpsc::RecvTimeoutError> {
        self.events_rx.recv_timeout(timeout)
    }

    /// Returns `true` when currently connected and registered with core.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.handle.is_connected()
    }

    /// Returns the local PC identity reported by core during registration.
    #[must_use]
    pub fn local_identity(&self) -> Option<LocalIdentity> {
        self.handle.local_identity()
    }

    /// Returns the current known peer snapshot sorted by name/fingerprint.
    #[must_use]
    pub fn peers(&self) -> Vec<PeerState> {
        self.handle.peers()
    }

    /// Returns currently online peers running this same module name.
    #[must_use]
    pub fn peers_with_module(&self) -> Vec<PeerState> {
        self.handle.peers_with_module()
    }

    /// Returns the latest known PC holding keyboard/mouse focus, if known.
    #[must_use]
    pub fn current_focus(&self) -> Option<FocusEndpoint> {
        self.handle.current_focus()
    }

    /// Sends a small (`<= 4 KiB`) reliable ordered message to the same module
    /// on `peer_fingerprint`.
    pub fn send_message(&self, peer_fingerprint: &str, payload: &[u8]) -> Result<(), ModuleError> {
        self.handle.send_message(peer_fingerprint, payload)
    }

    /// Initiates a reliable, rate-capped blob transfer to the same module on
    /// `peer_fingerprint`.
    pub fn send_blob(&self, peer_fingerprint: &str, data: &[u8]) -> Result<u64, ModuleError> {
        self.handle.send_blob(peer_fingerprint, data)
    }

    /// Cancels an active inbound or outbound blob transfer.
    pub fn cancel_blob(&self, transfer_id: u64, reason: &str) -> Result<(), ModuleError> {
        self.handle.cancel_blob(transfer_id, reason)
    }

    /// Emits a typed IPC-visible notice to subscribers (for example CLI/GUI).
    pub fn emit_notice(
        &self,
        event_kind: &str,
        severity: ModuleNoticeSeverity,
        peer_fingerprint: &str,
        reason: &str,
    ) -> Result<(), ModuleError> {
        self.handle
            .emit_notice(event_kind, severity, peer_fingerprint, reason)
    }

    /// Reports configuration validation errors for the currently active config
    /// generation back to core (`omniput status`).
    pub fn report_config_errors(
        &self,
        generation: u64,
        errors: Vec<ModuleValidationError>,
    ) -> Result<(), ModuleError> {
        self.handle.report_config_errors(generation, errors)
    }

    /// Answers an interactive [`ModuleEvent::ValidateConfig`] request triggered
    /// by `omniput config check`.
    pub fn reply_config_validation(
        &self,
        validation_id: u64,
        errors: Vec<ModuleValidationError>,
    ) -> Result<(), ModuleError> {
        self.handle.reply_config_validation(validation_id, errors)
    }

    /// Stops the background supervisor thread and closes the IPC connection.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        {
            let mut g = self.handle.shared.lock().unwrap();
            g.connected = false;
            g.writer = None;
        }
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl Drop for ModuleClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn connect_and_register(
    endpoint: &IpcEndpoint,
    options: &ModuleOptions,
    stop: &AtomicBool,
) -> Result<(IpcClientWriter, IpcEventReceiver, RegisterModuleResponse), ModuleError> {
    let mut attempt = 0u32;
    loop {
        if stop.load(Ordering::Acquire) {
            return Err(ModuleError::Cancelled);
        }
        match IpcClient::connect(endpoint) {
            Ok(client) => match client.subscribe() {
                Ok(sub) => {
                    let (writer, events) = sub.split();
                    match writer.register_module(
                        &options.name,
                        options.protocol_version,
                        options.max_blob_bytes,
                    ) {
                        Ok(resp) => return Ok((writer, events, resp)),
                        Err(IpcError::ModuleAlreadyRegistered { name, message }) => {
                            return Err(ModuleError::AlreadyRegistered {
                                module: name,
                                message,
                            });
                        }
                        Err(IpcError::ModuleInvalidName(msg)) => {
                            return Err(ModuleError::NotRegistered(msg));
                        }
                        Err(IpcError::DaemonNotRunning(_))
                        | Err(IpcError::Disconnected)
                        | Err(IpcError::Io(_)) => {
                            // Core stopped mid-handshake; treat as transient.
                        }
                        Err(other) => return Err(ModuleError::from(other)),
                    }
                }
                Err(IpcError::DaemonNotRunning(_))
                | Err(IpcError::Io(_))
                | Err(IpcError::Disconnected) => {}
                Err(other) => return Err(ModuleError::from(other)),
            },
            Err(IpcError::DaemonNotRunning(_))
            | Err(IpcError::Io(_))
            | Err(IpcError::Disconnected) => {}
            Err(other) => return Err(ModuleError::from(other)),
        }

        let delay = options.reconnect_policy.delay_for_attempt(attempt);
        attempt = attempt.saturating_add(1);
        sleep_interruptible(delay, stop);
    }
}

fn emit_initial_registration(
    options: &ModuleOptions,
    writer: &IpcClientWriter,
    reg: &RegisterModuleResponse,
    ev_tx: &mpsc::Sender<ModuleEvent>,
) {
    let _ = ev_tx.send(ModuleEvent::ConnectionState(ConnectionState::Connected {
        local_name: reg.local_name.clone(),
        local_fingerprint: reg.local_fingerprint.clone(),
    }));

    if let Some(proto_sec) = &reg.config {
        let sec = parse_config_section(&options.name, reg.config_generation, proto_sec);
        if let Some(validator) = &options.validator {
            let errs = validator(&sec);
            let _ = writer.report_module_config_errors(sec.generation, to_proto_errors(errs));
        }
        let _ = ev_tx.send(ModuleEvent::ConfigUpdated(sec));
    }

    for p in &reg.peers {
        let peer = PeerState {
            name: p.name.clone(),
            fingerprint: p.fingerprint.clone(),
            connected: p.connected,
            modules: p
                .modules
                .iter()
                .map(|m| ModuleInfo {
                    name: m.name.clone(),
                    protocol_version: m.protocol_version,
                })
                .collect(),
            peer_addrs: p.peer_addrs.clone(),
            module_key: p.module_key.as_slice().try_into().ok(),
        };
        let same_module_present = peer.connected && peer.has_module(&options.name).is_some();
        let _ = ev_tx.send(ModuleEvent::PeerPresence {
            peer,
            same_module_present,
        });
    }

    for pc in &reg.outputs {
        let _ = ev_tx.send(ModuleEvent::OutputsChanged(pc.clone()));
    }
    let _ = ev_tx.send(ModuleEvent::LayoutChanged(reg.layout.clone()));
}

fn supervisor_loop(
    options: ModuleOptions,
    endpoint: IpcEndpoint,
    mut writer: IpcClientWriter,
    mut event_rx: IpcEventReceiver,
    shared: Arc<Mutex<SharedState>>,
    ev_tx: mpsc::Sender<ModuleEvent>,
    stop: Arc<AtomicBool>,
) {
    let mut inbound_blobs: HashMap<u64, InboundBlobBuf> = HashMap::new();

    while !stop.load(Ordering::Acquire) {
        let disconnected_reason = loop {
            if stop.load(Ordering::Acquire) {
                return;
            }
            match event_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(Some(ipc_ev)) => {
                    handle_ipc_event(
                        &options,
                        &writer,
                        ipc_ev,
                        &shared,
                        &mut inbound_blobs,
                        &ev_tx,
                    );
                }
                Ok(None) => {}
                Err(IpcError::Disconnected) => break "IPC connection closed".to_string(),
                Err(err) => break err.to_string(),
            }
        };

        inbound_blobs.clear();
        {
            let mut g = shared.lock().unwrap();
            g.connected = false;
            g.writer = None;
        }
        let _ = ev_tx.send(ModuleEvent::ConnectionState(
            ConnectionState::Disconnected {
                reason: disconnected_reason,
            },
        ));

        if stop.load(Ordering::Acquire) {
            return;
        }

        // Wait until core returns, or stop on fatal error / shutdown.
        let (new_writer, new_events, reg) = match connect_and_register(&endpoint, &options, &stop) {
            Ok(parts) => parts,
            Err(_) => return,
        };

        {
            let mut g = shared.lock().unwrap();
            g.connected = true;
            g.local_identity = Some(LocalIdentity {
                name: reg.local_name.clone(),
                fingerprint: reg.local_fingerprint.clone(),
            });
            g.peers.clear();
            for p in &reg.peers {
                g.peers.insert(
                    p.fingerprint.clone(),
                    PeerState {
                        name: p.name.clone(),
                        fingerprint: p.fingerprint.clone(),
                        connected: p.connected,
                        modules: p
                            .modules
                            .iter()
                            .map(|m| ModuleInfo {
                                name: m.name.clone(),
                                protocol_version: m.protocol_version,
                            })
                            .collect(),
                        peer_addrs: p.peer_addrs.clone(),
                        module_key: p.module_key.as_slice().try_into().ok(),
                    },
                );
            }
            g.focus = Some(focus_state_to_endpoint(
                reg.focus.as_ref(),
                &reg.local_name,
                &reg.local_fingerprint,
            ));
            g.writer = Some(new_writer.clone());
        }

        emit_initial_registration(&options, &new_writer, &reg, &ev_tx);
        writer = new_writer;
        event_rx = new_events;
    }
}

fn handle_ipc_event(
    options: &ModuleOptions,
    writer: &IpcClientWriter,
    ev: ipc::IpcEvent,
    shared: &Arc<Mutex<SharedState>>,
    inbound_blobs: &mut HashMap<u64, InboundBlobBuf>,
    ev_tx: &mpsc::Sender<ModuleEvent>,
) {
    let Some(kind) = ev.kind else {
        return;
    };
    match kind {
        ipc_event::Kind::ModuleConfigUpdated(cfg_ev) => {
            if let Some(proto_sec) = cfg_ev.config {
                let sec = parse_config_section(&options.name, cfg_ev.generation, &proto_sec);
                if let Some(validator) = &options.validator {
                    let errs = validator(&sec);
                    let _ =
                        writer.report_module_config_errors(sec.generation, to_proto_errors(errs));
                }
                let _ = ev_tx.send(ModuleEvent::ConfigUpdated(sec));
            }
        }
        ipc_event::Kind::ModuleValidateConfig(val_ev) => {
            if let Some(proto_sec) = val_ev.config {
                let sec = parse_config_section(&options.name, 0, &proto_sec);
                if let Some(validator) = &options.validator {
                    let errs = validator(&sec);
                    let _ = writer.reply_module_config_validation(
                        val_ev.validation_id,
                        to_proto_errors(errs),
                    );
                } else {
                    let _ = ev_tx.send(ModuleEvent::ValidateConfig {
                        validation_id: val_ev.validation_id,
                        config: sec,
                    });
                }
            }
        }
        ipc_event::Kind::ModulePresenceChanged(pres) => {
            let peer = PeerState {
                name: pres.peer_name,
                fingerprint: pres.peer_fingerprint.clone(),
                connected: pres.connected,
                modules: pres
                    .modules
                    .into_iter()
                    .map(|m| ModuleInfo {
                        name: m.name,
                        protocol_version: m.protocol_version,
                    })
                    .collect(),
                peer_addrs: pres.peer_addrs,
                module_key: pres.module_key.as_slice().try_into().ok(),
            };
            let same_module_present = peer.connected && peer.has_module(&options.name).is_some();
            shared
                .lock()
                .unwrap()
                .peers
                .insert(pres.peer_fingerprint, peer.clone());
            let _ = ev_tx.send(ModuleEvent::PeerPresence {
                peer,
                same_module_present,
            });
        }
        ipc_event::Kind::FocusChanged(fc) => {
            let id = shared.lock().unwrap().local_identity.clone();
            let (local_name, local_fp) = id.map(|i| (i.name, i.fingerprint)).unwrap_or_default();
            let from = fc.from.map_or_else(
                || FocusEndpoint {
                    name: local_name.clone(),
                    fingerprint: local_fp.clone(),
                    is_local: true,
                },
                |ep| FocusEndpoint {
                    name: ep.name,
                    fingerprint: ep.fingerprint,
                    is_local: ep.is_local,
                },
            );
            let to = fc.to.map_or_else(
                || focus_state_to_endpoint(fc.focus.as_ref(), &local_name, &local_fp),
                |ep| FocusEndpoint {
                    name: ep.name,
                    fingerprint: ep.fingerprint,
                    is_local: ep.is_local,
                },
            );
            shared.lock().unwrap().focus = Some(to.clone());
            let _ = ev_tx.send(ModuleEvent::FocusChanged {
                from,
                to,
                reason: map_focus_reason(fc.reason),
                detail: fc.detail,
            });
        }
        ipc_event::Kind::ModuleMessageReceived(msg) => {
            if msg.module_name == options.name {
                let _ = ev_tx.send(ModuleEvent::MessageReceived {
                    peer_name: msg.peer_name,
                    peer_fingerprint: msg.peer_fingerprint,
                    payload: msg.payload,
                });
            }
        }
        ipc_event::Kind::ModuleBlobIncoming(inc) => {
            if inc.module_name != options.name {
                return;
            }
            if inc.total_bytes > options.max_blob_bytes {
                let _ = writer.module_cancel_blob(
                    inc.transfer_id,
                    "blob exceeds module max_blob_bytes limit",
                );
                return;
            }
            let Ok(cap) = usize::try_from(inc.total_bytes) else {
                let _ = writer.module_cancel_blob(inc.transfer_id, "blob exceeds usize");
                return;
            };
            inbound_blobs.insert(
                inc.transfer_id,
                InboundBlobBuf {
                    peer_name: inc.peer_name.clone(),
                    peer_fingerprint: inc.peer_fingerprint.clone(),
                    total_bytes: inc.total_bytes,
                    data: Vec::with_capacity(cap),
                },
            );
            let _ = ev_tx.send(ModuleEvent::BlobIncoming {
                transfer_id: inc.transfer_id,
                peer_name: inc.peer_name,
                peer_fingerprint: inc.peer_fingerprint,
                total_bytes: inc.total_bytes,
            });
        }
        ipc_event::Kind::ModuleBlobProgress(prog) => {
            if prog.module_name == options.name {
                let _ = ev_tx.send(ModuleEvent::BlobProgress {
                    transfer_id: prog.transfer_id,
                    peer_fingerprint: prog.peer_fingerprint,
                    is_outbound: prog.is_outbound,
                    bytes_transferred: prog.bytes_transferred,
                    total_bytes: prog.total_bytes,
                });
            }
        }
        ipc_event::Kind::ModuleBlobReceiveChunk(chunk) => {
            if chunk.module_name != options.name {
                return;
            }
            if let Some(buf) = inbound_blobs.get_mut(&chunk.transfer_id) {
                if chunk.offset == buf.data.len() as u64
                    && (buf.data.len() as u64).saturating_add(chunk.data.len() as u64)
                        <= buf.total_bytes
                {
                    buf.data.extend_from_slice(&chunk.data);
                } else {
                    inbound_blobs.remove(&chunk.transfer_id);
                    let _ = writer.module_cancel_blob(
                        chunk.transfer_id,
                        "received invalid IPC blob chunk bounds",
                    );
                }
            }
        }
        ipc_event::Kind::ModuleBlobFinished(fin) => {
            if fin.module_name != options.name {
                return;
            }
            let outcome = map_blob_outcome(fin.outcome);
            if !fin.is_outbound
                && let Some(buf) = inbound_blobs.remove(&fin.transfer_id)
                && outcome == BlobOutcome::Completed
            {
                let _ = ev_tx.send(ModuleEvent::BlobReceived {
                    transfer_id: fin.transfer_id,
                    peer_name: buf.peer_name,
                    peer_fingerprint: buf.peer_fingerprint,
                    data: buf.data,
                });
            }
            let _ = ev_tx.send(ModuleEvent::BlobFinished {
                transfer_id: fin.transfer_id,
                peer_name: fin.peer_name,
                peer_fingerprint: fin.peer_fingerprint,
                is_outbound: fin.is_outbound,
                outcome,
                reason: fin.reason,
            });
        }
        ipc_event::Kind::OutputsChanged(ev) => {
            if let Some(pc) = ev.pc {
                let _ = ev_tx.send(ModuleEvent::OutputsChanged(pc));
            }
        }
        ipc_event::Kind::LayoutChanged(ev) => {
            let _ = ev_tx.send(ModuleEvent::LayoutChanged(ev.layout));
        }
        ipc_event::Kind::DaemonStopping(_) => {
            let _ = ev_tx.send(ModuleEvent::DaemonStopping);
        }
        ipc_event::Kind::PeerChanged(pc) => {
            // Ensure cached connected bit reflects peer disconnects promptly even
            // if PeerChanged arrives before ModulePresenceChanged.
            let mut g = shared.lock().unwrap();
            if let Some(entry) = g.peers.get_mut(&pc.peer_fingerprint) {
                entry.connected = pc.connected;
                if !pc.connected {
                    entry.modules.clear();
                    entry.module_key = None;
                }
            }
        }
        _ => {}
    }
}

fn parse_config_section(
    module_name: &str,
    generation: u64,
    sec: &ProtoConfigSection,
) -> ModuleConfigSection {
    let value = if sec.present {
        parse_module_section_value(module_name, &sec.merged_ctmt).ok()
    } else {
        None
    };
    let layers = sec
        .layers
        .iter()
        .map(|l| ModuleConfigLayer {
            source: map_layer_source(l.source),
            file_path: l.file_path.clone(),
            ctmt: l.ctmt.clone(),
            value: parse_module_section_value(module_name, &l.ctmt).ok(),
        })
        .collect();

    ModuleConfigSection {
        module_name: module_name.to_string(),
        generation,
        present: sec.present,
        merged_ctmt: sec.merged_ctmt.clone(),
        value,
        layers,
    }
}

fn to_proto_errors(errors: Vec<ModuleValidationError>) -> Vec<ProtoConfigError> {
    errors
        .into_iter()
        .map(|e| ProtoConfigError {
            file_path: e.file_path,
            key_path: e.key_path,
            message: e.message,
        })
        .collect()
}

fn map_layer_source(raw: i32) -> ConfigLayerSource {
    match ConfigValueSource::try_from(raw) {
        Ok(ConfigValueSource::Base) => ConfigLayerSource::Base,
        Ok(ConfigValueSource::Config) => ConfigLayerSource::Config,
        Ok(ConfigValueSource::Runtime) => ConfigLayerSource::Runtime,
        _ => ConfigLayerSource::Default,
    }
}

fn focus_state_to_endpoint(
    focus: Option<&ipc::FocusState>,
    local_name: &str,
    local_fingerprint: &str,
) -> FocusEndpoint {
    if let Some(f) = focus
        && f.kind == FocusKind::Remote as i32
    {
        return FocusEndpoint {
            name: f.peer_name.clone(),
            fingerprint: f.peer_fingerprint.clone(),
            is_local: false,
        };
    }
    FocusEndpoint {
        name: local_name.to_string(),
        fingerprint: local_fingerprint.to_string(),
        is_local: true,
    }
}

fn map_focus_reason(raw: i32) -> FocusChangeReason {
    match ipc::FocusChangeReason::try_from(raw) {
        Ok(ipc::FocusChangeReason::EdgeCrossing) => FocusChangeReason::EdgeCrossing,
        Ok(ipc::FocusChangeReason::Hotkey) => FocusChangeReason::Hotkey,
        Ok(ipc::FocusChangeReason::CliOrIpc) => FocusChangeReason::CliOrIpc,
        Ok(ipc::FocusChangeReason::EmergencyMouse) => FocusChangeReason::EmergencyMouse,
        Ok(ipc::FocusChangeReason::EmergencyKeyboard) => FocusChangeReason::EmergencyKeyboard,
        Ok(ipc::FocusChangeReason::PeerTimeout) => FocusChangeReason::PeerTimeout,
        Ok(ipc::FocusChangeReason::TargetHigherIntegrity) => {
            FocusChangeReason::TargetHigherIntegrity
        }
        Ok(ipc::FocusChangeReason::TargetEmitFailed) => FocusChangeReason::TargetEmitFailed,
        Ok(ipc::FocusChangeReason::TargetShutdown) => FocusChangeReason::TargetShutdown,
        Ok(ipc::FocusChangeReason::TargetDisconnected) => FocusChangeReason::TargetDisconnected,
        Ok(ipc::FocusChangeReason::CaptureFailed) => FocusChangeReason::CaptureFailed,
        Ok(ipc::FocusChangeReason::MaxGrab) => FocusChangeReason::MaxGrab,
        Ok(ipc::FocusChangeReason::DaemonShutdown) => FocusChangeReason::DaemonShutdown,
        Ok(ipc::FocusChangeReason::TargetLocked) => FocusChangeReason::TargetLocked,
        Ok(ipc::FocusChangeReason::RemoteEnter) => FocusChangeReason::RemoteEnter,
        Ok(ipc::FocusChangeReason::RemoteLeave) => FocusChangeReason::RemoteLeave,
        _ => FocusChangeReason::Unspecified,
    }
}

fn map_blob_outcome(raw: i32) -> BlobOutcome {
    match ProtoBlobOutcome::try_from(raw) {
        Ok(ProtoBlobOutcome::Completed) => BlobOutcome::Completed,
        Ok(ProtoBlobOutcome::CancelledLocal) => BlobOutcome::CancelledLocal,
        Ok(ProtoBlobOutcome::CancelledByPeer) => BlobOutcome::CancelledByPeer,
        Ok(ProtoBlobOutcome::PeerOffline) => BlobOutcome::PeerOffline,
        Ok(ProtoBlobOutcome::PeerModuleAbsent) => BlobOutcome::PeerModuleAbsent,
        Ok(ProtoBlobOutcome::TimedOut) => BlobOutcome::TimedOut,
        Ok(ProtoBlobOutcome::TooLarge) => BlobOutcome::TooLarge,
        Ok(ProtoBlobOutcome::Rejected) => BlobOutcome::Rejected,
        _ => BlobOutcome::ProtocolError,
    }
}

fn sleep_interruptible(total: Duration, stop: &AtomicBool) {
    let step = Duration::from_millis(25);
    let mut rem = total;
    while !rem.is_zero() {
        if stop.load(Ordering::Acquire) {
            return;
        }
        let chunk = rem.min(step);
        thread::sleep(chunk);
        rem = rem.saturating_sub(chunk);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omniput_ipc::{IpcEndpoint, IpcServer};
    use omniput_proto::ipc_wire::ipc::{
        DaemonResponse, ErrorCode, ErrorResponse, ModuleConfigLayer as ProtoLayer,
        RegisterModuleResponse, client_message, daemon_response,
    };
    use serde::Deserialize;

    #[test]
    fn backoff_is_exponential_and_capped() {
        let p = ReconnectPolicy {
            base_delay: Duration::from_millis(50),
            max_delay: Duration::from_millis(300),
        };
        assert_eq!(p.delay_for_attempt(0), Duration::from_millis(50));
        assert_eq!(p.delay_for_attempt(1), Duration::from_millis(100));
        assert_eq!(p.delay_for_attempt(2), Duration::from_millis(200));
        assert_eq!(p.delay_for_attempt(3), Duration::from_millis(300));
        assert_eq!(p.delay_for_attempt(10), Duration::from_millis(300));
    }

    #[test]
    fn invalid_and_reserved_names_are_rejected_eagerly() {
        let dir = std::env::temp_dir().join(format!("omniput-sdk-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ep = IpcEndpoint::from_path(dir.join("unused.sock"));

        assert!(matches!(
            ModuleClient::connect(ModuleOptions::new("BadName", 1).with_endpoint(ep.clone())),
            Err(ModuleError::InvalidName(_))
        ));
        assert!(matches!(
            ModuleClient::connect(ModuleOptions::new("pointer", 1).with_endpoint(ep)),
            Err(ModuleError::ReservedName { .. })
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn debug_redacts_message_and_blob_payloads() {
        let secret = b"TOP_SECRET_CLIPBOARD_PASSWORD";
        let ev1 = ModuleEvent::MessageReceived {
            peer_name: "p1".into(),
            peer_fingerprint: "00".repeat(16),
            payload: secret.to_vec(),
        };
        let ev2 = ModuleEvent::BlobReceived {
            transfer_id: 1,
            peer_name: "p1".into(),
            peer_fingerprint: "00".repeat(16),
            data: secret.to_vec(),
        };
        assert!(!format!("{ev1:?}").contains("SECRET"));
        assert!(!format!("{ev2:?}").contains("SECRET"));
        assert!(format!("{ev1:?}").contains("payload_len: 29"));
        assert!(format!("{ev2:?}").contains("data_len: 29"));
    }

    #[derive(Debug, Deserialize, PartialEq)]
    struct SampleCfg {
        max_bytes: u64,
        prefix: String,
    }

    #[test]
    fn config_section_deserializes_with_provenance() {
        let proto = ProtoConfigSection {
            module_name: "echo".into(),
            present: true,
            merged_ctmt: "echo: (max_bytes: 1024, prefix: \"hi\")".into(),
            layers: vec![ProtoLayer {
                source: ConfigValueSource::Config as i32,
                file_path: "/tmp/config.ctmt".into(),
                ctmt: "echo: (max_bytes: 1024, prefix: \"hi\")".into(),
            }],
        };
        let parsed = parse_config_section("echo", 2, &proto);
        assert_eq!(parsed.primary_source_file(), Some("/tmp/config.ctmt"));
        let decoded: SampleCfg = parsed.deserialize().unwrap().unwrap();
        assert_eq!(
            decoded,
            SampleCfg {
                max_bytes: 1024,
                prefix: "hi".into()
            }
        );
    }

    #[test]
    fn duplicate_registration_returns_typed_error() {
        let dir = std::env::temp_dir().join(format!("omniput-sdk-dup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ep = IpcEndpoint::from_path(dir.join("dup.sock"));
        let (req_tx, req_rx) = mpsc::channel();
        let mut srv = IpcServer::bind(ep.clone(), req_tx).unwrap();

        let h = thread::spawn(move || {
            let mut active = false;
            while let Ok(req) = req_rx.recv() {
                let id = req.message.request_id;
                match req.message.kind {
                    Some(client_message::Kind::Subscribe(_)) => {
                        req.reply.send_response(DaemonResponse {
                            request_id: id,
                            result: Some(daemon_response::Result::Subscribe(Default::default())),
                        });
                    }
                    Some(client_message::Kind::RegisterModule(m)) => {
                        if active {
                            req.reply.send_response(DaemonResponse {
                                request_id: id,
                                result: Some(daemon_response::Result::Error(ErrorResponse {
                                    code: ErrorCode::ModuleAlreadyRegistered as i32,
                                    message: "already registered".into(),
                                    query: m.name,
                                    ..Default::default()
                                })),
                            });
                        } else {
                            active = true;
                            req.reply.send_response(DaemonResponse {
                                request_id: id,
                                result: Some(daemon_response::Result::RegisterModule(
                                    RegisterModuleResponse {
                                        local_name: "pc".into(),
                                        local_fingerprint: "00".repeat(16),
                                        config_generation: 1,
                                        ..Default::default()
                                    },
                                )),
                            });
                        }
                    }
                    _ => {}
                }
            }
        });

        let c1 = ModuleClient::connect(ModuleOptions::new("echo", 1).with_endpoint(ep.clone()))
            .expect("first client connects");
        let err = ModuleClient::connect(ModuleOptions::new("echo", 1).with_endpoint(ep))
            .err()
            .expect("second client rejected");
        assert!(matches!(
            err,
            ModuleError::AlreadyRegistered { ref module, .. } if module == "echo"
        ));
        drop(c1);
        srv.shutdown();
        let _ = h.join();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
