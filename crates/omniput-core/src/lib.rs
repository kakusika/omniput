//! `omniput-core`: the small core daemon owning the synchronous input
//! pipeline, peer trust/discovery/pairing, declarative configuration loading,
//! managed layout state, and hosting the local IPC server (`omniput-ipc`).
//!
//! # Architecture & Design Decisions
//!
//! - **Small core boundary:** `omniput-core` owns only the input pipeline,
//!   peer trust/session lifecycle, config/state management, and dispatching
//!   requests received over `omniput-ipc` (`omniput.ipc.v1`). GUI, tray,
//!   audio, and clipboard remain external modules talking directly to
//!   `omniput-ipc` + `omniput-proto` without depending on `omniput-core`
//!   (`tmtroot/architecture.tmt`).
//! - **Dedicated OS threads (zero async runtime):**
//!   - *Capture thread* (`omniput-core-capture`): constructs and owns the `!Send`
//!     `CaptureBackend + EdgeMonitor`, runs [`EmergencyHomeGuard`] (mouse
//!     left+right 2 s hold and configurable rapid key presses, default `Esc` x3
//!     within 600 ms) strictly before `source_chain` via
//!     [`omniput_backend::run_guarded_with_release_hint`], matches focus hotkeys
//!     via [`HotkeyDetector`], sends `FocusEnter` / `FocusLeave` over the
//!     control plane on focus transitions, forwards `ControlledEdgeHit` while
//!     remotely controlled (never starting a local capture while controlled),
//!     and calls [`omniput_net::NetNode::send_input`] using preallocated
//!     [`omniput_net::SendScratch`] buffers without per-event heap allocation
//!     or network blocking.
//!   - *Emit thread* (`omniput-core-emit`): constructs and owns the `!Send`
//!     `EmitBackend`, places the local cursor on the opposite entry edge via
//!     [`omniput_backend::EmitBackend::place_cursor`] upon `FocusEnter`, applies
//!     `target_chain`, and calls `release_all()` on peer liveness loss, peer
//!     disconnect, focus transitions, and any emit error (the MVP policy for
//!     Windows UIPI). Strictly injects input and never performs blocking OS
//!     settings or screen-layout queries.
//!   - *Environment reader thread* (`omniput-core-env`): constructs and owns the
//!     `!Send` [`omniput_backend::PointerEnvironmentReader`], reads OS pointer
//!     settings and screen outputs off the input hot path using platform change
//!     notifications (with reader-local fallback polling only where needed),
//!     and publishes [`omniput_backend::PointerEnvironment`] snapshots to the
//!     control thread via `CoreMsg`.
//!   - *Control thread* (`omniput-core-control`): multiplexes `NetEvent`
//!     (including `FocusEnterReceived`, `FocusLeaveReceived`, and
//!     `EdgeReachedReceived` routing for return-to-self vs. third-PC hand-off),
//!     `DiscoveryEvent`, capture focus/edge events, `LocalPointerEnv` snapshots
//!     (answering `status` immediately from the latest snapshot and pushing
//!     changes to connected peers), and `omniput_ipc::IncomingRequest` over a
//!     single `mpsc` channel without polling.
//!   - *IPC server* (`omniput_ipc::IpcServer`): serves length-prefixed
//!     `omniput.ipc.v1` frames over a user-only Unix domain socket (`0o700` dir,
//!     `0o600` socket) or a Windows named pipe protected by a current-user SID
//!     DACL.
//! - **Layered user config & core-managed state:**
//!   - User preferences (`config.ctmt` plus zero or more read-only
//!     `--base-config` layers) store per-PC settings (`pointer.speed`,
//!     `hotkeys`, `emergency`, `device_name`, `listen_addr`, `rule_files`).
//!     Layers are parsed into partial representations, merged (later base
//!     layers win over earlier ones, and the writable top `config.ctmt` wins
//!     over all bases), and validated once. `--save` / `reset --save` writes
//!     only the top `config.ctmt` atomically without touching base layers.
//!   - Core-managed `state.ctmt` stores group identity, group membership
//!     (with `introduced_by`, `addr_hints`, and `removed` tombstones), and N-PC
//!     screen adjacency using map-only cotomet syntax, prepended with a
//!     managed-by-omniput header and written atomically (`tmp` + `fsync` + `rename`).
//! - **Group trust & state sync:** Only `state.ctmt` (membership + layout) is
//!   synced across the group over authenticated Noise control channels using a
//!   Lamport-stamped LWW-Element-Set CRDT with tombstones and deterministic
//!   layout materialization. Pairing with any group member propagates the new
//!   member's static key and address hints group-wide, surfaces join/removal
//!   notifications via IPC events, `omniput status`, and daemon logs, and
//!   connects peers directly via Noise KK without re-pairing. `omniput remove`
//!   propagates a tombstone group-wide so every member drops and refuses the
//!   removed PC.
//!   - *Config watcher thread* (`omniput-core-config`): watches every base layer
//!     and the top `config.ctmt` containing directory off the input hot path
//!     (Linux `inotify` via `rustix`, Windows `ReadDirectoryChangesW` via
//!     `omniput-backend-windows`), debounces bursts, merges and validates all
//!     layers, and applies pointer speed factors, hotkeys, and keyboard emergency
//!     settings atomically while retaining the previous config on error.
//!   - *Rule chain limitation:* Remap chains are built from whatever parses via
//!     `omniput_config::check_str`; rule files written with cotomet call syntax
//!     cannot be deserialized until upstream `tomet` supports `Value::Call` serde
//!     mapping (`omniput-config`), and are skipped with a warning rather than
//!     worked around.

mod common;
mod config_watch;
#[cfg(feature = "network")]
pub mod daemon;
#[cfg(not(feature = "network"))]
pub mod local_daemon;
mod module;
#[cfg(feature = "network")]
pub mod net_watch;
pub mod pipeline;
mod pointer;
#[cfg(feature = "network")]
mod sync;

pub use common::{CoreError, DaemonLogger, FatalCallback, ShutdownCallback};
#[cfg(feature = "network")]
pub use daemon::{CoreDaemon, DaemonConfig, FocusTarget};
#[cfg(not(feature = "network"))]
pub use local_daemon::{CoreDaemon, DaemonConfig, FocusTarget};
pub use pipeline::{
    EmergencyConfigHandle, EmergencyHomeGuard, EmergencyTrigger, HotkeyAction, HotkeyDetector,
    HotkeyOutcome, MOUSE_EMERGENCY_HOLD,
};

/// Starts [`CoreDaemon`] with the platform-native capture, emit, and pointer
/// environment reader backends (`omniput-backend-wayland` on Linux,
/// `omniput-backend-windows` on Windows).
pub fn start_platform_daemon(config: DaemonConfig) -> Result<CoreDaemon, CoreError> {
    #[cfg(target_os = "linux")]
    {
        use omniput_backend_wayland::{
            WaylandCaptureBackend, WaylandCaptureConfig, WaylandEmitBackend,
            WaylandPointerEnvironmentReader,
        };
        CoreDaemon::start(
            config,
            || WaylandCaptureBackend::connect(WaylandCaptureConfig::default()),
            WaylandEmitBackend::connect,
            WaylandPointerEnvironmentReader::connect,
        )
    }
    #[cfg(target_os = "windows")]
    {
        use omniput_backend_windows::{
            WindowsCaptureBackend, WindowsCaptureConfig, WindowsEmitBackend,
            WindowsPointerEnvironmentReader,
        };
        let warn_logger = config.logger.clone();
        CoreDaemon::start(
            config,
            move || {
                let logger = warn_logger.clone();
                WindowsCaptureBackend::connect_with_logger(
                    WindowsCaptureConfig {
                        observe_ungrabbed_keys: true,
                        ..WindowsCaptureConfig::default()
                    },
                    Some(std::sync::Arc::new(move |msg: &str| logger.log(msg))),
                )
            },
            WindowsEmitBackend::connect,
            WindowsPointerEnvironmentReader::connect,
        )
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = config;
        Err(CoreError::Backend(
            "no platform input backend available on this OS".to_string(),
        ))
    }
}
