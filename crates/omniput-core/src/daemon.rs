//! Core daemon runtime: synchronous capture/emit threads, focus state machine,
//! mDNS/KK peer lifecycle, and local IPC request/subscription routing.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque, hash_map::RandomState};
use std::hash::BuildHasher;
use std::net::{IpAddr, SocketAddr};
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const DAEMON_SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

fn join_thread_bounded(handle: JoinHandle<()>, timeout: Duration) {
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

use omniput_backend::{
    BackendError, CannotInjectReason, CaptureBackend, ControlledState, Edge, EdgeMonitor,
    EmitAlert, EmitBackend, EnvironmentReaderWaker, ExitReason, GrabControl, GrabFocus, GrabReport,
    GrabTransition, IdleEvent, KeyRepeat, PointerEnvironment, PointerEnvironmentReader,
    PointerMeasureReport, PointerMeasureTap, ReleaseCursorHint, run_guarded_with_release_hint,
};
use omniput_config::{
    ConfigError, ConfigLayerInput, GroupInfo, HotkeyConfig, LayerKind, LayoutAdjacency, LayoutAxis,
    LayoutDirection, LayoutRelation, ManagedState, MergedUserConfig, PartialUserConfig, TrustMode,
    TrustScope, UserConfig, UserConfigProvenance, ValueOrigin, default_managed_state_path,
    default_user_config_path, load_layered_user_config, load_rules_file_optional,
    merge_user_config_layers, validate_pointer_speed_factor, write_rules_file,
};
use omniput_net::discovery::DiscoveryEvent;
use omniput_net::{
    BootTime, Clock, DisconnectKind, DiscoveredPeer, EvdevBitset, Fingerprint, MdnsDiscovery,
    NetConfig, NetEdge, NetError, NetEvent, NetFocusReturnReason, NetNode, PAIRING_WINDOW_DURATION,
    PairingFailure, PairingId, PairingReplacement, ResumeDetector, SendScratch,
    ServiceAdvertisement, TrustStore, default_trust_store_path, derive_group_id,
    enumerate_local_addr_hints, enumerate_local_unicast_ips, rank_peer_candidates,
};
use omniput_proto::ipc_wire::ipc::{
    self, AcceptPairingResponse, ConfigErrorInfo, ConfigLayerInfo, ConfigLoadState,
    ConfigReloadFailedEvent, ConfigReloadedEvent, ConfigStatusInfo, ConfigValueSource,
    DaemonResponse, DaemonStoppingEvent, DiscoveredPeerInfo, DuplicateMemberCandidate,
    DuplicateNameWarning, EffectiveConfigEntry, ErrorCode, ErrorResponse, FocusChangeReason,
    FocusChangedEvent, FocusEndpoint, FocusKind, FocusReturnReason, FocusReturnedEvent, FocusState,
    GetRemapRulesResponse, GroupMemberJoinedEvent, GroupMemberRemovedEvent, GroupNotice, IpcEvent,
    LayoutChangedEvent, ListPeersResponse, ModuleInfo, ModulePeerInfo, OkResponse,
    PairingFailedEvent, PairingRequestedEvent, PairingSucceededEvent, PeerChangedEvent, PeerStatus,
    RemapRulesChangedEvent, SetLayoutResponse, SetModuleConfigResponse, SetPointerSpeedResponse,
    SetRemapPausedResponse, SetRemapRulesResponse, StartPairingResponse, StatusResponse,
    SubscribeResponse, TargetCandidate, client_message, daemon_response, ipc_event,
};
use omniput_proto::net_wire::net::{GroupStateSync, NetPointerSettings, PointerMeasureResult};
use omniput_proto::{Event, KeyCode, KeyState};
use omniput_remap_engine::{FocusChange, PointerFactorHandle, Stage, StageChain, StageCx};
use thiserror::Error;

use crate::config_watch::ConfigWatcherHandle;
use crate::module::{ModuleRegistry, module_err_resp, unclaimed_module_names};
use crate::net_watch::{NetWatchHandle, NetworkWatcherSource};
use crate::pipeline::{
    EmergencyConfigHandle, EmergencyHomeGuard, EmergencyTrigger, HotkeyAction, HotkeyDetector,
    HotkeyOutcome, SourcePipeline, load_all_stage_chains_with_logger, proto_to_ruleset,
    ruleset_to_proto,
};
use crate::pointer::{
    MeasureWorkerParams, net_result_to_ipc_response, net_settings_to_ipc, pointer_env_to_ipc,
    pointer_env_to_net, report_to_net_result, spawn_measure_worker,
};
use crate::sync::{
    decode_hex_32, encode_hex_32, managed_state_to_proto, proto_to_managed_state, states_equivalent,
};
use omniput_ipc::{
    ClientHandle, IncomingRequest, IpcEndpoint, IpcError, IpcServer, SendEventStatus,
    default_ipc_endpoint,
};

const DEFAULT_IDLE_STEP: Duration = Duration::from_millis(25);
const DEFAULT_GRAB_STEP: Duration = Duration::from_millis(25);
const MAX_GROUP_NOTICES: usize = 32;
/// Base delay for indefinite exponential reconnect backoff (`100 ms`).
pub const RECONNECT_BASE_DELAY: Duration = Duration::from_millis(100);
/// Upper cap for indefinite exponential reconnect backoff (`20 s`, in `15-30 s`).
pub const RECONNECT_MAX_DELAY: Duration = Duration::from_secs(20);
const DEFAULT_MEASURE_SECS: u32 = 10;
const MAX_MEASURE_SECS: u32 = 300;
const MEASURE_RESULT_GRACE: Duration = Duration::from_secs(5);
const MAX_PRE_ENTER_INPUTS: usize = 64;
const MAX_PENDING_CONTROLLED_INPUTS: usize = 256;
const MAX_INJECT_KEY_CHORD_LEN: usize = 8;
const PRE_ENTER_TTL: Duration = Duration::from_millis(500);

struct PreEnterInput {
    peer: Fingerprint,
    focus_seq: u64,
    event: Event,
    received_at: BootTime,
}

/// Computes the reconnect backoff delay for `attempt` (`0`-indexed) with
/// bounded 25% jitter (`[0.75 * d, 1.0 * d]`, strictly inside `[75 ms, 20 s]`).
#[must_use]
pub fn compute_reconnect_delay(attempt: u32, jitter_unit: f64) -> Duration {
    let shift = attempt.min(8);
    let base_ms = RECONNECT_BASE_DELAY.as_millis() as u64;
    let max_ms = RECONNECT_MAX_DELAY.as_millis() as u64;
    let exp_ms = base_ms.saturating_mul(1u64 << shift).min(max_ms);
    let u = if jitter_unit.is_finite() {
        jitter_unit.clamp(0.0, 1.0)
    } else {
        0.5
    };
    let factor = 0.75 + 0.25 * u;
    let jittered_ms = ((exp_ms as f64) * factor).round() as u64;
    Duration::from_millis(jittered_ms.clamp(1, max_ms))
}

/// Focus-return detail for a failed `send_input`, naming the transport error.
fn send_failure_detail(err: Option<&str>) -> String {
    match err {
        Some(err) => format!("failed to send input to peer: {err}"),
        None => "failed to send input to peer".to_string(),
    }
}

fn sample_jitter_unit(seq: u64) -> f64 {
    let h = RandomState::new().hash_one(seq);
    (h & 0xFFFF_FFFF) as f64 / f64::from(u32::MAX)
}

#[cfg(target_os = "windows")]
#[derive(Debug)]
struct WindowsPlatformClock;

#[cfg(target_os = "windows")]
impl Clock for WindowsPlatformClock {
    fn now(&self) -> BootTime {
        // `Instant` (QPC) is not documented to advance across sleep;
        // interrupt time is.
        BootTime(omniput_backend_windows::interrupt_time())
    }

    fn awake_now(&self) -> Option<Duration> {
        Some(omniput_backend_windows::unbiased_interrupt_time())
    }
}

/// Returns the default platform [`Clock`] (`CLOCK_BOOTTIME` + `CLOCK_MONOTONIC`
/// on Linux; `QueryInterruptTime` + `QueryUnbiasedInterruptTime` on Windows).
#[must_use]
pub fn default_platform_clock() -> Arc<dyn Clock> {
    #[cfg(target_os = "windows")]
    {
        Arc::new(WindowsPlatformClock)
    }
    #[cfg(not(target_os = "windows"))]
    {
        omniput_net::system_clock()
    }
}

/// Errors returned by [`CoreDaemon`].
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("configuration error: {0}")]
    Config(#[from] omniput_config::ConfigError),
    #[error("network error: {0}")]
    Net(#[from] NetError),
    #[error("local IPC error: {0}")]
    Ipc(#[from] IpcError),
    #[error("backend initialization failed: {0}")]
    Backend(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Active focus destination on the local daemon's capture pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FocusTarget {
    Local,
    Remote {
        peer_fp: Fingerprint,
        peer_name: String,
    },
}

/// Thread-safe diagnostic logger used by [`CoreDaemon`] off the input hot path.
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

/// Configuration used to start [`CoreDaemon`].
#[derive(Clone)]
pub struct DaemonConfig {
    pub device_name: String,
    pub name_overridden: bool,
    pub listen_overridden: bool,
    pub net: NetConfig,
    pub user_config: UserConfig,
    pub user_config_provenance: UserConfigProvenance,
    pub base_config_paths: Vec<PathBuf>,
    pub config_path: Option<PathBuf>,
    pub state_path: PathBuf,
    pub trust_path: PathBuf,
    pub ipc_endpoint: IpcEndpoint,
    pub enable_mdns: bool,
    /// Optional test safety limit: automatically releases any active grab after
    /// this duration (`--max-grab <seconds>`).
    pub max_grab: Option<Duration>,
    pub idle_dispatch_step: Duration,
    pub grab_dispatch_step: Duration,
    pub logger: DaemonLogger,
    /// Monotonic suspend-inclusive clock used for liveness, reconnect, and
    /// `--max-grab` timing (injectable for tests).
    pub clock: Arc<dyn Clock>,
    /// Source of OS network interface and unicast IP change notifications.
    pub network_watcher: NetworkWatcherSource,
    /// Optional callback invoked when any worker thread fails fatally or panics
    /// so the process entrypoint can wake `ShutdownWaiter` and exit non-zero.
    pub on_fatal: Option<FatalCallback>,
    /// Optional callback invoked when the backend requests an orderly daemon
    /// shutdown (e.g. Windows `WM_ENDSESSION` during sign-out/shutdown).
    pub on_shutdown: Option<ShutdownCallback>,
}

/// Callback invoked once when a daemon worker terminates with a fatal error or panic.
pub type FatalCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// Callback invoked when the daemon initiates an orderly shutdown cleanly.
pub type ShutdownCallback = Arc<dyn Fn() + Send + Sync>;

impl std::fmt::Debug for DaemonConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonConfig")
            .field("device_name", &self.device_name)
            .field("ipc_endpoint", &self.ipc_endpoint)
            .field("enable_mdns", &self.enable_mdns)
            .field("max_grab", &self.max_grab)
            .field("clock", &self.clock)
            .field("network_watcher", &self.network_watcher)
            .field("has_on_fatal", &self.on_fatal.is_some())
            .field("has_on_shutdown", &self.on_shutdown.is_some())
            .finish_non_exhaustive()
    }
}

impl DaemonConfig {
    /// Loads zero or more required `--base-config` layers followed by the
    /// optional writable top `config.ctmt`, merges and validates them, and
    /// resolves paths for `state.ctmt`, `trust.ctmt`, and the local IPC
    /// endpoint.
    pub fn load(
        base_config_paths: Vec<PathBuf>,
        config_path: Option<PathBuf>,
        state_path: Option<PathBuf>,
        trust_path: Option<PathBuf>,
        ipc_endpoint: Option<IpcEndpoint>,
        name_override: Option<String>,
        listen_override: Option<SocketAddr>,
    ) -> Result<Self, CoreError> {
        let resolved_base_paths: Vec<PathBuf> = base_config_paths
            .into_iter()
            .map(normalize_config_path)
            .collect();
        let resolved_config_path = match config_path {
            Some(p) => Some(normalize_config_path(p)),
            None => default_user_config_path().ok().map(normalize_config_path),
        };
        let merged =
            load_layered_user_config(&resolved_base_paths, resolved_config_path.as_deref())?;
        let user_config = merged.config;
        let user_config_provenance = merged.provenance;

        let name_overridden = name_override
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        let device_name = name_override
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| user_config.effective_device_name());
        let listen_overridden = listen_override.is_some();
        let mut net = NetConfig::new(device_name.clone());
        if let Some(addr) = listen_override {
            net.listen_addr = addr;
        } else if let Some(addr) = user_config.parsed_listen_addr()? {
            net.listen_addr = addr;
        }

        let state_path = match state_path {
            Some(p) => p,
            None => default_managed_state_path()?,
        };
        let trust_path = match trust_path {
            Some(p) => p,
            None => default_trust_store_path()?,
        };
        let ipc_endpoint = match ipc_endpoint {
            Some(ep) => ep,
            None => default_ipc_endpoint()?,
        };

        Ok(Self {
            device_name,
            name_overridden,
            listen_overridden,
            net,
            user_config,
            user_config_provenance,
            base_config_paths: resolved_base_paths,
            config_path: resolved_config_path,
            state_path,
            trust_path,
            ipc_endpoint,
            enable_mdns: true,
            max_grab: None,
            idle_dispatch_step: DEFAULT_IDLE_STEP,
            grab_dispatch_step: DEFAULT_GRAB_STEP,
            logger: DaemonLogger::default(),
            clock: default_platform_clock(),
            network_watcher: NetworkWatcherSource::Platform,
            on_fatal: None,
            on_shutdown: None,
        })
    }
}

const ALL_OUTER_EDGES: [Edge; 4] = [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom];

#[derive(Debug, Clone)]
pub(crate) struct FocusReturnInfo {
    pub reason: FocusReturnReason,
    pub detail: String,
    pub centered_cursor: bool,
}

pub(crate) enum CoreMsg {
    Net(NetEvent),
    Discovery(DiscoveryEvent),
    Ipc(IncomingRequest),
    CaptureFocusChanged {
        focus: FocusTarget,
        seq: u64,
        return_info: Option<FocusReturnInfo>,
        reason: FocusChangeReason,
        detail: String,
    },
    CaptureControlledReady {
        seq: u64,
    },
    ControlledEdgeHit {
        edge: Edge,
        position: f64,
    },
    ControlledCannotInject {
        reason: CannotInjectReason,
        detail: String,
    },
    GrabReport(Box<GrabReport>),
    LocalPointerEnv(PointerEnvironment),
    ConfigWatched {
        changed_path: Option<PathBuf>,
        write_seq: u64,
        result: Box<Result<MergedUserConfig, ConfigError>>,
    },
    RulesWatched {
        changed_path: Option<PathBuf>,
        write_seq: u64,
    },
    PointerMeasureCompleted {
        controller_fp: Fingerprint,
        session_id: u64,
        report: PointerMeasureReport,
        settings: omniput_backend::OsPointerSettings,
    },
    PowerSuspend,
    PowerResume,
    NetworkInterfacesChanged,
    EndSession,
    WorkerFatal {
        worker: &'static str,
        detail: String,
    },
    Tick,
    IpcDisconnected(u64),
    Shutdown,
}

/// Renders a [`GrabReport`] as one log line: how long the grab lasted, how
/// many buttons and motions it received, and every focus and lock change.
fn format_grab_report(report: &GrabReport) -> String {
    use std::fmt::Write as _;

    fn focus_name(focus: GrabFocus) -> &'static str {
        match focus {
            GrabFocus::GrabSurface => "grab-surface",
            GrabFocus::EdgeStrip => "edge-strip",
            GrabFocus::Elsewhere => "elsewhere",
        }
    }

    let mut line = format!(
        "omniput-core: grab report: {}ms, buttons {} ({} off grab focus), relative motions {}",
        report.duration.as_millis(),
        report.buttons,
        report.buttons_off_grab_focus,
        report.relative_motions,
    );
    let mut separator = "; ";
    for (at, transition) in report.transitions() {
        let _ = write!(line, "{separator}+{}ms ", at.as_millis());
        let _ = match transition {
            GrabTransition::PointerFocus(focus) => write!(line, "pointer={}", focus_name(*focus)),
            GrabTransition::KeyboardFocus(focus) => {
                write!(line, "keyboard={}", focus_name(*focus))
            }
            GrabTransition::PointerLock { active } => {
                write!(line, "lock={}", if *active { "on" } else { "off" })
            }
        };
        separator = ", ";
    }
    if report.dropped_transitions > 0 {
        let _ = write!(line, " (+{} more)", report.dropped_transitions);
    }
    line
}

#[derive(Debug, Clone, Copy)]
enum PendingControlledPlace {
    Edge { edge: Edge, position: f64 },
    Center,
}

pub(crate) enum EmitCmd {
    SetControlled(bool),
    PlaceCursor { edge: Edge, position: f64 },
    CenterCursor,
    Input(Event),
    LocalInject(Event),
    ReleaseAll,
    UpdateTargetChain(StageChain),
    SetRemapPaused(bool),
    StartPointerMeasure(mpsc::Sender<()>),
    StopPointerMeasure(mpsc::Sender<()>),
    Shutdown,
}

pub(crate) struct SourceChainUpdate {
    pub source_rules: StageChain,
    pub source_per_target: HashMap<String, StageChain>,
    pub local_chain: StageChain,
    pub local_remap_keys: EvdevBitset,
}

#[derive(Clone)]
struct CaptureRoutes {
    local_name: String,
    layout: ManagedState,
    connected_by_name: HashMap<String, Fingerprint>,
    ambiguous_names: HashSet<String>,
    connected_fps: HashSet<Fingerprint>,
}

impl CaptureRoutes {
    fn monitored_edges(&self) -> Vec<Edge> {
        self.layout
            .monitored_directions(&self.local_name)
            .into_iter()
            .map(dir_to_edge)
            .collect()
    }

    fn connected_neighbor_on(&self, pc: &str, dir: LayoutDirection) -> Option<FocusTarget> {
        let neighbor = self.layout.neighbor_on(pc, dir)?;
        if neighbor == self.local_name {
            if self.ambiguous_names.contains(neighbor) {
                return None;
            }
            return Some(FocusTarget::Local);
        }
        if self.ambiguous_names.contains(neighbor) {
            return None;
        }
        let &fp = self.connected_by_name.get(neighbor)?;
        Some(FocusTarget::Remote {
            peer_fp: fp,
            peer_name: neighbor.to_string(),
        })
    }
}

struct CaptureSharedState {
    desired_focus: FocusTarget,
    desired_seq: u64,
    desired_reason: FocusChangeReason,
    desired_detail: String,
    entry_hint: Option<(Edge, f64)>,
    release_hint: Option<ReleaseCursorHint>,
    return_info: Option<(u64, FocusReturnInfo)>,
    controlled_seq: u64,
    controlled_entry_edge: Option<Edge>,
    routes: CaptureRoutes,
    pending_client_ack: Option<(u64, u64, ClientHandle)>,
    active_grab_fp: Option<Fingerprint>,
    peer_factors: HashMap<Fingerprint, f64>,
    config_gen: u64,
    hotkeys: HotkeyConfig,
}

impl CaptureSharedState {
    fn sync_active_factor(&self, active_factor: &PointerFactorHandle) {
        let factor = self
            .active_grab_fp
            .and_then(|fp| self.peer_factors.get(&fp).copied())
            .unwrap_or(1.0);
        active_factor.set(factor);
    }

    /// Acknowledge the pending IPC focus caller if it matches `seq`, leaving
    /// any newer caller untouched for a later sequence transition.
    fn ack_client_if_seq(&mut self, seq: u64, make_resp: impl FnOnce(u64) -> DaemonResponse) {
        if let Some((ack_seq, req_id, client)) = self.pending_client_ack.take() {
            if ack_seq == seq {
                client.send_response(make_resp(req_id));
            } else {
                self.pending_client_ack = Some((ack_seq, req_id, client));
            }
        }
    }
}

struct SharedCaptureCtrl {
    shutdown: AtomicBool,
    dirty: AtomicBool,
    controlled: AtomicBool,
    clear_held_requested: AtomicBool,
    remap_paused: AtomicBool,
    chains_dirty: AtomicBool,
    active_factor: PointerFactorHandle,
    emergency_handle: EmergencyConfigHandle,
    state: Mutex<CaptureSharedState>,
}

struct FatalState {
    error: Mutex<Option<String>>,
    triggered: AtomicBool,
    on_fatal: Option<FatalCallback>,
    capture_ctrl: Arc<SharedCaptureCtrl>,
    env_shutdown: Arc<AtomicBool>,
    env_waker: Mutex<Option<Arc<dyn EnvironmentReaderWaker>>>,
    core_tx: mpsc::Sender<CoreMsg>,
    logger: DaemonLogger,
}

impl FatalState {
    fn trigger(&self, worker: &str, detail: &str) {
        let msg = format!("{worker} failed: {detail}");
        {
            let mut err_slot = self.error.lock().unwrap_or_else(PoisonError::into_inner);
            if err_slot.is_none() {
                *err_slot = Some(msg.clone());
            }
        }
        if !self.triggered.swap(true, Ordering::AcqRel) {
            self.logger.log(&format!("omniput-core: fatal: {msg}"));
            self.logger.flush();
            self.capture_ctrl.shutdown.store(true, Ordering::Release);
            self.env_shutdown.store(true, Ordering::Release);
            if let Ok(g) = self.env_waker.lock()
                && let Some(w) = g.as_ref()
            {
                w.wake();
            }
            let _ = self.core_tx.send(CoreMsg::Shutdown);
            if let Some(cb) = &self.on_fatal {
                cb(&msg);
            }
        }
    }
}

struct WorkerGuard {
    worker: &'static str,
    fatal: Arc<FatalState>,
    disarmed: bool,
}

impl WorkerGuard {
    fn new(worker: &'static str, fatal: Arc<FatalState>) -> Self {
        Self {
            worker,
            fatal,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        if !self.disarmed && !self.fatal.capture_ctrl.shutdown.load(Ordering::Acquire) {
            let detail = if thread::panicking() {
                "worker thread panicked"
            } else {
                "worker thread exited unexpectedly"
            };
            self.fatal.trigger(self.worker, detail);
        }
    }
}

/// Running omniput core daemon owning the input pipeline, peer networking,
/// managed state, and local IPC server.
pub struct CoreDaemon {
    local_addr: SocketAddr,
    local_fingerprint: Fingerprint,
    ipc_endpoint: IpcEndpoint,
    clock: Arc<dyn Clock>,
    core_tx: mpsc::Sender<CoreMsg>,
    capture_ctrl: Arc<SharedCaptureCtrl>,
    env_shutdown: Arc<AtomicBool>,
    env_waker: Option<Arc<dyn EnvironmentReaderWaker>>,
    fatal: Arc<FatalState>,
    config_watcher: Option<ConfigWatcherHandle>,
    net_watcher: Option<NetWatchHandle>,
    net_node: Option<Arc<NetNode>>,
    mdns: Option<Arc<MdnsHandle>>,
    ipc_server: Option<IpcServer>,
    capture_thread: Option<JoinHandle<()>>,
    emit_thread: Option<JoinHandle<()>>,
    env_thread: Option<JoinHandle<()>>,
    control_thread: Option<JoinHandle<()>>,
    bridge_threads: Vec<JoinHandle<()>>,
    stopped: bool,
}

struct MdnsHandle {
    daemon: Mutex<Option<MdnsDiscovery>>,
    fullname: Mutex<String>,
    browse_tx: mpsc::Sender<DiscoveryEvent>,
}

impl MdnsHandle {
    fn refresh(&self, device_name: &str, port: u16, local_fp: Fingerprint, ips: Vec<IpAddr>) {
        let daemon_guard = self.daemon.lock().unwrap();
        let Some(daemon) = daemon_guard.as_ref() else {
            return;
        };
        let old_fullname = self.fullname.lock().unwrap().clone();
        if !old_fullname.is_empty() {
            let _ = daemon.unadvertise(&old_fullname);
        }
        if let Ok(adv) = ServiceAdvertisement::new(device_name.to_string(), port, local_fp, ips)
            && let Ok(new_fullname) = daemon.advertise(&adv)
        {
            *self.fullname.lock().unwrap() = new_fullname;
        }
        let _ = daemon.refresh_browse(self.browse_tx.clone());
    }

    fn shutdown(&self) {
        if let Some(daemon) = self.daemon.lock().unwrap().take() {
            let fullname = self.fullname.lock().unwrap().clone();
            if !fullname.is_empty() {
                let _ = daemon.unadvertise(&fullname);
            }
            let _ = daemon.shutdown();
        }
    }
}

impl CoreDaemon {
    /// Starts the daemon using factory closures so `!Send` platform capture,
    /// emit, and pointer-environment reader backends are constructed directly on
    /// their dedicated OS threads.
    pub fn start<C, E, R, CF, EF, RF>(
        config: DaemonConfig,
        make_capture: CF,
        make_emit: EF,
        make_env_reader: RF,
    ) -> Result<Self, CoreError>
    where
        C: CaptureBackend + EdgeMonitor + 'static,
        E: EmitBackend + 'static,
        R: PointerEnvironmentReader + 'static,
        CF: FnOnce() -> Result<C, <C as CaptureBackend>::Error> + Send + 'static,
        EF: FnOnce() -> Result<E, <E as EmitBackend>::Error> + Send + 'static,
        RF: FnOnce() -> Result<R, <R as PointerEnvironmentReader>::Error> + Send + 'static,
    {
        let mut trust = TrustStore::load_or_create(config.trust_path.clone(), &config.device_name)?;
        let mut managed_state = ManagedState::load_or_default(&config.state_path)?;
        reconcile_trust_and_state_on_startup(&mut trust, &mut managed_state)?;
        if !config.state_path.exists() {
            managed_state.save_atomic(&config.state_path)?;
        }

        let clock = Arc::clone(&config.clock);
        let socket_setup = |_sock: &std::net::UdpSocket| -> std::io::Result<()> {
            #[cfg(target_os = "windows")]
            {
                omniput_backend_windows::disable_udp_connreset(_sock)
                    .map_err(|err| std::io::Error::other(err.to_string()))?;
            }
            Ok(())
        };
        let (net_node_raw, net_rx) = NetNode::bind_with_clock_and_setup(
            config.net.clone(),
            trust,
            Arc::clone(&clock),
            socket_setup,
        )?;
        let local_addr = net_node_raw.local_addr();
        let local_fingerprint = net_node_raw.local_fingerprint();
        let net_node = Arc::new(net_node_raw);

        let logger = config.logger.clone();

        for w in collect_duplicate_warnings_from_peers(
            &config.device_name,
            local_fingerprint,
            local_addr,
            &net_node.trusted_peers(),
            &net_node,
        ) {
            log_duplicate_warning(&logger, &w);
        }

        let own_ips = enumerate_local_unicast_ips(local_addr.ip());
        let own_hints: Vec<String> = enumerate_local_addr_hints(local_addr)
            .into_iter()
            .map(|a| a.to_string())
            .collect();
        if !own_hints.is_empty() {
            let local_fp_hex = local_fingerprint.to_hex();
            if managed_state.update_member_addr_hints(&local_fp_hex, own_hints, &local_fp_hex) {
                managed_state.save_atomic(&config.state_path)?;
            }
        }

        let normalized_base_paths: Vec<PathBuf> = config
            .base_config_paths
            .iter()
            .cloned()
            .map(normalize_config_path)
            .collect();
        let base_files_exist: Vec<bool> =
            normalized_base_paths.iter().map(|p| p.exists()).collect();
        let normalized_config_path = config.config_path.clone().map(normalize_config_path);
        let config_file_exists = normalized_config_path.as_ref().is_some_and(|p| p.exists());

        let active_factor = PointerFactorHandle::new(1.0);
        let emergency_handle = EmergencyConfigHandle::new(&config.user_config.emergency);

        let built_chains = load_all_stage_chains_with_logger(
            &config.device_name,
            &config.user_config,
            normalized_config_path.as_deref(),
            &logger,
        );
        let source_pipeline = SourcePipeline::new(
            active_factor.clone(),
            built_chains.source_rules,
            built_chains.source_per_target,
        );
        let target_chain = built_chains.target_chain;
        let local_chain = built_chains.local_chain;
        let local_remap_keys = built_chains.local_remap_keys;

        let (core_tx, core_rx) = mpsc::channel::<CoreMsg>();
        let (source_chain_tx, source_chain_rx) = mpsc::channel::<SourceChainUpdate>();
        let (ipc_tx, ipc_rx) = mpsc::channel::<IncomingRequest>();
        let (ipc_disc_tx, ipc_disc_rx) = mpsc::channel::<u64>();
        let ipc_server = IpcServer::bind_with_disconnect(
            config.ipc_endpoint.clone(),
            ipc_tx,
            Some(ipc_disc_tx),
        )?;
        let ipc_endpoint = ipc_server.endpoint().clone();
        let config_write_seq = Arc::new(AtomicU64::new(0));
        let rules_write_seq = Arc::new(AtomicU64::new(0));
        let config_watcher = if normalized_base_paths.is_empty() && normalized_config_path.is_none()
        {
            None
        } else {
            Some(ConfigWatcherHandle::spawn(
                normalized_base_paths.clone(),
                normalized_config_path.clone(),
                core_tx.clone(),
                Arc::clone(&config_write_seq),
                logger.clone(),
            )?)
        };
        let watched_rule_files = config
            .user_config
            .effective_rule_files(normalized_config_path.as_deref());
        let rules_watcher = if watched_rule_files.is_empty() {
            None
        } else {
            match ConfigWatcherHandle::spawn_rules(
                watched_rule_files.clone(),
                core_tx.clone(),
                Arc::clone(&rules_write_seq),
                logger.clone(),
            ) {
                Ok(w) => Some(w),
                Err(err) => {
                    logger.log(&format!(
                        "omniput-core: could not start rules file watcher: {err}"
                    ));
                    None
                }
            }
        };

        // Start mDNS advertisement & browse if enabled.
        let mut mdns_handle: Option<Arc<MdnsHandle>> = None;
        let mut mdns_rx = None;
        if config.enable_mdns {
            match MdnsDiscovery::new() {
                Ok(daemon) => {
                    let (browse_tx, browse_rx) = mpsc::channel();
                    match ServiceAdvertisement::new(
                        config.device_name.clone(),
                        local_addr.port(),
                        local_fingerprint,
                        own_ips,
                    )
                    .map(|adv| (adv, daemon.refresh_browse(browse_tx.clone())))
                    {
                        Ok((adv, Ok(()))) => match daemon.advertise(&adv) {
                            Ok(fullname) => {
                                mdns_handle = Some(Arc::new(MdnsHandle {
                                    daemon: Mutex::new(Some(daemon)),
                                    fullname: Mutex::new(fullname),
                                    browse_tx,
                                }));
                                mdns_rx = Some(browse_rx);
                            }
                            Err(err) => {
                                let _ = daemon.shutdown();
                                logger
                                    .log(&format!("omniput-core: mDNS advertise disabled: {err}"));
                            }
                        },
                        Ok((_, Err(err))) => {
                            let _ = daemon.shutdown();
                            logger.log(&format!("omniput-core: mDNS browse disabled: {err}"));
                        }
                        Err(err) => {
                            let _ = daemon.shutdown();
                            logger.log(&format!("omniput-core: mDNS init disabled: {err}"));
                        }
                    }
                }
                Err(err) => {
                    logger.log(&format!("omniput-core: mDNS daemon unavailable: {err}"));
                }
            }
        }
        let net_watcher =
            NetWatchHandle::spawn(&config.network_watcher, core_tx.clone(), logger.clone());

        let measure_tap = Arc::new(PointerMeasureTap::new());

        let initial_routes = CaptureRoutes {
            local_name: config.device_name.clone(),
            layout: managed_state.clone(),
            connected_by_name: HashMap::new(),
            ambiguous_names: HashSet::new(),
            connected_fps: HashSet::new(),
        };
        let initial_peer_factors: HashMap<Fingerprint, f64> = net_node
            .trusted_peers()
            .into_iter()
            .map(|p| {
                (
                    p.fingerprint,
                    config.user_config.pointer.effective_speed_for(&p.name),
                )
            })
            .collect();
        let capture_ctrl = Arc::new(SharedCaptureCtrl {
            shutdown: AtomicBool::new(false),
            dirty: AtomicBool::new(true),
            controlled: AtomicBool::new(false),
            clear_held_requested: AtomicBool::new(false),
            remap_paused: AtomicBool::new(false),
            chains_dirty: AtomicBool::new(false),
            active_factor,
            emergency_handle,
            state: Mutex::new(CaptureSharedState {
                desired_focus: FocusTarget::Local,
                desired_seq: 0,
                desired_reason: FocusChangeReason::Unspecified,
                desired_detail: String::new(),
                entry_hint: None,
                release_hint: None,
                return_info: None,
                controlled_seq: 0,
                controlled_entry_edge: None,
                routes: initial_routes,
                pending_client_ack: None,
                active_grab_fp: None,
                peer_factors: initial_peer_factors,
                config_gen: 0,
                hotkeys: config.user_config.hotkeys.clone(),
            }),
        });
        let env_shutdown = Arc::new(AtomicBool::new(false));
        let fatal = Arc::new(FatalState {
            error: Mutex::new(None),
            triggered: AtomicBool::new(false),
            on_fatal: config.on_fatal.clone(),
            capture_ctrl: Arc::clone(&capture_ctrl),
            env_shutdown: Arc::clone(&env_shutdown),
            env_waker: Mutex::new(None),
            core_tx: core_tx.clone(),
            logger: logger.clone(),
        });

        // Start dedicated Emit thread.
        let (emit_tx, emit_rx) = mpsc::channel::<EmitCmd>();
        let (emit_ready_tx, emit_ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let emit_tap = Arc::clone(&measure_tap);
        let emit_core_tx = core_tx.clone();
        let emit_fatal = Arc::clone(&fatal);
        let emit_shutdown = Arc::clone(&capture_ctrl);
        let emit_thread = thread::Builder::new()
            .name("omniput-core-emit".to_string())
            .spawn(move || {
                run_emit_thread(
                    make_emit,
                    target_chain,
                    emit_rx,
                    emit_tap,
                    emit_core_tx,
                    emit_ready_tx,
                    emit_shutdown,
                    emit_fatal,
                );
            })?;

        match emit_ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                capture_ctrl.shutdown.store(true, Ordering::Release);
                let _ = emit_thread.join();
                return Err(CoreError::Backend(err));
            }
            Err(_) => {
                capture_ctrl.shutdown.store(true, Ordering::Release);
                let _ = emit_thread.join();
                return Err(CoreError::Backend(
                    "emit thread exited during startup".into(),
                ));
            }
        }

        // Start dedicated Capture thread.
        let (cap_ready_tx, cap_ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let cap_ctrl_clone = Arc::clone(&capture_ctrl);
        let cap_net = Arc::clone(&net_node);
        let cap_core_tx = core_tx.clone();
        let cap_emit_tx = emit_tx.clone();
        let cap_clock = Arc::clone(&clock);
        let cap_fatal = Arc::clone(&fatal);
        let hotkey_cfg = config.user_config.hotkeys.clone();
        let max_grab = config.max_grab;
        let idle_step = config.idle_dispatch_step;
        let grab_step = config.grab_dispatch_step;
        let cap_tap = Arc::clone(&measure_tap);
        let capture_thread = thread::Builder::new()
            .name("omniput-core-capture".to_string())
            .spawn(move || {
                run_capture_thread(
                    make_capture,
                    source_pipeline,
                    local_chain,
                    local_remap_keys,
                    source_chain_rx,
                    HotkeyDetector::from_config(&hotkey_cfg),
                    cap_ctrl_clone,
                    cap_net,
                    cap_core_tx,
                    cap_emit_tx,
                    cap_tap,
                    cap_clock,
                    max_grab,
                    idle_step,
                    grab_step,
                    cap_ready_tx,
                    cap_fatal,
                );
            })?;

        match cap_ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                capture_ctrl.shutdown.store(true, Ordering::Release);
                let _ = emit_tx.send(EmitCmd::Shutdown);
                let _ = capture_thread.join();
                let _ = emit_thread.join();
                return Err(CoreError::Backend(err));
            }
            Err(_) => {
                capture_ctrl.shutdown.store(true, Ordering::Release);
                let _ = emit_tx.send(EmitCmd::Shutdown);
                let _ = capture_thread.join();
                let _ = emit_thread.join();
                return Err(CoreError::Backend(
                    "capture thread exited during startup".into(),
                ));
            }
        }

        // Start dedicated Pointer Environment Reader thread.
        let (env_ready_tx, env_ready_rx) =
            mpsc::sync_channel::<Result<Arc<dyn EnvironmentReaderWaker>, String>>(1);
        let env_shutdown_c = Arc::clone(&env_shutdown);
        let env_core_tx = core_tx.clone();
        let env_fatal = Arc::clone(&fatal);
        let env_thread = thread::Builder::new()
            .name("omniput-core-env".to_string())
            .spawn(move || {
                run_env_thread(
                    make_env_reader,
                    env_shutdown_c,
                    env_core_tx,
                    env_ready_tx,
                    idle_step,
                    env_fatal,
                );
            })?;

        let env_waker = match env_ready_rx.recv() {
            Ok(Ok(waker)) => {
                *fatal.env_waker.lock().unwrap() = Some(Arc::clone(&waker));
                waker
            }
            Ok(Err(err)) => {
                env_shutdown.store(true, Ordering::Release);
                capture_ctrl.shutdown.store(true, Ordering::Release);
                let _ = emit_tx.send(EmitCmd::Shutdown);
                let _ = env_thread.join();
                let _ = capture_thread.join();
                let _ = emit_thread.join();
                return Err(CoreError::Backend(err));
            }
            Err(_) => {
                env_shutdown.store(true, Ordering::Release);
                capture_ctrl.shutdown.store(true, Ordering::Release);
                let _ = emit_tx.send(EmitCmd::Shutdown);
                let _ = env_thread.join();
                let _ = capture_thread.join();
                let _ = emit_thread.join();
                return Err(CoreError::Backend(
                    "environment reader thread exited during startup".into(),
                ));
            }
        };

        // Spawn small forwarder threads for NetNode, mDNS, and IPC into core_tx.
        let mut bridge_threads = Vec::new();
        {
            let tx = core_tx.clone();
            let b_fatal = Arc::clone(&fatal);
            let b_shutdown = Arc::clone(&capture_ctrl);
            bridge_threads.push(
                thread::Builder::new()
                    .name("omniput-bridge-net".to_string())
                    .spawn(move || {
                        let mut guard =
                            WorkerGuard::new("omniput-bridge-net", Arc::clone(&b_fatal));
                        while let Ok(ev) = net_rx.recv() {
                            if let NetEvent::FatalError { worker, detail } = ev {
                                guard.disarm();
                                b_fatal.trigger(worker, &detail);
                                return;
                            }
                            if tx.send(CoreMsg::Net(ev)).is_err() {
                                break;
                            }
                        }
                        if !b_shutdown.shutdown.load(Ordering::Acquire) {
                            guard.disarm();
                            b_fatal.trigger(
                                "omniput-bridge-net",
                                "network event channel closed unexpectedly",
                            );
                            return;
                        }
                        guard.disarm();
                    })?,
            );
        }
        {
            let tx = core_tx.clone();
            let b_fatal = Arc::clone(&fatal);
            let b_shutdown = Arc::clone(&capture_ctrl);
            bridge_threads.push(
                thread::Builder::new()
                    .name("omniput-bridge-ipc".to_string())
                    .spawn(move || {
                        let mut guard =
                            WorkerGuard::new("omniput-bridge-ipc", Arc::clone(&b_fatal));
                        while let Ok(req) = ipc_rx.recv() {
                            if tx.send(CoreMsg::Ipc(req)).is_err() {
                                break;
                            }
                        }
                        if !b_shutdown.shutdown.load(Ordering::Acquire) {
                            guard.disarm();
                            b_fatal.trigger(
                                "omniput-bridge-ipc",
                                "IPC request channel closed unexpectedly",
                            );
                            return;
                        }
                        guard.disarm();
                    })?,
            );
        }
        {
            let tx = core_tx.clone();
            bridge_threads.push(
                thread::Builder::new()
                    .name("omniput-bridge-ipc-disc".to_string())
                    .spawn(move || {
                        while let Ok(cid) = ipc_disc_rx.recv() {
                            if tx.send(CoreMsg::IpcDisconnected(cid)).is_err() {
                                break;
                            }
                        }
                    })?,
            );
        }
        if let Some(rx) = mdns_rx {
            let tx = core_tx.clone();
            let b_fatal = Arc::clone(&fatal);
            bridge_threads.push(
                thread::Builder::new()
                    .name("omniput-bridge-mdns".to_string())
                    .spawn(move || {
                        let mut guard = WorkerGuard::new("omniput-bridge-mdns", b_fatal);
                        while let Ok(ev) = rx.recv() {
                            if tx.send(CoreMsg::Discovery(ev)).is_err() {
                                break;
                            }
                        }
                        guard.disarm();
                    })?,
            );
        }

        // Initiate Noise KK connections to every eligible trusted peer (scheduling
        // indefinite capped backoff for all disconnected members).
        let now_boot = clock.now();
        let mut initial_reconnects = HashMap::new();
        for (idx, peer) in net_node.trusted_peers().into_iter().enumerate() {
            if peer.fingerprint == local_fingerprint {
                continue;
            }
            let fp_hex = peer.fingerprint.to_hex();
            if managed_state.member(&fp_hex).is_some_and(|m| m.removed) {
                continue;
            }
            let hints: Vec<SocketAddr> = managed_state
                .member(&fp_hex)
                .map(|m| {
                    m.addr_hints
                        .iter()
                        .filter_map(|s| s.parse::<SocketAddr>().ok())
                        .collect()
                })
                .unwrap_or_default();
            let candidates = rank_peer_candidates(peer.last_addr, &[], &hints);
            if !candidates.is_empty() {
                let _ = net_node.connect_peer_candidates(&peer.fingerprint, &candidates);
            }
            let delay = compute_reconnect_delay(0, sample_jitter_unit(idx as u64));
            initial_reconnects.insert(
                peer.fingerprint,
                ReconnectBackoff {
                    next_at: now_boot + delay,
                    attempts: 0,
                },
            );
        }

        // Start Control thread.
        let ctrl_net = Arc::clone(&net_node);
        let ctrl_cap = Arc::clone(&capture_ctrl);
        let ctrl_state_path = config.state_path.clone();
        let ctrl_device_name = config.device_name.clone();
        let ctrl_tap = Arc::clone(&measure_tap);
        let ctrl_core_tx = core_tx.clone();
        let ctrl_clock = Arc::clone(&clock);
        let ctrl_fatal = Arc::clone(&fatal);
        let ctrl_mdns = mdns_handle.clone();
        let ctrl_on_shutdown = config.on_shutdown.clone();
        let ctrl_user_config = config.user_config.clone();
        let ctrl_provenance = config.user_config_provenance.clone();
        let ctrl_name_overridden = config.name_overridden;
        let ctrl_listen_overridden = config.listen_overridden;
        let control_thread = thread::Builder::new()
            .name("omniput-core-control".to_string())
            .spawn(move || {
                let mut guard = WorkerGuard::new("omniput-core-control", Arc::clone(&ctrl_fatal));
                let resume_detector = ResumeDetector::new(ctrl_clock.as_ref());
                let mut ctl = ControlLoop {
                    local_name: ctrl_device_name,
                    name_overridden: ctrl_name_overridden,
                    local_addr,
                    listen_overridden: ctrl_listen_overridden,
                    local_fingerprint,
                    clock: ctrl_clock,
                    resume_detector,
                    last_resume_clock: None,
                    fatal: ctrl_fatal,
                    state_path: ctrl_state_path,
                    managed_state,
                    base_config_paths: normalized_base_paths,
                    base_files_exist,
                    config_path: normalized_config_path,
                    startup_user_config: ctrl_user_config.clone(),
                    active_user_config: ctrl_user_config,
                    active_provenance: ctrl_provenance,
                    config_file_exists,
                    config_error: None,
                    config_write_seq,
                    rules_write_seq,
                    rules_watcher,
                    watched_rule_files,
                    remap_paused: false,
                    source_chain_tx,
                    restart_required: Vec::new(),
                    runtime_speed_overrides: HashMap::new(),
                    net_node: ctrl_net,
                    mdns: ctrl_mdns,
                    on_shutdown: ctrl_on_shutdown,
                    capture_ctrl: ctrl_cap,
                    emit_tx,
                    core_tx: ctrl_core_tx,
                    core_rx,
                    measure_tap: ctrl_tap,
                    discovered: HashMap::new(),
                    peer_working_addrs: HashMap::new(),
                    peer_rtts_ms: HashMap::new(),
                    local_env: PointerEnvironment::default(),
                    has_local_env: false,
                    peer_pointer_settings: HashMap::new(),
                    next_measure_session_id: 0,
                    pending_measure: None,
                    active_local_measure: None,
                    pairing_window_deadline: None,
                    current_focus: FocusTarget::Local,
                    focus_seq: 0,
                    active_remote_sender: None,
                    controlled_by: None,
                    controlled_seq: 0,
                    controlled_focus_seq: 0,
                    last_ended_focus_seq: HashMap::new(),
                    pre_enter_inputs: VecDeque::new(),
                    pending_controlled_place: None,
                    pending_controlled_inputs: Vec::new(),
                    subscribers: Vec::new(),
                    module_registry: ModuleRegistry::default(),
                    notices: Vec::new(),
                    pending_reconnects: initial_reconnects,
                    jitter_seq: 1,
                    logger,
                };
                ctl.run();
                guard.disarm();
            })?;

        Ok(Self {
            local_addr,
            local_fingerprint,
            ipc_endpoint,
            clock,
            core_tx,
            capture_ctrl,
            env_shutdown,
            env_waker: Some(env_waker),
            fatal,
            config_watcher,
            net_watcher,
            net_node: Some(net_node),
            mdns: mdns_handle,
            ipc_server: Some(ipc_server),
            capture_thread: Some(capture_thread),
            emit_thread: Some(emit_thread),
            env_thread: Some(env_thread),
            control_thread: Some(control_thread),
            bridge_threads,
            stopped: false,
        })
    }

    /// Actual UDP socket address the daemon is listening on.
    #[must_use]
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Local static Curve25519 public-key fingerprint.
    #[must_use]
    pub const fn local_fingerprint(&self) -> Fingerprint {
        self.local_fingerprint
    }

    /// Local IPC endpoint path / pipe name.
    #[must_use]
    pub const fn ipc_endpoint(&self) -> &IpcEndpoint {
        &self.ipc_endpoint
    }

    /// Returns the fatal error message if any worker thread failed or panicked.
    #[must_use]
    pub fn fatal_error(&self) -> Option<String> {
        self.fatal
            .error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Returns `true` if a fatal worker error or panic triggered daemon shutdown.
    #[must_use]
    pub fn is_fatal(&self) -> bool {
        self.fatal.triggered.load(Ordering::Acquire)
    }

    /// Wakes `NetNode` timers and `ControlLoop` after advancing an injected
    /// [`ManualClock`](omniput_net::ManualClock) in tests.
    pub fn notify_clock_advanced(&self) {
        if let Some(node) = &self.net_node {
            node.wake_timer();
        }
        let _ = self.core_tx.send(CoreMsg::Tick);
    }

    /// Returns a reference to the daemon's [`Clock`].
    #[must_use]
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    /// Returns a thread-safe shutdown trigger closure (useful for signal handlers).
    pub fn shutdown_signal(&self) -> impl Fn() + Send + Sync + 'static {
        let tx = self.core_tx.clone();
        let cap = Arc::clone(&self.capture_ctrl);
        let env_shutdown = Arc::clone(&self.env_shutdown);
        let env_waker = self.env_waker.clone();
        move || {
            cap.shutdown.store(true, Ordering::Release);
            env_shutdown.store(true, Ordering::Release);
            if let Some(w) = &env_waker {
                w.wake();
            }
            let _ = tx.send(CoreMsg::Shutdown);
        }
    }

    /// Gracefully stops capture (releasing any active grab), emit (`release_all`),
    /// IPC server, mDNS, and sends graceful `Disconnect` packets to all peers.
    pub fn shutdown(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;

        self.capture_ctrl.shutdown.store(true, Ordering::Release);
        self.env_shutdown.store(true, Ordering::Release);
        if let Some(waker) = self.env_waker.take() {
            waker.wake();
        }
        let _ = self.core_tx.send(CoreMsg::Shutdown);

        if let Some(mut watcher) = self.config_watcher.take() {
            watcher.shutdown();
        }
        if let Some(mut net_watcher) = self.net_watcher.take() {
            net_watcher.shutdown();
        }
        if let Some(h) = self.capture_thread.take() {
            join_thread_bounded(h, DAEMON_SHUTDOWN_JOIN_TIMEOUT);
        }
        if let Some(h) = self.control_thread.take() {
            join_thread_bounded(h, DAEMON_SHUTDOWN_JOIN_TIMEOUT);
        }
        if let Some(h) = self.emit_thread.take() {
            join_thread_bounded(h, DAEMON_SHUTDOWN_JOIN_TIMEOUT);
        }
        if let Some(h) = self.env_thread.take() {
            join_thread_bounded(h, DAEMON_SHUTDOWN_JOIN_TIMEOUT);
        }
        if let Some(mut srv) = self.ipc_server.take() {
            srv.shutdown();
        }
        if let Some(mdns) = self.mdns.take() {
            mdns.shutdown();
        }
        // Always shut down NetNode (even if an exiting worker thread still holds
        // an Arc clone) so `event_tx` closes and wakes `omniput-bridge-net`.
        if let Some(node_arc) = self.net_node.take() {
            node_arc.shutdown_shared();
            drop(node_arc);
        }
        for h in self.bridge_threads.drain(..) {
            join_thread_bounded(h, DAEMON_SHUTDOWN_JOIN_TIMEOUT);
        }
        self.fatal.logger.flush();
    }
}

impl Drop for CoreDaemon {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct ReconnectBackoff {
    next_at: BootTime,
    attempts: u32,
}

struct PendingMeasure {
    session_id: u64,
    peer_fp: Fingerprint,
    peer_name: String,
    req_id: u64,
    client: ClientHandle,
    deadline: BootTime,
}

struct ActiveLocalMeasure {
    session_id: u64,
    controller_fp: Fingerprint,
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

struct ControlLoop {
    local_name: String,
    name_overridden: bool,
    local_addr: SocketAddr,
    listen_overridden: bool,
    local_fingerprint: Fingerprint,
    clock: Arc<dyn Clock>,
    resume_detector: ResumeDetector,
    last_resume_clock: Option<BootTime>,
    fatal: Arc<FatalState>,
    state_path: PathBuf,
    managed_state: ManagedState,
    base_config_paths: Vec<PathBuf>,
    base_files_exist: Vec<bool>,
    config_path: Option<PathBuf>,
    startup_user_config: UserConfig,
    active_user_config: UserConfig,
    active_provenance: UserConfigProvenance,
    config_file_exists: bool,
    config_error: Option<ConfigErrorInfo>,
    config_write_seq: Arc<AtomicU64>,
    rules_write_seq: Arc<AtomicU64>,
    rules_watcher: Option<ConfigWatcherHandle>,
    watched_rule_files: Vec<PathBuf>,
    remap_paused: bool,
    source_chain_tx: mpsc::Sender<SourceChainUpdate>,
    restart_required: Vec<String>,
    runtime_speed_overrides: HashMap<Fingerprint, f64>,
    net_node: Arc<NetNode>,
    mdns: Option<Arc<MdnsHandle>>,
    on_shutdown: Option<ShutdownCallback>,
    capture_ctrl: Arc<SharedCaptureCtrl>,
    emit_tx: mpsc::Sender<EmitCmd>,
    core_tx: mpsc::Sender<CoreMsg>,
    core_rx: mpsc::Receiver<CoreMsg>,
    measure_tap: Arc<PointerMeasureTap>,
    discovered: HashMap<Fingerprint, DiscoveredPeer>,
    peer_working_addrs: HashMap<Fingerprint, SocketAddr>,
    peer_rtts_ms: HashMap<Fingerprint, u32>,
    local_env: PointerEnvironment,
    has_local_env: bool,
    peer_pointer_settings: HashMap<Fingerprint, NetPointerSettings>,
    next_measure_session_id: u64,
    pending_measure: Option<PendingMeasure>,
    active_local_measure: Option<ActiveLocalMeasure>,
    pairing_window_deadline: Option<BootTime>,
    current_focus: FocusTarget,
    focus_seq: u64,
    active_remote_sender: Option<Fingerprint>,
    controlled_by: Option<Fingerprint>,
    controlled_seq: u64,
    controlled_focus_seq: u64,
    last_ended_focus_seq: HashMap<Fingerprint, u64>,
    pre_enter_inputs: VecDeque<PreEnterInput>,
    pending_controlled_place: Option<(u64, PendingControlledPlace)>,
    pending_controlled_inputs: Vec<Event>,
    subscribers: Vec<ClientHandle>,
    module_registry: ModuleRegistry,
    notices: Vec<GroupNotice>,
    pending_reconnects: HashMap<Fingerprint, ReconnectBackoff>,
    jitter_seq: u64,
    logger: DaemonLogger,
}

impl ControlLoop {
    fn next_deadline(&self) -> Option<BootTime> {
        let mut min_dl = [
            self.next_reconnect_deadline(),
            self.pending_measure.as_ref().map(|m| m.deadline),
        ]
        .into_iter()
        .flatten()
        .min();
        if let Some(mod_dl) = self.module_registry.next_check_deadline() {
            min_dl = Some(match min_dl {
                Some(cur) => cur.min(mod_dl),
                None => mod_dl,
            });
        }
        min_dl
    }

    fn run(&mut self) {
        loop {
            if self.resume_detector.poll(self.clock.as_ref()).is_some() {
                self.handle_system_resume();
            }
            let msg = match self.next_deadline() {
                Some(dl) => {
                    let rem = dl.saturating_duration_since(self.clock.now());
                    match self.core_rx.recv_timeout(rem) {
                        Ok(m) => m,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if self.resume_detector.poll(self.clock.as_ref()).is_some() {
                                self.handle_system_resume();
                            }
                            let now = self.clock.now();
                            self.drive_reconnects();
                            self.check_pending_measure_timeout(now);
                            self.module_registry.drive_check_timeouts(now);
                            continue;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                None => match self.core_rx.recv() {
                    Ok(m) => m,
                    Err(_) => break,
                },
            };
            match msg {
                CoreMsg::Tick => {
                    if self.resume_detector.poll(self.clock.as_ref()).is_some() {
                        self.handle_system_resume();
                    }
                    let now = self.clock.now();
                    self.drive_reconnects();
                    self.check_pending_measure_timeout(now);
                    self.module_registry.drive_check_timeouts(now);
                }
                CoreMsg::IpcDisconnected(cid) => {
                    self.subscribers.retain(|sub| sub.id() != cid);
                    self.unregister_module_client(cid);
                }
                CoreMsg::PowerSuspend => {
                    self.handle_power_suspend();
                }
                CoreMsg::PowerResume => {
                    self.resume_detector.sync(self.clock.as_ref());
                    self.handle_system_resume();
                }
                CoreMsg::NetworkInterfacesChanged => {
                    self.handle_network_interfaces_changed();
                }
                CoreMsg::EndSession => {
                    self.logger
                        .log("omniput-core: session ending (sign-out/shutdown); starting orderly shutdown");
                    self.capture_ctrl.shutdown.store(true, Ordering::Release);
                    if self.controlled_by.is_some() {
                        self.exit_controlled_mode();
                    }
                    self.finish_control_shutdown();
                    if let Some(cb) = &self.on_shutdown {
                        cb();
                    }
                    break;
                }
                CoreMsg::WorkerFatal { worker, detail } => {
                    self.fatal.trigger(worker, &detail);
                }
                CoreMsg::Shutdown => {
                    self.finish_control_shutdown();
                    break;
                }
                CoreMsg::Net(ev) => self.handle_net_event(ev),
                CoreMsg::Discovery(ev) => self.handle_discovery_event(ev),
                CoreMsg::Ipc(req) => self.handle_ipc_request(req),
                CoreMsg::CaptureFocusChanged {
                    focus,
                    seq,
                    return_info,
                    reason,
                    detail,
                } => {
                    if seq >= self.focus_seq && focus != self.current_focus {
                        let prev_focus = self.current_focus.clone();
                        let prev_remote = match &prev_focus {
                            FocusTarget::Remote { peer_fp, peer_name } => {
                                Some((*peer_fp, peer_name.clone()))
                            }
                            FocusTarget::Local => None,
                        };
                        self.focus_seq = seq;
                        self.current_focus = focus.clone();
                        // Release any held target-side keys on focus transition.
                        let _ = self.emit_tx.send(EmitCmd::ReleaseAll);
                        let (eff_reason, eff_detail) = if focus == FocusTarget::Local
                            && let Some(ref info) = return_info
                        {
                            (
                                return_reason_to_change_reason(info.reason),
                                info.detail.clone(),
                            )
                        } else {
                            (reason, detail)
                        };
                        let from = self.focus_endpoint_for(&prev_focus);
                        let to = self.focus_endpoint_for(&focus);
                        self.broadcast_focus_changed(from, to, eff_reason, eff_detail);
                        if focus == FocusTarget::Local
                            && let Some((peer_fp, peer_name)) = prev_remote
                        {
                            let info = return_info.unwrap_or(FocusReturnInfo {
                                reason: FocusReturnReason::Unspecified,
                                detail: String::new(),
                                centered_cursor: false,
                            });
                            self.emit_return_telemetry(&peer_fp, &peer_name, &info);
                        }
                    }
                }
                CoreMsg::CaptureControlledReady { seq } => {
                    self.handle_capture_controlled_ready(seq);
                }
                CoreMsg::ControlledEdgeHit { edge, position } => {
                    if let Some(controller_fp) = self.controlled_by {
                        let _ = self.net_node.send_edge_reached(
                            &controller_fp,
                            edge_to_net(edge),
                            position,
                        );
                    }
                }
                CoreMsg::ControlledCannotInject { reason, detail } => {
                    if let Some(controller_fp) = self.controlled_by {
                        let name = self.peer_name_for_fp(&controller_fp);
                        let net_reason = match reason {
                            CannotInjectReason::HigherIntegrityForeground => {
                                NetFocusReturnReason::HigherIntegrityForeground
                            }
                            CannotInjectReason::TargetLocked => NetFocusReturnReason::TargetLocked,
                            CannotInjectReason::EmitFailed => NetFocusReturnReason::EmitFailed,
                        };
                        let _ = self.net_node.send_focus_return(&controller_fp, net_reason);
                        self.logger.log(&format!(
                            "omniput-core: cannot inject input while controlled by `{name}` ({reason:?}: {detail}); releasing control"
                        ));
                        self.exit_controlled_mode();
                    }
                }
                CoreMsg::GrabReport(report) => {
                    self.logger.log(&format_grab_report(&report));
                }
                CoreMsg::LocalPointerEnv(env) => {
                    let changed = !self.has_local_env || env != self.local_env;
                    self.has_local_env = true;
                    self.local_env = env;
                    if changed {
                        let net_settings = pointer_env_to_net(&self.local_env);
                        for (fp, _) in self.net_node.connected_peers() {
                            let _ = self
                                .net_node
                                .send_pointer_settings(&fp, net_settings.clone());
                        }
                    }
                }
                CoreMsg::ConfigWatched {
                    changed_path,
                    write_seq,
                    result,
                } => {
                    self.handle_config_watched(changed_path, write_seq, *result);
                }
                CoreMsg::RulesWatched {
                    changed_path,
                    write_seq,
                } => {
                    self.handle_rules_watched(changed_path, write_seq);
                }
                CoreMsg::PointerMeasureCompleted {
                    controller_fp,
                    session_id,
                    report,
                    settings,
                } => {
                    if let Some(mut active) = self.active_local_measure.take() {
                        if active.session_id == session_id {
                            if let Some(h) = active.handle.take() {
                                let _ = h.join();
                            }
                        } else {
                            self.active_local_measure = Some(active);
                        }
                    }
                    let res = report_to_net_result(session_id, &report, &settings);
                    let _ = self
                        .net_node
                        .send_pointer_measure_result(&controller_fp, res);
                }
            }
        }
    }

    fn handle_net_event(&mut self, ev: NetEvent) {
        match ev {
            NetEvent::InputReceived {
                peer,
                focus_seq,
                event,
            } => {
                let now = self.clock.now();
                self.prune_expired_pre_enter_inputs(now);

                if self.controlled_by == Some(peer) {
                    if focus_seq != 0 && self.controlled_focus_seq != 0 {
                        if focus_seq < self.controlled_focus_seq {
                            // Stale packet from an already-ended focus turn.
                            return;
                        }
                        if focus_seq > self.controlled_focus_seq {
                            // Early packet from a newer focus turn ahead of FocusEnter.
                            self.buffer_pre_enter_input(peer, focus_seq, event, now);
                            return;
                        }
                    }
                    if self.pending_controlled_place.is_some() {
                        self.push_pending_controlled_input(event);
                        return;
                    }
                    if self.active_remote_sender != Some(peer) {
                        if self.active_remote_sender.is_some() {
                            let _ = self.emit_tx.send(EmitCmd::ReleaseAll);
                        }
                        self.active_remote_sender = Some(peer);
                    }
                    let _ = self.emit_tx.send(EmitCmd::Input(event));
                    return;
                }

                // Not currently controlled by `peer`. Only buffer legitimate
                // early packets from a newer focus turn (`focus_seq` strictly
                // ahead of the last ended turn in this transport session) so
                // late in-flight input after lock, cannot-inject, liveness loss,
                // resume, or FocusLeave is always dropped.
                let last_ended = self.last_ended_focus_seq.get(&peer).copied().unwrap_or(0);
                if focus_seq > 0 && focus_seq > last_ended {
                    self.buffer_pre_enter_input(peer, focus_seq, event, now);
                }
            }
            NetEvent::PeerConnected { peer, addr } => {
                self.pending_reconnects.remove(&peer);
                self.last_ended_focus_seq.remove(&peer);
                self.pre_enter_inputs.retain(|e| e.peer != peer);
                if !addr.ip().is_unspecified() {
                    self.peer_working_addrs.insert(peer, addr);
                    let peer_hex = peer.to_hex();
                    let local_hex = self.local_fingerprint.to_hex();
                    // Only seed `addr_hints` when the peer has none yet; never
                    // overwrite its multi-interface hints with a single address.
                    let needs_seed = self
                        .managed_state
                        .member(&peer_hex)
                        .is_some_and(|m| !m.removed && m.addr_hints.is_empty());
                    if needs_seed
                        && self.managed_state.update_member_addr_hints(
                            &peer_hex,
                            vec![addr.to_string()],
                            &local_hex,
                        )
                    {
                        let _ = self.managed_state.save_atomic(&self.state_path);
                    }
                }
                self.refresh_capture_routes();
                if self.has_local_env && self.net_node.is_peer_connected(&peer) {
                    let net_settings = pointer_env_to_net(&self.local_env);
                    let _ = self.net_node.send_pointer_settings(&peer, net_settings);
                }
                let local_mods = self.module_registry.net_module_infos();
                if !local_mods.is_empty() && self.net_node.is_peer_connected(&peer) {
                    let _ = self.net_node.send_module_presence(&peer, local_mods);
                }
                if self.managed_state.group.is_some()
                    && self.managed_state.is_active_member(&peer.to_hex())
                {
                    self.send_group_sync_to(peer);
                }
                let name = self.peer_name_for_fp(&peer);
                self.broadcast_event(&IpcEvent {
                    kind: Some(ipc_event::Kind::PeerChanged(PeerChangedEvent {
                        peer_name: name.clone(),
                        peer_fingerprint: peer.to_hex(),
                        connected: true,
                        reason: "connected".to_string(),
                    })),
                });
                let peer_mods = self.net_node.peer_modules(&peer);
                self.module_registry.broadcast_presence_changed(
                    name,
                    peer,
                    true,
                    peer_mods,
                    |mod_name| self.module_transport_for_peer(&peer, mod_name),
                );
            }
            NetEvent::PeerAddrChanged { peer, addr } => {
                if !addr.ip().is_unspecified() {
                    self.peer_working_addrs.insert(peer, addr);
                }
            }
            NetEvent::TransientSocketError { op, detail } => {
                self.logger.log(&format!(
                    "omniput-core: transient socket error ({op}): {detail}"
                ));
            }
            NetEvent::UnknownSessionPacketsDropped {
                count,
                last_session_id,
                last_src_addr,
            } => {
                self.logger.log(&format!(
                    "omniput-core: dropped {count} transport packet(s) for unknown session id (last dst_sid={last_session_id:#010x} from {last_src_addr})"
                ));
            }
            NetEvent::PeerLivenessLost { peer } => {
                self.last_ended_focus_seq.remove(&peer);
                self.pre_enter_inputs.retain(|e| e.peer != peer);
                let _ = self.emit_tx.send(EmitCmd::ReleaseAll);
                self.peer_pointer_settings.remove(&peer);
                self.fail_pending_measure_for_peer(peer, "peer liveness lost during measurement");
                if self.active_remote_sender == Some(peer) {
                    self.active_remote_sender = None;
                }
                if self.controlled_by == Some(peer) {
                    self.exit_controlled_mode();
                }
                if self.focus_targets_peer(peer) {
                    self.request_return_to_local(
                        FocusReturnReason::PeerTimeout,
                        "peer silent past liveness timeout".to_string(),
                        Some(ReleaseCursorHint::Center),
                        None,
                    );
                }
                self.refresh_capture_routes();
                self.schedule_reconnect(peer, false);
                let name = self.peer_name_for_fp(&peer);
                self.broadcast_event(&IpcEvent {
                    kind: Some(ipc_event::Kind::PeerChanged(PeerChangedEvent {
                        peer_name: name.clone(),
                        peer_fingerprint: peer.to_hex(),
                        connected: false,
                        reason: "liveness lost".to_string(),
                    })),
                });
                self.module_registry.broadcast_presence_changed(
                    name,
                    peer,
                    false,
                    Vec::new(),
                    |_| (Vec::new(), Vec::new()),
                );
            }
            NetEvent::PeerDisconnected { peer, kind, reason } => {
                self.last_ended_focus_seq.remove(&peer);
                self.pre_enter_inputs.retain(|e| e.peer != peer);
                let _ = self.emit_tx.send(EmitCmd::ReleaseAll);
                self.peer_pointer_settings.remove(&peer);
                self.fail_pending_measure_for_peer(
                    peer,
                    &format!("peer disconnected during measurement: {reason}"),
                );
                if self.active_remote_sender == Some(peer) {
                    self.active_remote_sender = None;
                }
                if self.controlled_by == Some(peer) {
                    self.exit_controlled_mode();
                }
                if self.focus_targets_peer(peer) {
                    let ret_reason = match kind {
                        DisconnectKind::Shutdown => FocusReturnReason::TargetShutdown,
                        DisconnectKind::Removed
                        | DisconnectKind::Explicit
                        | DisconnectKind::Error
                        | DisconnectKind::SessionReplaced => FocusReturnReason::TargetDisconnected,
                    };
                    self.request_return_to_local(
                        ret_reason,
                        reason.clone(),
                        Some(ReleaseCursorHint::Center),
                        None,
                    );
                }
                if kind == DisconnectKind::Removed {
                    self.pending_reconnects.remove(&peer);
                    self.handle_self_removed_by(peer, &reason);
                    return;
                }
                self.refresh_capture_routes();
                self.schedule_reconnect(peer, false);
                let label = match kind {
                    DisconnectKind::Shutdown => format!("peer left: {reason}"),
                    DisconnectKind::Removed => format!("peer removed us: {reason}"),
                    DisconnectKind::Explicit => format!("disconnected: {reason}"),
                    DisconnectKind::Error => format!("error: {reason}"),
                    DisconnectKind::SessionReplaced => reason.clone(),
                };
                let name = self.peer_name_for_fp(&peer);
                self.broadcast_event(&IpcEvent {
                    kind: Some(ipc_event::Kind::PeerChanged(PeerChangedEvent {
                        peer_name: name.clone(),
                        peer_fingerprint: peer.to_hex(),
                        connected: false,
                        reason: label,
                    })),
                });
                self.module_registry.broadcast_presence_changed(
                    name,
                    peer,
                    false,
                    Vec::new(),
                    |_| (Vec::new(), Vec::new()),
                );
            }
            NetEvent::PairingRequested {
                id,
                addr,
                peer_name,
                peer_fingerprint,
                code,
                replaces,
            } => {
                self.broadcast_event(&IpcEvent {
                    kind: Some(ipc_event::Kind::PairingRequested(PairingRequestedEvent {
                        pairing_id: id.0,
                        peer_name,
                        peer_fingerprint: peer_fingerprint.to_hex(),
                        addr: addr.to_string(),
                        code,
                        replaces: replaces
                            .into_iter()
                            .map(|r| ipc::PairingReplacement {
                                name: r.name,
                                fingerprint: r.fingerprint.to_hex(),
                                online: r.online,
                            })
                            .collect(),
                    })),
                });
            }
            NetEvent::PairingSucceeded {
                id,
                peer,
                addr,
                remote_group,
                replaced_peers,
            } => {
                self.pairing_window_deadline = None;
                self.on_pairing_succeeded_group(&peer, addr, remote_group, &replaced_peers);
                self.refresh_capture_routes();
                self.broadcast_event(&IpcEvent {
                    kind: Some(ipc_event::Kind::PairingSucceeded(PairingSucceededEvent {
                        pairing_id: id.0,
                        peer_name: peer.name,
                        peer_fingerprint: peer.fingerprint.to_hex(),
                        addr: addr.to_string(),
                    })),
                });
            }
            NetEvent::PairingFailed { id, addr, reason } => {
                self.broadcast_event(&IpcEvent {
                    kind: Some(ipc_event::Kind::PairingFailed(PairingFailedEvent {
                        pairing_id: id.map_or(0, |i| i.0),
                        has_pairing_id: id.is_some(),
                        addr: addr.to_string(),
                        reason: format_pairing_failure(&reason),
                    })),
                });
            }
            NetEvent::PongReceived { peer, rtt } => {
                self.peer_rtts_ms.insert(peer, rtt.as_millis() as u32);
            }
            NetEvent::GroupStateSyncReceived { peer, sync } => {
                self.handle_group_state_sync(peer, sync);
            }
            NetEvent::FocusEnterReceived {
                peer,
                seq,
                exit_edge,
                position,
            } => {
                self.enter_controlled_mode(peer, seq, exit_edge.map(net_to_edge), position);
            }
            NetEvent::FocusLeaveReceived { peer, seq } => {
                if seq > 0 {
                    let prev = self.last_ended_focus_seq.get(&peer).copied().unwrap_or(0);
                    if seq > prev {
                        self.last_ended_focus_seq.insert(peer, seq);
                    }
                    self.pre_enter_inputs
                        .retain(|e| !(e.peer == peer && e.focus_seq <= seq));
                }
                if self.controlled_by == Some(peer)
                    && (self.controlled_focus_seq == 0
                        || seq == 0
                        || seq >= self.controlled_focus_seq)
                {
                    self.exit_controlled_mode();
                }
            }
            NetEvent::EdgeReachedReceived {
                peer,
                edge,
                position,
            } => {
                self.handle_edge_reached(peer, net_to_edge(edge), position);
            }
            NetEvent::FocusReturnReceived { peer, reason } => {
                if self.active_remote_focus_matches(peer) {
                    let (ipc_reason, detail) = match reason {
                        NetFocusReturnReason::HigherIntegrityForeground => (
                            FocusReturnReason::TargetHigherIntegrity,
                            "target foreground window has higher integrity level".to_string(),
                        ),
                        NetFocusReturnReason::TargetLocked => (
                            FocusReturnReason::TargetLocked,
                            "target PC session is locked or on secure desktop".to_string(),
                        ),
                        NetFocusReturnReason::EmitFailed => (
                            FocusReturnReason::TargetEmitFailed,
                            "target emit backend failed to inject input".to_string(),
                        ),
                        NetFocusReturnReason::TargetRequested => (
                            FocusReturnReason::CliOrIpc,
                            "target PC requested focus return".to_string(),
                        ),
                        NetFocusReturnReason::Unspecified => (
                            FocusReturnReason::TargetDisconnected,
                            "target requested return".to_string(),
                        ),
                    };
                    self.request_return_to_local(
                        ipc_reason,
                        detail,
                        Some(ReleaseCursorHint::Center),
                        None,
                    );
                }
            }
            NetEvent::PointerSettingsReceived { peer, settings } => {
                self.peer_pointer_settings.insert(peer, settings);
            }
            NetEvent::PointerMeasureStartReceived {
                peer,
                session_id,
                duration_ms,
            } => {
                if let Some(active) = &self.active_local_measure {
                    let msg = format!(
                        "pointer measurement {} already running on `{}`",
                        active.session_id, self.local_name
                    );
                    let _ = self.net_node.send_pointer_measure_result(
                        &peer,
                        PointerMeasureResult {
                            session_id,
                            ok: false,
                            error: msg,
                            ..Default::default()
                        },
                    );
                    return;
                }
                let cancel = Arc::new(AtomicBool::new(false));
                match spawn_measure_worker(MeasureWorkerParams {
                    controller_fp: peer,
                    session_id,
                    duration_ms,
                    env: self.local_env.clone(),
                    tap: Arc::clone(&self.measure_tap),
                    emit_tx: self.emit_tx.clone(),
                    core_tx: self.core_tx.clone(),
                    cancel: Arc::clone(&cancel),
                }) {
                    Ok(handle) => {
                        self.active_local_measure = Some(ActiveLocalMeasure {
                            session_id,
                            controller_fp: peer,
                            cancel,
                            handle: Some(handle),
                        });
                    }
                    Err(err) => {
                        let _ = self.net_node.send_pointer_measure_result(
                            &peer,
                            PointerMeasureResult {
                                session_id,
                                ok: false,
                                error: format!("failed to start measurement worker: {err}"),
                                ..Default::default()
                            },
                        );
                    }
                }
            }
            NetEvent::PointerMeasureResultReceived { peer, result } => {
                let matches = self
                    .pending_measure
                    .as_ref()
                    .is_some_and(|p| p.peer_fp == peer && p.session_id == result.session_id);
                if matches && let Some(pending) = self.pending_measure.take() {
                    if result.ok {
                        let resp = net_result_to_ipc_response(
                            pending.peer_name,
                            pending.peer_fp.to_hex(),
                            result,
                        );
                        pending.client.send_response(DaemonResponse {
                            request_id: pending.req_id,
                            result: Some(daemon_response::Result::MeasurePointer(resp)),
                        });
                    } else {
                        pending
                            .client
                            .send_response(error_resp(pending.req_id, &result.error));
                    }
                }
            }
            NetEvent::ModulePresenceReceived { peer, modules } => {
                let name = self.peer_name_for_fp(&peer);
                self.module_registry.broadcast_presence_changed(
                    name,
                    peer,
                    self.net_node.is_peer_connected(&peer),
                    modules,
                    |mod_name| self.module_transport_for_peer(&peer, mod_name),
                );
            }
            NetEvent::ModuleMessageReceived {
                peer,
                module,
                payload,
            } => {
                let peer_name = self.peer_name_for_fp(&peer);
                self.module_registry
                    .on_net_message_received(peer_name, peer, module, payload);
            }
            NetEvent::ModuleMessageDropped {
                peer,
                module,
                count,
                reason,
            } => {
                let peer_name = self.peer_name_for_fp(&peer);
                let line = crate::module::ModuleRegistry::format_dropped_notice(
                    &peer_name, &module, count, reason,
                );
                self.logger.log(&line);
            }
            NetEvent::ModuleBlobIncoming {
                transfer_id,
                peer,
                module,
                total_bytes,
            } => {
                let peer_name = self.peer_name_for_fp(&peer);
                self.module_registry.on_net_blob_incoming(
                    transfer_id,
                    peer_name,
                    peer,
                    module,
                    total_bytes,
                    &self.net_node,
                );
            }
            NetEvent::ModuleBlobProgress {
                transfer_id,
                peer,
                module,
                is_outbound,
                bytes_transferred,
                total_bytes,
            } => {
                self.module_registry.on_net_blob_progress(
                    transfer_id,
                    peer,
                    module,
                    is_outbound,
                    bytes_transferred,
                    total_bytes,
                );
            }
            NetEvent::ModuleBlobReceived {
                transfer_id,
                peer: _,
                module,
                data,
            } => {
                self.module_registry
                    .on_net_blob_received(transfer_id, module, data);
            }
            NetEvent::ModuleBlobFinished {
                transfer_id,
                peer,
                module,
                is_outbound,
                outcome,
                reason,
            } => {
                let peer_name = self.peer_name_for_fp(&peer);
                self.module_registry.on_net_blob_finished(
                    transfer_id,
                    (peer, peer_name),
                    module,
                    is_outbound,
                    outcome,
                    reason,
                );
            }
            NetEvent::SystemResumed => {
                self.resume_detector.sync(self.clock.as_ref());
                let now = self.clock.now();
                let duplicate = self.last_resume_clock.is_some_and(|prev| {
                    now.saturating_duration_since(prev) < Duration::from_millis(250)
                });
                if !duplicate {
                    self.handle_system_resume();
                }
            }
            NetEvent::FatalError { worker, detail } => {
                self.fatal.trigger(worker, &detail);
            }
        }
    }

    fn handle_discovery_event(&mut self, ev: DiscoveryEvent) {
        match ev {
            DiscoveryEvent::PeerDiscovered(peer) => {
                if peer.fingerprint == self.local_fingerprint {
                    return;
                }
                let fp = peer.fingerprint;
                self.discovered.insert(fp, peer);

                if self.is_reconnect_eligible(&fp) && !self.net_node.is_peer_connected(&fp) {
                    self.schedule_reconnect(fp, true);
                }
            }
            DiscoveryEvent::PeerRemoved { fullname } => {
                self.discovered.retain(|_, p| p.fullname != fullname);
            }
        }
    }

    fn handle_ipc_request(&mut self, req: IncomingRequest) {
        let req_id = req.message.request_id;
        let client = req.reply;
        let Some(kind) = req.message.kind else {
            client.send_response(error_resp(req_id, "empty IPC request"));
            return;
        };

        match kind {
            client_message::Kind::GetStatus(_) => {
                let status = self.build_status_response();
                client.send_response(DaemonResponse {
                    request_id: req_id,
                    result: Some(daemon_response::Result::Status(status)),
                });
            }
            client_message::Kind::ListPeers(_) => {
                let resp = self.build_list_peers_response();
                client.send_response(DaemonResponse {
                    request_id: req_id,
                    result: Some(daemon_response::Result::Peers(resp)),
                });
            }
            client_message::Kind::AcceptPairing(msg) => {
                let dur = if msg.duration_secs == 0 {
                    PAIRING_WINDOW_DURATION
                } else {
                    Duration::from_secs(u64::from(msg.duration_secs))
                };
                self.net_node.open_pairing_window(dur);
                self.pairing_window_deadline = Some(self.clock.now() + dur);
                client.send_response(DaemonResponse {
                    request_id: req_id,
                    result: Some(daemon_response::Result::AcceptPairing(
                        AcceptPairingResponse {
                            expires_in_secs: dur.as_secs() as u32,
                        },
                    )),
                });
            }
            client_message::Kind::StartPairing(msg) => {
                match self.resolve_pairing_addr(&msg.target) {
                    Ok(addr) => match self.net_node.start_pairing(addr) {
                        Ok(id) => {
                            client.send_response(DaemonResponse {
                                request_id: req_id,
                                result: Some(daemon_response::Result::StartPairing(
                                    StartPairingResponse {
                                        pairing_id: id.0,
                                        target_addr: addr.to_string(),
                                    },
                                )),
                            });
                        }
                        Err(err) => client.send_response(error_resp(req_id, &err.to_string())),
                    },
                    Err(err) => send_resolve_error(&client, req_id, err),
                }
            }
            client_message::Kind::RespondPairing(msg) => {
                match self
                    .net_node
                    .respond_pairing(PairingId(msg.pairing_id), msg.accept)
                {
                    Ok(()) => client.send_response(ok_resp(req_id)),
                    Err(err) => client.send_response(error_resp(req_id, &err.to_string())),
                }
            }
            client_message::Kind::GoPeer(msg) => {
                let peer = match self.resolve_member(&msg.target) {
                    Ok(m) => m,
                    Err(err) => {
                        send_resolve_error(&client, req_id, err);
                        return;
                    }
                };
                if let Some(controller_fp) = self.controlled_by {
                    if peer.fingerprint == controller_fp {
                        // Target requested focus return to its current controller.
                        let _ = self.net_node.send_focus_return(
                            &controller_fp,
                            NetFocusReturnReason::TargetRequested,
                        );
                        self.exit_controlled_mode();
                        client.send_response(ok_resp(req_id));
                    } else if peer.is_local {
                        // Focus is already on this PC.
                        client.send_response(ok_resp(req_id));
                    } else {
                        client.send_response(error_resp(
                            req_id,
                            "cannot start remote focus while controlled by another PC",
                        ));
                    }
                    return;
                }
                if peer.is_local {
                    self.request_return_to_local(
                        FocusReturnReason::CliOrIpc,
                        "requested via local IPC".to_string(),
                        None,
                        Some((req_id, client)),
                    );
                    return;
                }
                if self.net_node.is_peer_connected(&peer.fingerprint) {
                    self.request_capture_focus_with_hints(
                        FocusTarget::Remote {
                            peer_fp: peer.fingerprint,
                            peer_name: peer.name,
                        },
                        None,
                        None,
                        None,
                        FocusChangeReason::CliOrIpc,
                        "requested via local IPC".to_string(),
                        Some((req_id, client)),
                    );
                } else {
                    if self.best_addr_for_peer(&peer.fingerprint).is_some() {
                        self.schedule_reconnect(peer.fingerprint, true);
                    }
                    client.send_response(error_resp(
                        req_id,
                        &format!("peer `{}` is offline", peer.name),
                    ));
                }
            }
            client_message::Kind::GoHome(_) => {
                self.request_return_to_local(
                    FocusReturnReason::CliOrIpc,
                    "requested via local IPC".to_string(),
                    None,
                    Some((req_id, client)),
                );
            }
            client_message::Kind::SetLayout(msg) => {
                let Some(rel) = proto_to_layout_relation(msg.relation) else {
                    client.send_response(error_resp(req_id, "invalid layout relation"));
                    return;
                };
                let subject = match self.resolve_member(&msg.subject) {
                    Ok(m) => m,
                    Err(err) => {
                        send_resolve_error(&client, req_id, err);
                        return;
                    }
                };
                let anchor = match self.resolve_member(&msg.anchor) {
                    Ok(m) => m,
                    Err(err) => {
                        send_resolve_error(&client, req_id, err);
                        return;
                    }
                };
                if subject.fingerprint == anchor.fingerprint {
                    client.send_response(error_resp(
                        req_id,
                        &format!("cannot place `{}` relative to itself", subject.name),
                    ));
                    return;
                }
                let mut next = self.managed_state.clone();
                let actor_hex = self.local_fingerprint.to_hex();
                if let Err(err) = next.set_layout_as(&subject.name, rel, &anchor.name, &actor_hex) {
                    client.send_response(error_resp(req_id, &err.to_string()));
                    return;
                }
                if let Err(err) = next.save_atomic(&self.state_path) {
                    client.send_response(error_resp(req_id, &err.to_string()));
                    return;
                }
                self.managed_state = next;
                self.refresh_capture_routes();
                self.broadcast_group_sync(None);

                let proto_adj: Vec<_> = self
                    .managed_state
                    .adjacencies
                    .iter()
                    .map(adj_to_proto)
                    .collect();
                self.broadcast_event(&IpcEvent {
                    kind: Some(ipc_event::Kind::LayoutChanged(LayoutChangedEvent {
                        adjacencies: proto_adj.clone(),
                    })),
                });
                client.send_response(DaemonResponse {
                    request_id: req_id,
                    result: Some(daemon_response::Result::SetLayout(SetLayoutResponse {
                        adjacencies: proto_adj,
                    })),
                });
            }
            client_message::Kind::RemovePeer(msg) => {
                let target = msg.target.trim();
                let actor_hex = self.local_fingerprint.to_hex();
                let mut removed_peer_info: Option<(Fingerprint, String)> = None;
                match self.resolve_member(target) {
                    Ok(peer) if peer.is_local => {
                        client.send_response(error_resp(
                            req_id,
                            "cannot remove the local PC from itself; run `omniput remove` from another group member",
                        ));
                        return;
                    }
                    Ok(peer) => {
                        let peer_hex = peer.fingerprint.to_hex();
                        let _ = self.managed_state.remove_member(&peer_hex, &actor_hex);
                        // In pairwise mode (no members list), remove layout entries unless local PC shares the name.
                        if self.managed_state.members.is_empty() && self.local_name != peer.name {
                            let _ = self.managed_state.remove_pc_as(&peer.name, &actor_hex);
                        }
                        if let Err(err) = self.managed_state.save_atomic(&self.state_path) {
                            client.send_response(error_resp(req_id, &err.to_string()));
                            return;
                        }
                        if let Err(err) = self.net_node.remove_peer(&peer.fingerprint) {
                            client.send_response(error_resp(req_id, &err.to_string()));
                            return;
                        }
                        self.pending_reconnects.remove(&peer.fingerprint);
                        self.peer_pointer_settings.remove(&peer.fingerprint);
                        self.runtime_speed_overrides.remove(&peer.fingerprint);
                        if self.controlled_by == Some(peer.fingerprint) {
                            self.exit_controlled_mode();
                        }
                        if self.active_remote_focus_matches(peer.fingerprint) {
                            self.request_return_to_local(
                                FocusReturnReason::TargetDisconnected,
                                "peer removed from group".to_string(),
                                Some(ReleaseCursorHint::Center),
                                None,
                            );
                        }
                        self.refresh_capture_routes();
                        removed_peer_info = Some((peer.fingerprint, peer.name));
                    }
                    Err(ResolveError::Unknown { .. })
                        if self.managed_state.remove_pc_as(target, &actor_hex) =>
                    {
                        if let Err(err) = self.managed_state.save_atomic(&self.state_path) {
                            client.send_response(error_resp(req_id, &err.to_string()));
                            return;
                        }
                        self.refresh_capture_routes();
                    }
                    Err(err) => {
                        send_resolve_error(&client, req_id, err);
                        return;
                    }
                }

                self.broadcast_group_sync(None);
                if let Some((fp, name)) = removed_peer_info {
                    let message =
                        format!("PC `{name}` removed from group by `{}`", self.local_name);
                    self.logger.log(&format!("omniput-core: {message}"));
                    self.push_notice(GroupNotice {
                        kind: "removed".to_string(),
                        peer_name: name.clone(),
                        peer_fingerprint: fp.to_hex(),
                        actor_name: self.local_name.clone(),
                        actor_fingerprint: self.local_fingerprint.to_hex(),
                        message: message.clone(),
                    });
                    self.broadcast_event(&IpcEvent {
                        kind: Some(ipc_event::Kind::GroupMemberRemoved(
                            GroupMemberRemovedEvent {
                                peer_name: name.clone(),
                                peer_fingerprint: fp.to_hex(),
                                removed_by_name: self.local_name.clone(),
                                removed_by_fingerprint: self.local_fingerprint.to_hex(),
                                is_self: false,
                                message,
                            },
                        )),
                    });
                    self.broadcast_event(&IpcEvent {
                        kind: Some(ipc_event::Kind::PeerChanged(PeerChangedEvent {
                            peer_name: name,
                            peer_fingerprint: fp.to_hex(),
                            connected: false,
                            reason: "removed from group".to_string(),
                        })),
                    });
                }
                let proto_adj: Vec<_> = self
                    .managed_state
                    .adjacencies
                    .iter()
                    .map(adj_to_proto)
                    .collect();
                self.broadcast_event(&IpcEvent {
                    kind: Some(ipc_event::Kind::LayoutChanged(LayoutChangedEvent {
                        adjacencies: proto_adj,
                    })),
                });
                client.send_response(ok_resp(req_id));
            }
            client_message::Kind::Subscribe(_) => {
                self.subscribers.push(client.clone());
                client.send_response(DaemonResponse {
                    request_id: req_id,
                    result: Some(daemon_response::Result::Subscribe(SubscribeResponse {})),
                });
            }
            client_message::Kind::MeasurePointer(msg) => {
                let peer = match self.resolve_member(&msg.target) {
                    Ok(m) => m,
                    Err(err) => {
                        send_resolve_error(&client, req_id, err);
                        return;
                    }
                };
                if peer.is_local {
                    client.send_response(error_resp(
                        req_id,
                        "specify a connected remote peer to measure while driving it from this PC",
                    ));
                    return;
                }
                if !self.net_node.is_peer_connected(&peer.fingerprint) {
                    client.send_response(error_resp(
                        req_id,
                        &format!("peer `{}` is offline", peer.name),
                    ));
                    return;
                }
                if self.pending_measure.is_some() {
                    client.send_response(error_resp(
                        req_id,
                        "a pointer measurement is already in progress",
                    ));
                    return;
                }
                let duration_secs = if msg.duration_secs == 0 {
                    DEFAULT_MEASURE_SECS
                } else {
                    msg.duration_secs.clamp(1, MAX_MEASURE_SECS)
                };
                let duration_ms = duration_secs.saturating_mul(1000);
                self.next_measure_session_id += 1;
                let session_id = self.next_measure_session_id;
                if let Err(err) = self.net_node.send_pointer_measure_start(
                    &peer.fingerprint,
                    session_id,
                    duration_ms,
                ) {
                    client.send_response(error_resp(req_id, &err.to_string()));
                    return;
                }
                self.pending_measure = Some(PendingMeasure {
                    session_id,
                    peer_fp: peer.fingerprint,
                    peer_name: peer.name,
                    req_id,
                    client,
                    deadline: self.clock.now()
                        + Duration::from_millis(u64::from(duration_ms))
                        + MEASURE_RESULT_GRACE,
                });
            }
            client_message::Kind::SetPointerSpeed(msg) => {
                let peer = match self.resolve_member(&msg.target) {
                    Ok(m) => m,
                    Err(err) => {
                        send_resolve_error(&client, req_id, err);
                        return;
                    }
                };
                if peer.is_local {
                    client.send_response(error_resp(
                        req_id,
                        "specify a remote peer PC to set a pointer speed factor",
                    ));
                    return;
                }
                if !msg.reset
                    && let Err(err) = validate_pointer_speed_factor(msg.factor)
                {
                    client.send_response(error_resp(req_id, &err));
                    return;
                }

                let saved_path = if msg.save {
                    let Some(config_path) = self.config_path.clone() else {
                        client.send_error_response(
                            req_id,
                            ErrorResponse {
                                message: "cannot save config: daemon was started without a resolvable config.ctmt path".to_string(),
                                code: ErrorCode::ConfigPathUnavailable as i32,
                                ..Default::default()
                            },
                        );
                        return;
                    };
                    let path_str = config_path.display().to_string();
                    let mut next_top = match PartialUserConfig::load_optional(&config_path) {
                        Ok(maybe) => maybe.unwrap_or_default(),
                        Err(err) => {
                            let code = match err {
                                ConfigError::Io { .. } => ErrorCode::ConfigWriteFailed,
                                _ => ErrorCode::ConfigInvalid,
                            };
                            client.send_error_response(
                                req_id,
                                ErrorResponse {
                                    message: format!("cannot save config: {err}"),
                                    code: code as i32,
                                    path: path_str,
                                    ..Default::default()
                                },
                            );
                            return;
                        }
                    };
                    if msg.reset {
                        next_top.remove_pointer_speed(&peer.name);
                    } else if let Err(err) = next_top.set_pointer_speed(&peer.name, msg.factor) {
                        client.send_error_response(
                            req_id,
                            ErrorResponse {
                                message: format!("cannot save config: {err}"),
                                code: ErrorCode::ConfigInvalid as i32,
                                path: path_str,
                                ..Default::default()
                            },
                        );
                        return;
                    }

                    // Merge `[base_config_paths..., next_top]` and validate before
                    // touching disk so `--save` always produces a valid merged config.
                    let mut loaded_bases = Vec::with_capacity(self.base_config_paths.len());
                    for base_path in &self.base_config_paths {
                        match PartialUserConfig::load_required(base_path) {
                            Ok(partial) => loaded_bases.push(partial),
                            Err(err) => {
                                let code = match err {
                                    ConfigError::Io { .. } => ErrorCode::ConfigWriteFailed,
                                    _ => ErrorCode::ConfigInvalid,
                                };
                                client.send_error_response(
                                    req_id,
                                    ErrorResponse {
                                        message: format!("cannot save config: {err}"),
                                        code: code as i32,
                                        path: base_path.display().to_string(),
                                        ..Default::default()
                                    },
                                );
                                return;
                            }
                        }
                    }
                    let mut layer_inputs: Vec<ConfigLayerInput<'_>> = self
                        .base_config_paths
                        .iter()
                        .zip(loaded_bases.iter())
                        .map(|(path, partial)| ConfigLayerInput {
                            partial: partial.clone(),
                            kind: LayerKind::Base,
                            path: Some(path.as_path()),
                        })
                        .collect();
                    layer_inputs.push(ConfigLayerInput {
                        partial: next_top.clone(),
                        kind: LayerKind::Top,
                        path: Some(config_path.as_path()),
                    });
                    let merged = match merge_user_config_layers(&layer_inputs) {
                        Ok(m) => m,
                        Err(err) => {
                            let err_path = err
                                .file_path()
                                .map(|p| p.display().to_string())
                                .unwrap_or_else(|| path_str.clone());
                            client.send_error_response(
                                req_id,
                                ErrorResponse {
                                    message: format!("cannot save config: {err}"),
                                    code: ErrorCode::ConfigInvalid as i32,
                                    path: err_path,
                                    ..Default::default()
                                },
                            );
                            return;
                        }
                    };

                    self.config_write_seq.fetch_add(1, Ordering::AcqRel);
                    let save_res = next_top.save_atomic(&config_path);
                    self.config_write_seq.fetch_add(1, Ordering::AcqRel);
                    if let Err(err) = save_res {
                        let code = match err {
                            ConfigError::Io { .. } => ErrorCode::ConfigWriteFailed,
                            _ => ErrorCode::ConfigInvalid,
                        };
                        client.send_error_response(
                            req_id,
                            ErrorResponse {
                                message: format!("failed to write config: {err}"),
                                code: code as i32,
                                path: path_str,
                                ..Default::default()
                            },
                        );
                        return;
                    }

                    // Drop any runtime override for this PC so effective source becomes
                    // `config` (or falls back to `base` / `default` on `reset`).
                    self.runtime_speed_overrides.remove(&peer.fingerprint);
                    let hotkeys_or_emergency_changed = merged.config.hotkeys
                        != self.active_user_config.hotkeys
                        || merged.config.emergency != self.active_user_config.emergency;
                    self.restart_required = self.compute_restart_required(&merged.config);
                    self.active_user_config = merged.config;
                    self.active_provenance = merged.provenance;
                    self.config_file_exists = true;
                    self.base_files_exist =
                        self.base_config_paths.iter().map(|p| p.exists()).collect();
                    self.config_error = None;
                    if hotkeys_or_emergency_changed {
                        self.push_capture_config();
                    } else {
                        self.push_capture_factors();
                    }
                    self.deliver_module_configs();
                    Some(path_str)
                } else {
                    if msg.reset {
                        self.runtime_speed_overrides.remove(&peer.fingerprint);
                    } else {
                        self.runtime_speed_overrides
                            .insert(peer.fingerprint, msg.factor);
                    }
                    self.push_capture_factors();
                    None
                };

                let (effective_factor, source, source_file, cfg_factor) =
                    self.effective_factor_for(&peer.fingerprint, &peer.name);
                client.send_response(DaemonResponse {
                    request_id: req_id,
                    result: Some(daemon_response::Result::SetPointerSpeed(
                        SetPointerSpeedResponse {
                            peer_name: peer.name,
                            peer_fingerprint: peer.fingerprint.to_hex(),
                            effective_factor,
                            source: source as i32,
                            source_file,
                            config_factor: cfg_factor.unwrap_or(1.0),
                            has_config_factor: cfg_factor.is_some(),
                            saved: saved_path.is_some(),
                            saved_path: saved_path.unwrap_or_default(),
                        },
                    )),
                });
            }
            client_message::Kind::RegisterModule(msg) => {
                let peers = self.collect_module_peers(&msg.name);
                let focus = focus_to_proto(&self.current_focus);
                match self.module_registry.register(
                    &client,
                    msg.name,
                    msg.protocol_version,
                    msg.max_blob_bytes,
                    &self.local_name,
                    self.local_fingerprint,
                    focus,
                    peers,
                    &self.active_user_config,
                    &self.active_provenance,
                ) {
                    Ok(resp) => {
                        client.send_response(DaemonResponse {
                            request_id: req_id,
                            result: Some(daemon_response::Result::RegisterModule(resp)),
                        });
                        self.sync_local_modules_presence();
                    }
                    Err(err) => {
                        client.send_response(module_err_resp(req_id, err));
                    }
                }
            }
            client_message::Kind::ReportModuleConfigErrors(msg) => {
                match self.module_registry.report_config_errors(
                    client.id(),
                    msg.generation,
                    msg.errors,
                ) {
                    Ok(()) => client.send_response(ok_resp(req_id)),
                    Err(err) => {
                        client.send_response(module_err_resp(req_id, err));
                    }
                }
            }
            client_message::Kind::ReplyModuleConfigValidation(msg) => {
                match self.module_registry.reply_config_validation(
                    client.id(),
                    msg.validation_id,
                    msg.errors,
                ) {
                    Ok(()) => client.send_response(ok_resp(req_id)),
                    Err(err) => {
                        client.send_response(module_err_resp(req_id, err));
                    }
                }
            }
            client_message::Kind::CheckModuleConfigs(msg) => {
                let now = self.clock.now();
                self.module_registry
                    .start_config_check(&client, req_id, msg.sections, now);
            }
            client_message::Kind::ModuleSendMessage(msg) => {
                match self.module_registry.handle_send_message(
                    client.id(),
                    &msg.peer_fingerprint,
                    msg.payload,
                    &self.net_node,
                ) {
                    Ok(()) => client.send_response(ok_resp(req_id)),
                    Err(err) => {
                        client.send_response(module_err_resp(req_id, err));
                    }
                }
            }
            client_message::Kind::ModuleStartBlob(msg) => {
                match self.module_registry.handle_start_blob(
                    client.id(),
                    &msg.peer_fingerprint,
                    msg.total_bytes,
                    &self.net_node,
                ) {
                    Ok(resp) => {
                        client.send_response(DaemonResponse {
                            request_id: req_id,
                            result: Some(daemon_response::Result::ModuleStartBlob(resp)),
                        });
                    }
                    Err(err) => {
                        client.send_response(module_err_resp(req_id, err));
                    }
                }
            }
            client_message::Kind::ModuleSendBlobChunk(msg) => {
                let trust_peers = self.net_node.trusted_peers();
                match self.module_registry.handle_send_blob_chunk(
                    client.id(),
                    msg.transfer_id,
                    msg.offset,
                    &msg.data,
                    &self.net_node,
                    |fp| {
                        trust_peers
                            .iter()
                            .find(|p| &p.fingerprint == fp)
                            .map(|p| p.name.clone())
                            .unwrap_or_else(|| fp.to_hex())
                    },
                ) {
                    Ok(()) => client.send_response(ok_resp(req_id)),
                    Err(err) => {
                        client.send_response(module_err_resp(req_id, err));
                    }
                }
            }
            client_message::Kind::ModuleCancelBlob(msg) => {
                let trust_peers = self.net_node.trusted_peers();
                match self.module_registry.handle_cancel_blob(
                    client.id(),
                    msg.transfer_id,
                    &msg.reason,
                    &self.net_node,
                    |fp| {
                        trust_peers
                            .iter()
                            .find(|p| &p.fingerprint == fp)
                            .map(|p| p.name.clone())
                            .unwrap_or_else(|| fp.to_hex())
                    },
                ) {
                    Ok(()) => client.send_response(ok_resp(req_id)),
                    Err(err) => {
                        client.send_response(module_err_resp(req_id, err));
                    }
                }
            }
            client_message::Kind::ModuleEmitNotice(msg) => {
                let trust_peers = self.net_node.trusted_peers();
                match self.module_registry.build_notice_event(
                    client.id(),
                    &msg.event_kind,
                    msg.severity,
                    &msg.peer_fingerprint,
                    &msg.reason,
                    |fp| {
                        trust_peers
                            .iter()
                            .find(|p| &p.fingerprint == fp)
                            .map(|p| p.name.clone())
                            .unwrap_or_else(|| fp.to_hex())
                    },
                ) {
                    Ok(ev) => {
                        client.send_response(ok_resp(req_id));
                        self.broadcast_event(&ev);
                    }
                    Err(err) => {
                        client.send_response(module_err_resp(req_id, err));
                    }
                }
            }
            client_message::Kind::SetModuleConfig(msg) => {
                if let Err(err) = ModuleRegistry::validate_name(&msg.module_name) {
                    client.send_response(module_err_resp(req_id, err));
                    return;
                }
                let Some(config_path) = self.config_path.clone() else {
                    client.send_error_response(
                        req_id,
                        ErrorResponse {
                            message: "cannot save config: daemon was started without a resolvable config.ctmt path".to_string(),
                            code: ErrorCode::ConfigPathUnavailable as i32,
                            ..Default::default()
                        },
                    );
                    return;
                };
                let path_str = config_path.display().to_string();
                let mut next_top = match PartialUserConfig::load_optional(&config_path) {
                    Ok(maybe) => maybe.unwrap_or_default(),
                    Err(err) => {
                        let code = match err {
                            ConfigError::Io { .. } => ErrorCode::ConfigWriteFailed,
                            _ => ErrorCode::ConfigInvalid,
                        };
                        client.send_error_response(
                            req_id,
                            ErrorResponse {
                                message: format!("cannot save config: {err}"),
                                code: code as i32,
                                path: path_str,
                                ..Default::default()
                            },
                        );
                        return;
                    }
                };
                if let Err(err) = next_top.set_module_section(&msg.module_name, &msg.raw_cotomet) {
                    client.send_error_response(
                        req_id,
                        ErrorResponse {
                            message: format!("cannot save config: {err}"),
                            code: ErrorCode::ConfigInvalid as i32,
                            path: path_str,
                            ..Default::default()
                        },
                    );
                    return;
                }
                let mut loaded_bases = Vec::with_capacity(self.base_config_paths.len());
                for base_path in &self.base_config_paths {
                    match PartialUserConfig::load_required(base_path) {
                        Ok(partial) => loaded_bases.push(partial),
                        Err(err) => {
                            let code = match err {
                                ConfigError::Io { .. } => ErrorCode::ConfigWriteFailed,
                                _ => ErrorCode::ConfigInvalid,
                            };
                            client.send_error_response(
                                req_id,
                                ErrorResponse {
                                    message: format!("cannot save config: {err}"),
                                    code: code as i32,
                                    path: base_path.display().to_string(),
                                    ..Default::default()
                                },
                            );
                            return;
                        }
                    }
                }
                let mut layer_inputs: Vec<ConfigLayerInput<'_>> = self
                    .base_config_paths
                    .iter()
                    .zip(loaded_bases.iter())
                    .map(|(path, partial)| ConfigLayerInput {
                        partial: partial.clone(),
                        kind: LayerKind::Base,
                        path: Some(path.as_path()),
                    })
                    .collect();
                layer_inputs.push(ConfigLayerInput {
                    partial: next_top.clone(),
                    kind: LayerKind::Top,
                    path: Some(config_path.as_path()),
                });
                let merged = match merge_user_config_layers(&layer_inputs) {
                    Ok(m) => m,
                    Err(err) => {
                        let err_path = err
                            .file_path()
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|| path_str.clone());
                        client.send_error_response(
                            req_id,
                            ErrorResponse {
                                message: format!("cannot save config: {err}"),
                                code: ErrorCode::ConfigInvalid as i32,
                                path: err_path,
                                ..Default::default()
                            },
                        );
                        return;
                    }
                };

                self.config_write_seq.fetch_add(1, Ordering::AcqRel);
                let save_res = next_top.save_atomic(&config_path);
                self.config_write_seq.fetch_add(1, Ordering::AcqRel);
                if let Err(err) = save_res {
                    let code = match err {
                        ConfigError::Io { .. } => ErrorCode::ConfigWriteFailed,
                        _ => ErrorCode::ConfigInvalid,
                    };
                    client.send_error_response(
                        req_id,
                        ErrorResponse {
                            message: format!("failed to write config: {err}"),
                            code: code as i32,
                            path: path_str,
                            ..Default::default()
                        },
                    );
                    return;
                }

                self.restart_required = self.compute_restart_required(&merged.config);
                self.active_user_config = merged.config;
                self.active_provenance = merged.provenance;
                self.config_file_exists = true;
                self.base_files_exist = self.base_config_paths.iter().map(|p| p.exists()).collect();
                self.config_error = None;
                self.deliver_module_configs();
                client.send_response(DaemonResponse {
                    request_id: req_id,
                    result: Some(daemon_response::Result::SetModuleConfig(
                        SetModuleConfigResponse {
                            saved_path: path_str,
                        },
                    )),
                });
            }
            client_message::Kind::GetRemapRules(_) => {
                let (rules_path, rules) = self.current_primary_rules();
                client.send_response(DaemonResponse {
                    request_id: req_id,
                    result: Some(daemon_response::Result::GetRemapRules(
                        GetRemapRulesResponse {
                            rules_path,
                            paused: self.remap_paused,
                            rules,
                        },
                    )),
                });
            }
            client_message::Kind::SetRemapRules(msg) => {
                let Some(rules_path) = self
                    .active_user_config
                    .primary_rules_path(self.config_path.as_deref())
                else {
                    client.send_error_response(
                        req_id,
                        ErrorResponse {
                            message:
                                "cannot save remap rules: daemon has no resolvable rules file path"
                                    .to_string(),
                            code: ErrorCode::ConfigPathUnavailable as i32,
                            ..Default::default()
                        },
                    );
                    return;
                };
                let path_str = rules_path.display().to_string();
                let ruleset = match proto_to_ruleset(&msg.rules) {
                    Ok(rs) => rs,
                    Err(err) => {
                        client.send_error_response(
                            req_id,
                            ErrorResponse {
                                message: format!("invalid remap rules: {err}"),
                                code: ErrorCode::ConfigInvalid as i32,
                                path: path_str,
                                ..Default::default()
                            },
                        );
                        return;
                    }
                };

                self.rules_write_seq.fetch_add(1, Ordering::AcqRel);
                let write_res = write_rules_file(&rules_path, &ruleset);
                self.rules_write_seq.fetch_add(1, Ordering::AcqRel);
                if let Err(err) = write_res {
                    let code = match err {
                        ConfigError::Io { .. } => ErrorCode::ConfigWriteFailed,
                        _ => ErrorCode::ConfigInvalid,
                    };
                    client.send_error_response(
                        req_id,
                        ErrorResponse {
                            message: format!("failed to write remap rules: {err}"),
                            code: code as i32,
                            path: path_str,
                            ..Default::default()
                        },
                    );
                    return;
                }

                self.reload_remap_chains();
                let canonical_rules = ruleset_to_proto(&ruleset);
                self.broadcast_event(&IpcEvent {
                    kind: Some(ipc_event::Kind::RemapRulesChanged(RemapRulesChangedEvent {
                        rules_path: path_str.clone(),
                        paused: self.remap_paused,
                        rules: canonical_rules.clone(),
                    })),
                });
                client.send_response(DaemonResponse {
                    request_id: req_id,
                    result: Some(daemon_response::Result::SetRemapRules(
                        SetRemapRulesResponse {
                            saved_path: path_str,
                            paused: self.remap_paused,
                            rules: canonical_rules,
                        },
                    )),
                });
            }
            client_message::Kind::SetRemapPaused(msg) => {
                self.remap_paused = msg.paused;
                self.capture_ctrl
                    .remap_paused
                    .store(msg.paused, Ordering::Release);
                self.capture_ctrl.dirty.store(true, Ordering::Release);
                let _ = self.emit_tx.send(EmitCmd::SetRemapPaused(msg.paused));
                self.broadcast_remap_rules_changed();
                client.send_response(DaemonResponse {
                    request_id: req_id,
                    result: Some(daemon_response::Result::SetRemapPaused(
                        SetRemapPausedResponse {
                            paused: self.remap_paused,
                        },
                    )),
                });
            }
            client_message::Kind::InjectKeyChord(msg) => {
                if msg.keys.is_empty() || msg.keys.len() > MAX_INJECT_KEY_CHORD_LEN {
                    client.send_error_response(
                        req_id,
                        ErrorResponse {
                            message: format!(
                                "key chord must contain between 1 and {MAX_INJECT_KEY_CHORD_LEN} keys"
                            ),
                            code: ErrorCode::ConfigInvalid as i32,
                            ..Default::default()
                        },
                    );
                    return;
                }

                // Resolve all key names before emitting anything; never log key names.
                let mut codes = Vec::with_capacity(msg.keys.len());
                for (idx, name) in msg.keys.iter().enumerate() {
                    match KeyCode::from_name(name) {
                        Some(code) => codes.push(code),
                        None => {
                            client.send_error_response(
                                req_id,
                                ErrorResponse {
                                    message: format!("unknown key name at index {idx}"),
                                    code: ErrorCode::ConfigInvalid as i32,
                                    ..Default::default()
                                },
                            );
                            return;
                        }
                    }
                }

                for &code in &codes {
                    let _ = self.emit_tx.send(EmitCmd::LocalInject(Event::Key {
                        code,
                        state: KeyState::Press,
                    }));
                }
                for &code in codes.iter().rev() {
                    let _ = self.emit_tx.send(EmitCmd::LocalInject(Event::Key {
                        code,
                        state: KeyState::Release,
                    }));
                }
                client.send_response(ok_resp(req_id));
            }
        }
    }

    fn request_return_to_local(
        &mut self,
        reason: FocusReturnReason,
        detail: String,
        release_hint: Option<ReleaseCursorHint>,
        ack: Option<(u64, ClientHandle)>,
    ) {
        let centered_cursor = matches!(release_hint, Some(ReleaseCursorHint::Center));
        let change_reason = return_reason_to_change_reason(reason);
        self.request_capture_focus_with_hints(
            FocusTarget::Local,
            None,
            release_hint,
            Some(FocusReturnInfo {
                reason,
                detail: detail.clone(),
                centered_cursor,
            }),
            change_reason,
            detail,
            ack,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn request_capture_focus_with_hints(
        &mut self,
        target: FocusTarget,
        entry_hint: Option<(Edge, f64)>,
        release_hint: Option<ReleaseCursorHint>,
        return_info: Option<FocusReturnInfo>,
        reason: FocusChangeReason,
        detail: String,
        ack: Option<(u64, ClientHandle)>,
    ) {
        if matches!(target, FocusTarget::Remote { .. }) {
            // Ensure `routes.connected_fps` matches `NetNode` immediately even
            // when `NetEvent::PeerConnected` is still queued from `net_fwd`.
            self.refresh_capture_routes();
        }
        let mut guard = self.capture_ctrl.state.lock().unwrap();
        guard.desired_seq += 1;
        let seq = guard.desired_seq;
        guard.desired_focus = target;
        guard.desired_reason = reason;
        guard.desired_detail = detail;
        guard.entry_hint = entry_hint;
        guard.release_hint = release_hint;
        guard.return_info = return_info.map(|info| (seq, info));
        if let Some((_, prev_req, prev_client)) = guard.pending_client_ack.take() {
            prev_client.send_response(error_resp(prev_req, "superseded by newer focus request"));
        }
        if let Some((req_id, client)) = ack {
            guard.pending_client_ack = Some((seq, req_id, client));
        }
        drop(guard);
        self.capture_ctrl.dirty.store(true, Ordering::Release);
    }

    fn emit_return_telemetry(
        &mut self,
        from_peer_fp: &Fingerprint,
        from_peer_name: &str,
        info: &FocusReturnInfo,
    ) {
        let label = focus_return_reason_label(info.reason);
        if info.detail.is_empty() {
            self.logger.log(&format!(
                "omniput-core: focus returned home from `{from_peer_name}` ({label})"
            ));
        } else {
            self.logger.log(&format!(
                "omniput-core: focus returned home from `{from_peer_name}` ({label}): {}",
                info.detail
            ));
        }
        self.broadcast_event(&IpcEvent {
            kind: Some(ipc_event::Kind::FocusReturned(FocusReturnedEvent {
                from_peer_name: from_peer_name.to_string(),
                from_peer_fingerprint: from_peer_fp.to_hex(),
                reason: info.reason as i32,
                detail: info.detail.clone(),
                centered_cursor: info.centered_cursor,
            })),
        });
    }

    fn push_pending_controlled_input(&mut self, event: Event) {
        while self.pending_controlled_inputs.len() >= MAX_PENDING_CONTROLLED_INPUTS {
            self.pending_controlled_inputs.remove(0);
        }
        self.pending_controlled_inputs.push(event);
    }

    fn prune_expired_pre_enter_inputs(&mut self, now: BootTime) {
        while let Some(front) = self.pre_enter_inputs.front() {
            if now.saturating_duration_since(front.received_at) > PRE_ENTER_TTL {
                self.pre_enter_inputs.pop_front();
            } else {
                break;
            }
        }
    }

    fn buffer_pre_enter_input(
        &mut self,
        peer: Fingerprint,
        focus_seq: u64,
        event: Event,
        now: BootTime,
    ) {
        self.prune_expired_pre_enter_inputs(now);
        while self.pre_enter_inputs.len() >= MAX_PRE_ENTER_INPUTS {
            self.pre_enter_inputs.pop_front();
        }
        self.pre_enter_inputs.push_back(PreEnterInput {
            peer,
            focus_seq,
            event,
            received_at: now,
        });
    }

    fn finish_control_shutdown(&mut self) {
        if let Some(pending) = self.pending_measure.take() {
            pending
                .client
                .send_response(error_resp(pending.req_id, "daemon shutting down"));
        }
        self.stop_active_local_measure();
        if let FocusTarget::Remote { peer_fp, peer_name } = self.current_focus.clone() {
            self.current_focus = FocusTarget::Local;
            self.emit_return_telemetry(
                &peer_fp,
                &peer_name,
                &FocusReturnInfo {
                    reason: FocusReturnReason::DaemonShutdown,
                    detail: "daemon shutting down".to_string(),
                    centered_cursor: true,
                },
            );
            let from = self.peer_endpoint(peer_fp);
            let to = self.local_endpoint();
            self.broadcast_focus_changed(
                from,
                to,
                FocusChangeReason::DaemonShutdown,
                "daemon shutting down".to_string(),
            );
        }
        self.broadcast_event(&IpcEvent {
            kind: Some(ipc_event::Kind::DaemonStopping(DaemonStoppingEvent {})),
        });
        let _ = self.emit_tx.send(EmitCmd::Shutdown);
    }

    fn handle_capture_controlled_ready(&mut self, seq: u64) {
        if let Some((expected_seq, placement)) = self.pending_controlled_place
            && seq == expected_seq
        {
            self.pending_controlled_place = None;
            let cmd = match placement {
                PendingControlledPlace::Edge { edge, position } => {
                    EmitCmd::PlaceCursor { edge, position }
                }
                PendingControlledPlace::Center => EmitCmd::CenterCursor,
            };
            let _ = self.emit_tx.send(cmd);
            for ev in self.pending_controlled_inputs.drain(..) {
                let _ = self.emit_tx.send(EmitCmd::Input(ev));
            }
        }
    }

    fn enter_controlled_mode(
        &mut self,
        peer: Fingerprint,
        focus_seq: u64,
        exit_edge: Option<Edge>,
        position: f64,
    ) {
        let now = self.clock.now();
        self.prune_expired_pre_enter_inputs(now);
        if self.controlled_by.is_some_and(|p| p != peer)
            || self.active_remote_sender.is_some_and(|p| p != peer)
        {
            let _ = self.emit_tx.send(EmitCmd::ReleaseAll);
        }
        self.controlled_by = Some(peer);
        self.controlled_focus_seq = focus_seq;
        self.active_remote_sender = Some(peer);
        self.pending_controlled_inputs.clear();
        let _ = self.emit_tx.send(EmitCmd::SetControlled(true));
        let from = self.peer_endpoint(peer);
        let to = self.local_endpoint();
        self.broadcast_focus_changed(
            from,
            to,
            FocusChangeReason::RemoteEnter,
            "peer entered control of this PC".to_string(),
        );

        let entry_edge = exit_edge.map(Edge::opposite);
        self.capture_ctrl.controlled.store(true, Ordering::Release);
        {
            let mut guard = self.capture_ctrl.state.lock().unwrap();
            guard.desired_seq += 1;
            guard.desired_focus = FocusTarget::Local;
            guard.entry_hint = None;
            guard.release_hint = None;
            guard.return_info = None;
            if let Some((_, prev_req, prev_client)) = guard.pending_client_ack.take() {
                prev_client.send_response(error_resp(
                    prev_req,
                    "superseded by incoming remote control",
                ));
            }
            self.controlled_seq += 1;
            guard.controlled_seq = self.controlled_seq;
            guard.controlled_entry_edge = entry_edge;
        }
        self.capture_ctrl.dirty.store(true, Ordering::Release);

        let placement = match entry_edge {
            Some(edge) => PendingControlledPlace::Edge { edge, position },
            None => PendingControlledPlace::Center,
        };
        self.pending_controlled_place = Some((self.controlled_seq, placement));

        // Deliver or queue any early UDP input events that arrived immediately
        // ahead of this FocusEnter for the same `(peer, focus_seq)`.
        let mut flushed = Vec::new();
        let mut remaining = VecDeque::with_capacity(self.pre_enter_inputs.len());
        while let Some(item) = self.pre_enter_inputs.pop_front() {
            if item.peer == peer && (focus_seq == 0 || item.focus_seq == focus_seq) {
                flushed.push(item.event);
            } else if !(item.peer == peer && focus_seq > 0 && item.focus_seq < focus_seq) {
                remaining.push_back(item);
            }
        }
        self.pre_enter_inputs = remaining;
        if self.pending_controlled_place.is_some() {
            for ev in flushed {
                self.push_pending_controlled_input(ev);
            }
        } else {
            for ev in flushed {
                let _ = self.emit_tx.send(EmitCmd::Input(ev));
            }
        }
    }

    fn exit_controlled_mode(&mut self) {
        let prev_peer_for_event = self.controlled_by;
        if let Some(prev_peer) = self.controlled_by
            && self.controlled_focus_seq > 0
        {
            let prev_ended = self
                .last_ended_focus_seq
                .get(&prev_peer)
                .copied()
                .unwrap_or(0);
            if self.controlled_focus_seq > prev_ended {
                self.last_ended_focus_seq
                    .insert(prev_peer, self.controlled_focus_seq);
            }
            let ended_seq = self.controlled_focus_seq;
            self.pre_enter_inputs
                .retain(|e| !(e.peer == prev_peer && e.focus_seq <= ended_seq));
        }
        self.controlled_by = None;
        self.controlled_focus_seq = 0;
        self.pending_controlled_place = None;
        self.pending_controlled_inputs.clear();
        self.active_remote_sender = None;
        let _ = self.emit_tx.send(EmitCmd::SetControlled(false));
        let _ = self.emit_tx.send(EmitCmd::ReleaseAll);

        self.capture_ctrl.controlled.store(false, Ordering::Release);
        {
            let mut guard = self.capture_ctrl.state.lock().unwrap();
            self.controlled_seq += 1;
            guard.controlled_seq = self.controlled_seq;
            guard.controlled_entry_edge = None;
        }
        if let Some(prev_peer) = prev_peer_for_event {
            let from = self.local_endpoint();
            let to = self.peer_endpoint(prev_peer);
            self.broadcast_focus_changed(
                from,
                to,
                FocusChangeReason::RemoteLeave,
                "peer left control of this PC".to_string(),
            );
        }
        self.capture_ctrl.dirty.store(true, Ordering::Release);
    }

    fn active_remote_focus_matches(&self, peer: Fingerprint) -> bool {
        let g = self.capture_ctrl.state.lock().unwrap();
        let active_matches = g.active_grab_fp == Some(peer);
        let switching_elsewhere = matches!(
            &g.desired_focus,
            FocusTarget::Remote { peer_fp, .. } if *peer_fp != peer
        );
        active_matches && !switching_elsewhere
    }

    fn focus_targets_peer(&self, peer: Fingerprint) -> bool {
        if self.active_remote_focus_matches(peer) {
            return true;
        }
        let g = self.capture_ctrl.state.lock().unwrap();
        matches!(
            &g.desired_focus,
            FocusTarget::Remote { peer_fp, .. } if *peer_fp == peer
        )
    }

    fn handle_edge_reached(&mut self, peer: Fingerprint, edge: Edge, position: f64) {
        if !self.active_remote_focus_matches(peer) {
            return;
        }
        let peer_name = match &self.current_focus {
            FocusTarget::Remote { peer_fp, peer_name } if *peer_fp == peer => peer_name.clone(),
            _ => self.peer_name_for_fp(&peer),
        };
        let dir = edge_to_dir(edge);
        let Some(neighbor_name) = self
            .managed_state
            .neighbor_on(&peer_name, dir)
            .map(str::to_string)
        else {
            // Unlinked outer edge: ignore.
            return;
        };

        if neighbor_name == self.local_name {
            let return_edge = edge.opposite();
            self.request_return_to_local(
                FocusReturnReason::EdgeCrossing,
                String::new(),
                Some(ReleaseCursorHint::Edge {
                    edge: return_edge,
                    position,
                }),
                None,
            );
            return;
        }

        let connected_matches: Vec<_> = self
            .net_node
            .trusted_peers()
            .into_iter()
            .filter(|p| p.name == neighbor_name && self.net_node.is_peer_connected(&p.fingerprint))
            .collect();
        if connected_matches.len() != 1 {
            return;
        }
        let next_peer = connected_matches.into_iter().next().unwrap();
        if next_peer.fingerprint != peer {
            self.request_capture_focus_with_hints(
                FocusTarget::Remote {
                    peer_fp: next_peer.fingerprint,
                    peer_name: next_peer.name,
                },
                Some((edge, position)),
                None,
                None,
                FocusChangeReason::EdgeCrossing,
                "crossed screen edge".to_string(),
                None,
            );
        }
    }

    fn refresh_capture_routes(&self) {
        let mut connected_by_name: HashMap<String, Fingerprint> = HashMap::new();
        let mut ambiguous_names: HashSet<String> = HashSet::new();
        let mut connected_fps = HashSet::new();
        for peer in self.net_node.trusted_peers() {
            if self.net_node.is_peer_connected(&peer.fingerprint) {
                connected_fps.insert(peer.fingerprint);
                if peer.name == self.local_name || connected_by_name.contains_key(&peer.name) {
                    ambiguous_names.insert(peer.name.clone());
                } else {
                    connected_by_name.insert(peer.name.clone(), peer.fingerprint);
                }
            }
        }
        for name in &ambiguous_names {
            connected_by_name.remove(name);
        }
        let mut guard = self.capture_ctrl.state.lock().unwrap();
        guard.routes = CaptureRoutes {
            local_name: self.local_name.clone(),
            layout: self.managed_state.clone(),
            connected_by_name,
            ambiguous_names,
            connected_fps,
        };
        guard.peer_factors = self.compute_peer_factors();
        guard.sync_active_factor(&self.capture_ctrl.active_factor);
        drop(guard);
        self.capture_ctrl.dirty.store(true, Ordering::Release);
    }

    fn origin_to_proto(&self, origin: &ValueOrigin) -> (ConfigValueSource, String) {
        match origin {
            ValueOrigin::Default => (ConfigValueSource::Default, String::new()),
            ValueOrigin::Base(p) => (ConfigValueSource::Base, p.display().to_string()),
            ValueOrigin::Top(Some(p)) => (ConfigValueSource::Config, p.display().to_string()),
            ValueOrigin::Top(None) => (
                ConfigValueSource::Config,
                self.config_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
            ),
        }
    }

    fn effective_factor_for(
        &self,
        fp: &Fingerprint,
        name: &str,
    ) -> (f64, ConfigValueSource, String, Option<f64>) {
        let cfg_factor = self.active_user_config.pointer.speed_for(name);
        if let Some(&runtime_factor) = self.runtime_speed_overrides.get(fp) {
            return (
                runtime_factor,
                ConfigValueSource::Runtime,
                String::new(),
                cfg_factor,
            );
        }
        if let Some(f) = cfg_factor {
            let origin = self.active_provenance.pointer_speed_origin(name);
            let (source, source_file) = match origin {
                ValueOrigin::Default => (
                    ConfigValueSource::Config,
                    self.config_path
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default(),
                ),
                other => self.origin_to_proto(other),
            };
            return (f, source, source_file, Some(f));
        }
        (1.0, ConfigValueSource::Default, String::new(), None)
    }

    fn compute_peer_factors(&self) -> HashMap<Fingerprint, f64> {
        self.net_node
            .trusted_peers()
            .into_iter()
            .map(|p| {
                let (factor, _, _, _) = self.effective_factor_for(&p.fingerprint, &p.name);
                (p.fingerprint, factor)
            })
            .collect()
    }

    fn push_capture_factors(&self) {
        let mut guard = self.capture_ctrl.state.lock().unwrap();
        guard.peer_factors = self.compute_peer_factors();
        guard.sync_active_factor(&self.capture_ctrl.active_factor);
        drop(guard);
        self.capture_ctrl.dirty.store(true, Ordering::Release);
    }

    fn push_capture_config(&self) {
        self.capture_ctrl
            .emergency_handle
            .set(&self.active_user_config.emergency);
        let mut guard = self.capture_ctrl.state.lock().unwrap();
        guard.config_gen = guard.config_gen.wrapping_add(1);
        guard.hotkeys = self.active_user_config.hotkeys.clone();
        guard.peer_factors = self.compute_peer_factors();
        guard.sync_active_factor(&self.capture_ctrl.active_factor);
        drop(guard);
        self.capture_ctrl.dirty.store(true, Ordering::Release);
    }

    fn compute_restart_required(&self, next_cfg: &UserConfig) -> Vec<String> {
        let mut restart_required = Vec::new();
        if !self.name_overridden
            && next_cfg.device_name != self.startup_user_config.device_name
            && next_cfg.effective_device_name() != self.local_name
        {
            restart_required.push("device_name".to_string());
        }
        if !self.listen_overridden && next_cfg.listen_addr != self.startup_user_config.listen_addr {
            let parsed_next = next_cfg.parsed_listen_addr().ok().flatten();
            if parsed_next != Some(self.local_addr) {
                restart_required.push("listen_addr".to_string());
            }
        }
        restart_required
    }

    fn current_primary_rules(&self) -> (String, Vec<ipc::RemapRule>) {
        let Some(path) = self
            .active_user_config
            .primary_rules_path(self.config_path.as_deref())
        else {
            return (String::new(), Vec::new());
        };
        let path_str = path.display().to_string();
        let rules = match load_rules_file_optional(&path) {
            Ok(Some(rs)) => ruleset_to_proto(&rs),
            Ok(None) => Vec::new(),
            Err(err) => {
                self.logger.log(&format!(
                    "omniput-core: could not load primary rule file `{path_str}`: {err}"
                ));
                Vec::new()
            }
        };
        (path_str, rules)
    }

    fn reload_remap_chains(&mut self) {
        let built = load_all_stage_chains_with_logger(
            &self.local_name,
            &self.active_user_config,
            self.config_path.as_deref(),
            &self.logger,
        );
        let _ = self.source_chain_tx.send(SourceChainUpdate {
            source_rules: built.source_rules,
            source_per_target: built.source_per_target,
            local_chain: built.local_chain,
            local_remap_keys: built.local_remap_keys,
        });
        self.capture_ctrl
            .chains_dirty
            .store(true, Ordering::Release);
        self.capture_ctrl.dirty.store(true, Ordering::Release);
        let _ = self
            .emit_tx
            .send(EmitCmd::UpdateTargetChain(built.target_chain));
    }

    fn refresh_rules_watcher(&mut self) {
        let next_paths = self
            .active_user_config
            .effective_rule_files(self.config_path.as_deref());
        if next_paths == self.watched_rule_files {
            return;
        }
        self.rules_watcher = None;
        if !next_paths.is_empty() {
            match ConfigWatcherHandle::spawn_rules(
                next_paths.clone(),
                self.core_tx.clone(),
                Arc::clone(&self.rules_write_seq),
                self.logger.clone(),
            ) {
                Ok(w) => self.rules_watcher = Some(w),
                Err(err) => {
                    self.logger.log(&format!(
                        "omniput-core: could not update rules file watcher: {err}"
                    ));
                }
            }
        }
        self.watched_rule_files = next_paths;
    }

    fn broadcast_remap_rules_changed(&mut self) {
        let (rules_path, rules) = self.current_primary_rules();
        self.broadcast_event(&IpcEvent {
            kind: Some(ipc_event::Kind::RemapRulesChanged(RemapRulesChangedEvent {
                rules_path,
                paused: self.remap_paused,
                rules,
            })),
        });
    }

    fn handle_rules_watched(&mut self, changed_path: Option<PathBuf>, write_seq: u64) {
        if write_seq != self.rules_write_seq.load(Ordering::Acquire) {
            return;
        }
        if let Some(path) = changed_path {
            self.logger.log(&format!(
                "omniput-core: reloading remap rules after change to `{}`",
                path.display()
            ));
        }
        self.reload_remap_chains();
        self.broadcast_remap_rules_changed();
    }

    fn handle_config_watched(
        &mut self,
        changed_path: Option<PathBuf>,
        write_seq: u64,
        res: Result<MergedUserConfig, ConfigError>,
    ) {
        if write_seq != self.config_write_seq.load(Ordering::Acquire) {
            return;
        }
        let default_path = self
            .config_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let file_path = changed_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| default_path.clone());

        match res {
            Ok(merged) => {
                let top_exists = self.config_path.as_ref().is_some_and(|p| p.exists());
                let base_exists: Vec<bool> =
                    self.base_config_paths.iter().map(|p| p.exists()).collect();

                if self.config_error.is_none()
                    && self.config_file_exists == top_exists
                    && self.base_files_exist == base_exists
                    && self.active_user_config == merged.config
                    && self.active_provenance == merged.provenance
                {
                    // Skip re-applying when the watcher observes our own `--save`
                    // write (already applied atomically in the IPC handler).
                    return;
                }

                // Clear runtime `pointer speed` overrides only for PCs whose
                // configured factor in the merged config actually changed.
                for p in self.net_node.trusted_peers() {
                    let old_f = self.active_user_config.pointer.speed_for(&p.name);
                    let new_f = merged.config.pointer.speed_for(&p.name);
                    if old_f != new_f {
                        self.runtime_speed_overrides.remove(&p.fingerprint);
                    }
                }

                let restart_required = self.compute_restart_required(&merged.config);
                let rule_files_changed =
                    self.active_user_config.rule_files != merged.config.rule_files;

                self.active_user_config = merged.config;
                self.active_provenance = merged.provenance;
                self.config_file_exists = top_exists;
                self.base_files_exist = base_exists;
                self.config_error = None;
                self.restart_required = restart_required.clone();

                self.push_capture_config();
                self.deliver_module_configs();
                if rule_files_changed {
                    self.refresh_rules_watcher();
                    self.reload_remap_chains();
                    self.broadcast_remap_rules_changed();
                }

                if !restart_required.is_empty() {
                    self.logger.log(&format!(
                        "omniput-core: config reloaded from `{file_path}` (restart required for: {})",
                        restart_required.join(", ")
                    ));
                }

                self.broadcast_event(&IpcEvent {
                    kind: Some(ipc_event::Kind::ConfigReloaded(ConfigReloadedEvent {
                        file_path,
                        restart_required,
                    })),
                });
            }
            Err(err) => {
                let err_path = err
                    .file_path()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| file_path.clone());
                let (line, column, has_location) = match err.location() {
                    Some((l, c)) => (l as u32, c as u32, true),
                    None => (0, 0, false),
                };
                let message = err.detail_message().replace(['\r', '\n'], " ");
                let single_line = err.to_string().replace(['\r', '\n'], " ");

                self.logger.log(&format!(
                    "omniput-core: config reload failed ({single_line}); keeping previous configuration"
                ));

                self.config_file_exists = self.config_path.as_ref().is_some_and(|p| p.exists());
                self.base_files_exist = self.base_config_paths.iter().map(|p| p.exists()).collect();
                self.config_error = Some(ConfigErrorInfo {
                    file_path: err_path.clone(),
                    line,
                    column,
                    has_location,
                    message: message.clone(),
                });

                self.broadcast_event(&IpcEvent {
                    kind: Some(ipc_event::Kind::ConfigReloadFailed(
                        ConfigReloadFailedEvent {
                            file_path: err_path,
                            line,
                            column,
                            has_location,
                            message,
                        },
                    )),
                });
            }
        }
    }

    fn build_effective_config_entries(&self) -> Vec<EffectiveConfigEntry> {
        let mut entries = Vec::new();

        let (dev_src, dev_file) = if self.name_overridden {
            (ConfigValueSource::Runtime, String::new())
        } else {
            self.origin_to_proto(&self.active_provenance.device_name)
        };
        entries.push(EffectiveConfigEntry {
            key: "device_name".to_string(),
            value: self.local_name.clone(),
            source: dev_src as i32,
            source_file: dev_file,
            source_files: Vec::new(),
        });

        let (listen_src, listen_file) = if self.listen_overridden {
            (ConfigValueSource::Runtime, String::new())
        } else {
            self.origin_to_proto(&self.active_provenance.listen_addr)
        };
        entries.push(EffectiveConfigEntry {
            key: "listen_addr".to_string(),
            value: self.local_addr.to_string(),
            source: listen_src as i32,
            source_file: listen_file,
            source_files: Vec::new(),
        });

        let format_chord = |chord: &omniput_config::Chord| -> String {
            let names: Vec<&str> = chord
                .0
                .iter()
                .map(|k| k.code().name().unwrap_or("?"))
                .collect();
            format!("({})", names.join(", "))
        };
        for (key, value, origin) in [
            (
                "hotkeys.switch_left",
                format_chord(&self.active_user_config.hotkeys.switch_left),
                &self.active_provenance.hotkeys.switch_left,
            ),
            (
                "hotkeys.switch_right",
                format_chord(&self.active_user_config.hotkeys.switch_right),
                &self.active_provenance.hotkeys.switch_right,
            ),
            (
                "hotkeys.switch_up",
                self.active_user_config
                    .hotkeys
                    .switch_up
                    .as_ref()
                    .map_or_else(|| "disabled".to_string(), format_chord),
                &self.active_provenance.hotkeys.switch_up,
            ),
            (
                "hotkeys.switch_down",
                self.active_user_config
                    .hotkeys
                    .switch_down
                    .as_ref()
                    .map_or_else(|| "disabled".to_string(), format_chord),
                &self.active_provenance.hotkeys.switch_down,
            ),
            (
                "hotkeys.home",
                format_chord(&self.active_user_config.hotkeys.home),
                &self.active_provenance.hotkeys.home,
            ),
        ] {
            let (src, file) = self.origin_to_proto(origin);
            entries.push(EffectiveConfigEntry {
                key: key.to_string(),
                value,
                source: src as i32,
                source_file: file,
                source_files: Vec::new(),
            });
        }

        for (key, value, origin) in [
            (
                "emergency.key",
                self.active_user_config
                    .emergency
                    .key
                    .code()
                    .name()
                    .unwrap_or("?")
                    .to_string(),
                &self.active_provenance.emergency.key,
            ),
            (
                "emergency.count",
                self.active_user_config.emergency.count.to_string(),
                &self.active_provenance.emergency.count,
            ),
            (
                "emergency.window_ms",
                self.active_user_config.emergency.window_ms.to_string(),
                &self.active_provenance.emergency.window_ms,
            ),
        ] {
            let (src, file) = self.origin_to_proto(origin);
            entries.push(EffectiveConfigEntry {
                key: key.to_string(),
                value,
                source: src as i32,
                source_file: file,
                source_files: Vec::new(),
            });
        }

        // Collect all PCs that have a configured or runtime pointer speed factor.
        let mut speed_entries: BTreeMap<String, (f64, ConfigValueSource, String)> = BTreeMap::new();
        for (pc_name, &factor) in &self.active_user_config.pointer.speed {
            let origin = self.active_provenance.pointer_speed_origin(pc_name);
            let (src, file) = match origin {
                ValueOrigin::Default => (
                    ConfigValueSource::Config,
                    self.config_path
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default(),
                ),
                other => self.origin_to_proto(other),
            };
            speed_entries.insert(pc_name.clone(), (factor, src, file));
        }
        for p in self.net_node.trusted_peers() {
            if let Some(&runtime_factor) = self.runtime_speed_overrides.get(&p.fingerprint) {
                let existing_keys: Vec<String> = speed_entries
                    .keys()
                    .filter(|k| k.eq_ignore_ascii_case(&p.name))
                    .cloned()
                    .collect();
                for k in existing_keys {
                    speed_entries.remove(&k);
                }
                speed_entries.insert(
                    p.name,
                    (runtime_factor, ConfigValueSource::Runtime, String::new()),
                );
            }
        }
        for (pc_name, (factor, src, file)) in speed_entries {
            entries.push(EffectiveConfigEntry {
                key: format!("pointer.speed.{pc_name}"),
                value: format!("{factor:.2}x"),
                source: src as i32,
                source_file: file,
                source_files: Vec::new(),
            });
        }

        if self.active_user_config.rule_files.is_empty() {
            entries.push(EffectiveConfigEntry {
                key: "rule_files".to_string(),
                value: "none".to_string(),
                source: ConfigValueSource::Default as i32,
                source_file: String::new(),
                source_files: Vec::new(),
            });
        } else {
            let value = self
                .active_user_config
                .rule_files
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            let mut source_files = Vec::new();
            let mut has_top = false;
            for origin in &self.active_provenance.rule_files_layers {
                let (src, file) = self.origin_to_proto(origin);
                if src == ConfigValueSource::Config {
                    has_top = true;
                }
                if !file.is_empty() && !source_files.contains(&file) {
                    source_files.push(file);
                }
            }
            let source = if has_top || source_files.is_empty() {
                ConfigValueSource::Config
            } else {
                ConfigValueSource::Base
            };
            let source_file = source_files.last().cloned().unwrap_or_default();
            entries.push(EffectiveConfigEntry {
                key: "rule_files".to_string(),
                value,
                source: source as i32,
                source_file,
                source_files,
            });
        }

        entries
    }

    fn build_config_status(&self) -> ConfigStatusInfo {
        let base_layers = self
            .base_config_paths
            .iter()
            .zip(self.base_files_exist.iter())
            .map(|(p, &exists)| ConfigLayerInfo {
                file_path: p.display().to_string(),
                file_exists: exists,
            })
            .collect();
        ConfigStatusInfo {
            file_path: self
                .config_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            file_exists: self.config_file_exists,
            state: if self.config_error.is_some() {
                ConfigLoadState::Error as i32
            } else {
                ConfigLoadState::Loaded as i32
            },
            error: self.config_error.clone(),
            restart_required: self.restart_required.clone(),
            base_layers,
            effective_values: self.build_effective_config_entries(),
            unclaimed_modules: unclaimed_module_names(
                &self.active_user_config,
                &self.module_registry,
            ),
        }
    }

    fn build_status_response(&self) -> StatusResponse {
        let window_open = self.net_node.is_pairing_window_open();
        let remaining_secs = if window_open {
            self.pairing_window_deadline
                .and_then(|d| d.checked_duration_since(self.clock.now()))
                .map_or(0, |d| d.as_secs() as u32)
        } else {
            0
        };

        let (group_id, group_name) = self.managed_state.group.as_ref().map_or_else(
            || (String::new(), String::new()),
            |g| (g.id.clone(), g.name.clone()),
        );

        StatusResponse {
            local_name: self.local_name.clone(),
            local_fingerprint: self.local_fingerprint.to_hex(),
            listen_addr: self.local_addr.to_string(),
            focus: Some(focus_to_proto(&self.current_focus)),
            pairing_window_open: window_open,
            pairing_window_remaining_secs: remaining_secs,
            peers: self.collect_peer_statuses(),
            adjacencies: self
                .managed_state
                .adjacencies
                .iter()
                .map(adj_to_proto)
                .collect(),
            group_id,
            group_name,
            notices: self.notices.clone(),
            local_pointer_settings: Some(pointer_env_to_ipc(&self.local_env)),
            duplicate_warnings: self.collect_duplicate_warnings(),
            config: Some(self.build_config_status()),
            local_modules: self
                .module_registry
                .status_infos(&self.active_user_config, &self.active_provenance),
            remap_paused: self.remap_paused,
        }
    }

    fn build_list_peers_response(&self) -> ListPeersResponse {
        let trusted_peers = self.net_node.trusted_peers();
        let trusted_fps: HashSet<Fingerprint> =
            trusted_peers.iter().map(|p| p.fingerprint).collect();
        let mut discovered: Vec<DiscoveredPeerInfo> = self
            .discovered
            .values()
            .filter_map(|d| {
                let addr = d.preferred_addr()?;
                Some(DiscoveredPeerInfo {
                    name: d.device_name.clone(),
                    fingerprint: d.fingerprint.to_hex(),
                    addr: addr.to_string(),
                    trusted: trusted_fps.contains(&d.fingerprint),
                })
            })
            .collect();
        discovered.sort_by(|a, b| a.name.cmp(&b.name));

        ListPeersResponse {
            trusted: self.collect_peer_statuses(),
            discovered,
            duplicate_warnings: self.collect_duplicate_warnings(),
        }
    }

    fn collect_duplicate_warnings(&self) -> Vec<DuplicateNameWarning> {
        collect_duplicate_warnings_from_peers(
            &self.local_name,
            self.local_fingerprint,
            self.local_addr,
            &self.net_node.trusted_peers(),
            &self.net_node,
        )
    }

    fn collect_peer_statuses(&self) -> Vec<PeerStatus> {
        let mut list: Vec<PeerStatus> = self
            .net_node
            .trusted_peers()
            .into_iter()
            .map(|p| {
                let connected = self.net_node.is_peer_connected(&p.fingerprint);
                let discovered = self.discovered.contains_key(&p.fingerprint);
                let rtt = self.peer_rtts_ms.get(&p.fingerprint).copied();
                let trust_scope = match p.trust_scope {
                    TrustScope::Direct => "direct".to_string(),
                    TrustScope::Group => "group".to_string(),
                };
                let intro_fp = self
                    .managed_state
                    .member(&p.fingerprint.to_hex())
                    .and_then(|m| m.introduced_by.as_deref())
                    .and_then(|s| Fingerprint::from_hex(s).ok())
                    .or(p.introduced_by);
                let (introduced_by_name, introduced_by_fingerprint) = match intro_fp {
                    Some(fp) => (self.member_name_for_fp(&fp), fp.to_hex()),
                    None => (String::new(), String::new()),
                };
                let (pointer_speed_factor, pointer_speed_source, pointer_speed_source_file, _) =
                    self.effective_factor_for(&p.fingerprint, &p.name);
                PeerStatus {
                    name: p.name,
                    fingerprint: p.fingerprint.to_hex(),
                    trusted: true,
                    connected,
                    last_addr: p.last_addr.map_or_else(String::new, |a| a.to_string()),
                    discovered,
                    rtt_ms: rtt.unwrap_or(0),
                    has_rtt: rtt.is_some(),
                    trust_scope,
                    introduced_by_name,
                    introduced_by_fingerprint,
                    pointer_settings: if connected {
                        self.peer_pointer_settings
                            .get(&p.fingerprint)
                            .map(net_settings_to_ipc)
                    } else {
                        None
                    },
                    pointer_speed_factor,
                    pointer_speed_source: pointer_speed_source as i32,
                    pointer_speed_source_file,
                    modules: if connected {
                        self.net_node
                            .peer_modules(&p.fingerprint)
                            .into_iter()
                            .map(|m| ModuleInfo {
                                name: m.name,
                                protocol_version: m.protocol_version,
                            })
                            .collect()
                    } else {
                        Vec::new()
                    },
                }
            })
            .collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        list
    }

    fn all_member_candidates(&self) -> Vec<TargetCandidateInfo> {
        let mut out = vec![TargetCandidateInfo {
            name: self.local_name.clone(),
            fingerprint: self.local_fingerprint,
            online: true,
            is_local: true,
            addr: Some(self.local_addr),
        }];
        for p in self.net_node.trusted_peers() {
            if p.fingerprint == self.local_fingerprint {
                continue;
            }
            out.push(TargetCandidateInfo {
                name: p.name,
                fingerprint: p.fingerprint,
                online: self.net_node.is_peer_connected(&p.fingerprint),
                is_local: false,
                addr: self.best_addr_for_peer(&p.fingerprint),
            });
        }
        out
    }

    fn resolve_member(&self, target: &str) -> Result<TargetCandidateInfo, ResolveError> {
        resolve_candidates(target, &self.all_member_candidates())
    }

    fn resolve_pairing_addr(&self, target: &str) -> Result<SocketAddr, ResolveError> {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return Err(ResolveError::Empty);
        }
        if let Ok(addr) = trimmed.parse::<SocketAddr>() {
            return Ok(addr);
        }

        let discovered_candidates: Vec<TargetCandidateInfo> = self
            .discovered
            .values()
            .filter_map(|d| {
                let addr = d.preferred_addr()?;
                Some(TargetCandidateInfo {
                    name: d.device_name.clone(),
                    fingerprint: d.fingerprint,
                    online: true,
                    is_local: false,
                    addr: Some(addr),
                })
            })
            .collect();
        match resolve_candidates(trimmed, &discovered_candidates) {
            Ok(c) => {
                if let Some(addr) = c.addr {
                    return Ok(addr);
                }
            }
            Err(err @ ResolveError::Ambiguous { .. }) => return Err(err),
            Err(ResolveError::Empty | ResolveError::Unknown { .. } | ResolveError::Custom(_)) => {}
        }

        match self.resolve_member(trimmed) {
            Ok(m) if !m.is_local => {
                if let Some(addr) = m.addr {
                    return Ok(addr);
                }
                Err(ResolveError::Custom(format!(
                    "peer `{}` (fp={}) is offline with no known address",
                    m.name, m.fingerprint
                )))
            }
            Ok(_) => Err(ResolveError::Custom(
                "cannot pair with the local PC itself".to_string(),
            )),
            Err(err @ ResolveError::Ambiguous { .. }) => Err(err),
            Err(ResolveError::Empty) => Err(ResolveError::Empty),
            Err(ResolveError::Unknown {
                query,
                short_hex_hint,
            }) => {
                let hint = if short_hex_hint {
                    " (fingerprint prefixes must be at least 8 hex characters)"
                } else {
                    ""
                };
                Err(ResolveError::Custom(format!(
                    "could not resolve `{query}` as <ip:port> or discovered peer name{hint}"
                )))
            }
            Err(err @ ResolveError::Custom(_)) => Err(err),
        }
    }

    fn peer_name_for_fp(&self, fp: &Fingerprint) -> String {
        self.net_node
            .trusted_peers()
            .into_iter()
            .find(|p| &p.fingerprint == fp)
            .map(|p| p.name)
            .or_else(|| {
                self.managed_state
                    .member(&fp.to_hex())
                    .map(|m| m.name.clone())
            })
            .unwrap_or_else(|| fp.to_hex())
    }

    fn member_name_for_fp(&self, fp: &Fingerprint) -> String {
        if *fp == self.local_fingerprint {
            return self.local_name.clone();
        }
        self.peer_name_for_fp(fp)
    }

    fn push_notice(&mut self, notice: GroupNotice) {
        if self.notices.len() >= MAX_GROUP_NOTICES {
            self.notices.remove(0);
        }
        self.notices.push(notice);
    }

    fn candidate_addrs_for_peer(&self, fp: &Fingerprint) -> Vec<SocketAddr> {
        let trust_last = self
            .net_node
            .trusted_peers()
            .into_iter()
            .find(|p| p.fingerprint == *fp)
            .and_then(|p| p.last_addr);
        let working = self
            .peer_working_addrs
            .get(fp)
            .copied()
            .or_else(|| self.net_node.peer_addr(fp))
            .or(trust_last);
        let discovered: Vec<SocketAddr> = self
            .discovered
            .get(fp)
            .map(DiscoveredPeer::ranked_addrs)
            .unwrap_or_default();
        let hints: Vec<SocketAddr> = self
            .managed_state
            .member(&fp.to_hex())
            .map(|m| {
                m.addr_hints
                    .iter()
                    .filter_map(|s| s.parse::<SocketAddr>().ok())
                    .collect()
            })
            .unwrap_or_default();
        rank_peer_candidates(working, &discovered, &hints)
    }

    fn best_addr_for_peer(&self, fp: &Fingerprint) -> Option<SocketAddr> {
        self.candidate_addrs_for_peer(fp).into_iter().next()
    }

    fn is_reconnect_eligible(&self, fp: &Fingerprint) -> bool {
        if *fp == self.local_fingerprint {
            return false;
        }
        let fp_hex = fp.to_hex();
        let trusted = self
            .net_node
            .trusted_peers()
            .iter()
            .any(|p| p.fingerprint == *fp);
        if !trusted {
            return false;
        }
        if self.managed_state.group.is_some() {
            self.managed_state.is_active_member(&fp_hex)
        } else {
            !self
                .managed_state
                .member(&fp_hex)
                .is_some_and(|m| m.removed)
        }
    }

    fn next_jitter_unit(&mut self) -> f64 {
        self.jitter_seq = self.jitter_seq.wrapping_add(1);
        sample_jitter_unit(self.jitter_seq)
    }

    fn schedule_reconnect(&mut self, fp: Fingerprint, immediate: bool) {
        if !self.is_reconnect_eligible(&fp) || self.net_node.is_peer_connected(&fp) {
            self.pending_reconnects.remove(&fp);
            return;
        }
        let now = self.clock.now();
        if immediate {
            let candidates = self.candidate_addrs_for_peer(&fp);
            if !candidates.is_empty() {
                let _ = self.net_node.connect_peer_candidates(&fp, &candidates);
            }
            let jitter = self.next_jitter_unit();
            self.pending_reconnects.insert(
                fp,
                ReconnectBackoff {
                    next_at: now + compute_reconnect_delay(0, jitter),
                    attempts: 0,
                },
            );
        } else if !self.pending_reconnects.contains_key(&fp) {
            let jitter = self.next_jitter_unit();
            self.pending_reconnects.insert(
                fp,
                ReconnectBackoff {
                    next_at: now + compute_reconnect_delay(0, jitter),
                    attempts: 0,
                },
            );
        }
    }

    fn next_reconnect_deadline(&self) -> Option<BootTime> {
        self.pending_reconnects.values().map(|b| b.next_at).min()
    }

    fn drive_reconnects(&mut self) {
        let now = self.clock.now();
        let due: Vec<Fingerprint> = self
            .pending_reconnects
            .iter()
            .filter_map(|(&fp, b)| (now >= b.next_at).then_some(fp))
            .collect();

        for fp in due {
            if self.net_node.is_peer_connected(&fp) || !self.is_reconnect_eligible(&fp) {
                self.pending_reconnects.remove(&fp);
                continue;
            }
            let jitter = self.next_jitter_unit();
            let Some(entry) = self.pending_reconnects.get_mut(&fp) else {
                continue;
            };
            let delay = compute_reconnect_delay(entry.attempts, jitter);
            entry.attempts = entry.attempts.saturating_add(1);
            entry.next_at = now + delay;

            let candidates = self.candidate_addrs_for_peer(&fp);
            if !candidates.is_empty() {
                let _ = self.net_node.connect_peer_candidates(&fp, &candidates);
            }
        }
    }

    fn handle_network_interfaces_changed(&mut self) {
        self.logger
            .log("omniput-core: network interface/address change detected; refreshing hints and reconnecting");
        let own_ips = enumerate_local_unicast_ips(self.local_addr.ip());
        let own_hints: Vec<String> = enumerate_local_addr_hints(self.local_addr)
            .into_iter()
            .map(|a| a.to_string())
            .collect();
        let local_hex = self.local_fingerprint.to_hex();
        if !own_hints.is_empty()
            && self
                .managed_state
                .update_member_addr_hints(&local_hex, own_hints, &local_hex)
        {
            let _ = self.managed_state.save_atomic(&self.state_path);
            if self.managed_state.group.is_some() {
                for (fp, _) in self.net_node.connected_peers() {
                    if self.managed_state.is_active_member(&fp.to_hex()) {
                        self.send_group_sync_to(fp);
                    }
                }
            }
        }

        if let Some(mdns) = &self.mdns {
            mdns.refresh(
                &self.local_name,
                self.local_addr.port(),
                self.local_fingerprint,
                own_ips,
            );
        }

        let eligible_offline: Vec<Fingerprint> = self
            .net_node
            .trusted_peers()
            .into_iter()
            .map(|p| p.fingerprint)
            .filter(|fp| self.is_reconnect_eligible(fp) && !self.net_node.is_peer_connected(fp))
            .collect();
        for fp in eligible_offline {
            self.schedule_reconnect(fp, true);
        }
    }

    fn handle_power_suspend(&mut self) {
        self.logger
            .log("omniput-core: system suspending; releasing grabs and disconnecting peers");
        self.resume_detector.sync(&*self.clock);
        self.capture_ctrl
            .clear_held_requested
            .store(true, Ordering::Release);
        if matches!(self.current_focus, FocusTarget::Remote { .. })
            || self
                .capture_ctrl
                .state
                .lock()
                .unwrap()
                .active_grab_fp
                .is_some()
        {
            self.request_return_to_local(
                FocusReturnReason::TargetDisconnected,
                "system suspending".to_string(),
                Some(ReleaseCursorHint::Center),
                None,
            );
        } else {
            self.capture_ctrl.dirty.store(true, Ordering::Release);
        }
        if self.controlled_by.is_some() {
            self.exit_controlled_mode();
        }
        self.last_ended_focus_seq.clear();
        self.pre_enter_inputs.clear();
        let _ = self.emit_tx.send(EmitCmd::ReleaseAll);
        self.active_remote_sender = None;
        self.peer_pointer_settings.clear();
        self.pending_reconnects.clear();
        if let Some(pending) = self.pending_measure.take() {
            pending
                .client
                .send_response(error_resp(pending.req_id, "system suspending"));
        }
        self.stop_active_local_measure();
        let disconnected = self.net_node.suspend_disconnect_all();
        self.refresh_capture_routes();
        for fp in disconnected {
            let name = self.peer_name_for_fp(&fp);
            self.broadcast_event(&IpcEvent {
                kind: Some(ipc_event::Kind::PeerChanged(PeerChangedEvent {
                    peer_name: name,
                    peer_fingerprint: fp.to_hex(),
                    connected: false,
                    reason: "system suspending".to_string(),
                })),
            });
        }
    }

    fn handle_system_resume(&mut self) {
        self.last_resume_clock = Some(self.clock.now());
        self.logger
            .log("omniput-core: system resumed from sleep; resetting sessions and reconnecting");
        self.resume_detector.sync(&*self.clock);
        let torn_down = self.net_node.suspend_disconnect_all();
        self.capture_ctrl
            .clear_held_requested
            .store(true, Ordering::Release);
        self.request_return_to_local(
            FocusReturnReason::TargetDisconnected,
            "system resumed from sleep".to_string(),
            Some(ReleaseCursorHint::Center),
            None,
        );
        if self.controlled_by.is_some() {
            self.exit_controlled_mode();
        }
        self.last_ended_focus_seq.clear();
        self.pre_enter_inputs.clear();
        let _ = self.emit_tx.send(EmitCmd::ReleaseAll);
        self.active_remote_sender = None;
        self.peer_pointer_settings.clear();
        if let Some(pending) = self.pending_measure.take() {
            pending
                .client
                .send_response(error_resp(pending.req_id, "system resumed from sleep"));
        }
        self.stop_active_local_measure();
        self.refresh_capture_routes();
        for fp in torn_down {
            let name = self.peer_name_for_fp(&fp);
            self.broadcast_event(&IpcEvent {
                kind: Some(ipc_event::Kind::PeerChanged(PeerChangedEvent {
                    peer_name: name,
                    peer_fingerprint: fp.to_hex(),
                    connected: false,
                    reason: "system resumed".to_string(),
                })),
            });
        }
        self.pending_reconnects.clear();
        for peer in self.net_node.trusted_peers() {
            self.schedule_reconnect(peer.fingerprint, true);
        }
    }

    fn on_pairing_succeeded_group(
        &mut self,
        peer: &omniput_net::TrustedPeer,
        addr: SocketAddr,
        remote_group: Option<GroupInfo>,
        replaced_peers: &[PairingReplacement],
    ) {
        let local_hex = self.local_fingerprint.to_hex();
        let local_pk_hex = encode_hex_32(&self.net_node.local_public_key());
        let peer_hex = peer.fingerprint.to_hex();
        let peer_pk_hex = encode_hex_32(&peer.public_key);
        let local_hints: Vec<String> = enumerate_local_addr_hints(self.local_addr)
            .into_iter()
            .map(|a| a.to_string())
            .collect();
        let peer_hints = if addr.ip().is_unspecified() {
            Vec::new()
        } else {
            self.peer_working_addrs.insert(peer.fingerprint, addr);
            vec![addr.to_string()]
        };

        // Evaluate group membership BEFORE removing replaced offline members so a
        // 2-PC group replacing its other member preserves its group ID and layout.
        let local_has_active_group = self.managed_state.group.is_some()
            && self
                .managed_state
                .active_members()
                .any(|m| m.fingerprint != local_hex);

        for old in replaced_peers {
            let old_hex = old.fingerprint.to_hex();
            let _ = self
                .managed_state
                .remove_member_preserving_layout(&old_hex, &local_hex);
            self.pending_reconnects.remove(&old.fingerprint);
            self.peer_pointer_settings.remove(&old.fingerprint);
            self.runtime_speed_overrides.remove(&old.fingerprint);
            if self.controlled_by == Some(old.fingerprint) {
                self.exit_controlled_mode();
            }
            if self.active_remote_focus_matches(old.fingerprint) {
                self.request_return_to_local(
                    FocusReturnReason::TargetDisconnected,
                    "peer replaced by new pairing".to_string(),
                    Some(ReleaseCursorHint::Center),
                    None,
                );
            }
            let message = format!(
                "PC `{}` removed from group by `{}` (replaced by new pairing)",
                old.name, self.local_name
            );
            self.logger.log(&format!("omniput-core: {message}"));
            self.push_notice(GroupNotice {
                kind: "removed".to_string(),
                peer_name: old.name.clone(),
                peer_fingerprint: old_hex.clone(),
                actor_name: self.local_name.clone(),
                actor_fingerprint: local_hex.clone(),
                message: message.clone(),
            });
            self.broadcast_event(&IpcEvent {
                kind: Some(ipc_event::Kind::GroupMemberRemoved(
                    GroupMemberRemovedEvent {
                        peer_name: old.name.clone(),
                        peer_fingerprint: old_hex.clone(),
                        removed_by_name: self.local_name.clone(),
                        removed_by_fingerprint: local_hex.clone(),
                        is_self: false,
                        message,
                    },
                )),
            });
            self.broadcast_event(&IpcEvent {
                kind: Some(ipc_event::Kind::PeerChanged(PeerChangedEvent {
                    peer_name: old.name.clone(),
                    peer_fingerprint: old_hex,
                    connected: false,
                    reason: "removed from group".to_string(),
                })),
            });
        }

        match (local_has_active_group, remote_group) {
            // Case 1: Local is already in a group and the new peer has no group.
            // Local acts as introducer and distributes the new member to the group.
            (true, None) => {
                let grp = self.managed_state.group.clone();
                self.managed_state.upsert_member(
                    local_hex.clone(),
                    self.local_name.clone(),
                    local_pk_hex,
                    None,
                    local_hints,
                    &local_hex,
                );
                self.managed_state.upsert_member(
                    peer_hex.clone(),
                    peer.name.clone(),
                    peer_pk_hex,
                    Some(local_hex.clone()),
                    peer_hints,
                    &local_hex,
                );
                let _ = self.net_node.set_trust_group(TrustMode::Group, grp.clone());
                let _ = self.managed_state.save_atomic(&self.state_path);

                let group_id = grp.map_or_else(String::new, |g| g.id);
                self.emit_member_joined_notice(
                    &peer.name,
                    &peer_hex,
                    &self.local_name.clone(),
                    &local_hex,
                    &group_id,
                );
                self.broadcast_group_sync(None);
            }
            // Case 2: Local had no active group and paired with a member of an existing group.
            // Adopt the group identity and await the introducer's authoritative GroupStateSync.
            (false, Some(r_grp)) => {
                let mut next = ManagedState::default();
                next.set_group(Some(r_grp.clone()));
                self.managed_state = next;
                let _ = self.net_node.set_trust_group(TrustMode::Group, Some(r_grp));
                let _ = self.managed_state.save_atomic(&self.state_path);
            }
            // Case 3: Neither peer belonged to an active group; form a new 2-PC group.
            (false, None) => {
                let grp = GroupInfo {
                    id: derive_group_id(self.local_fingerprint, peer.fingerprint),
                    name: "default".to_string(),
                };
                if self
                    .managed_state
                    .group
                    .as_ref()
                    .is_some_and(|g| g.id != grp.id)
                {
                    self.managed_state = ManagedState::default();
                }
                self.managed_state.set_group(Some(grp.clone()));
                self.managed_state.upsert_member(
                    local_hex.clone(),
                    self.local_name.clone(),
                    local_pk_hex,
                    None,
                    local_hints,
                    &local_hex,
                );
                self.managed_state.upsert_member(
                    peer_hex,
                    peer.name.clone(),
                    peer_pk_hex,
                    None,
                    peer_hints,
                    &local_hex,
                );
                let _ = self.net_node.set_trust_group(TrustMode::Group, Some(grp));
                let _ = self.managed_state.save_atomic(&self.state_path);
                self.broadcast_group_sync(None);
            }
            // Case 4: Both already belonged to active groups.
            (true, Some(r_grp)) => {
                let local_id = self
                    .managed_state
                    .group
                    .as_ref()
                    .map_or_else(String::new, |g| g.id.clone());
                if local_id == r_grp.id || local_id <= r_grp.id {
                    self.managed_state.upsert_member(
                        peer_hex,
                        peer.name.clone(),
                        peer_pk_hex,
                        Some(local_hex.clone()),
                        peer_hints,
                        &local_hex,
                    );
                } else {
                    // Adopt remote group id and re-stamp active members so they survive merge.
                    self.managed_state.set_group(Some(r_grp.clone()));
                    let existing_active: Vec<_> =
                        self.managed_state.active_members().cloned().collect();
                    for m in existing_active {
                        self.managed_state.upsert_member(
                            m.fingerprint,
                            m.name,
                            m.public_key_hex,
                            m.introduced_by,
                            m.addr_hints,
                            &local_hex,
                        );
                    }
                    self.managed_state.upsert_member(
                        peer_hex,
                        peer.name.clone(),
                        peer_pk_hex,
                        Some(local_hex.clone()),
                        peer_hints,
                        &local_hex,
                    );
                    let _ = self.net_node.set_trust_group(TrustMode::Group, Some(r_grp));
                }
                let _ = self.managed_state.save_atomic(&self.state_path);
                self.broadcast_group_sync(None);
            }
        }
    }

    fn handle_group_state_sync(&mut self, sender: Fingerprint, sync: GroupStateSync) {
        let remote_state = match proto_to_managed_state(&sync) {
            Ok(s) => s,
            Err(err) => {
                self.logger.log(&format!(
                    "omniput-core: ignoring invalid sync from {sender}: {err}"
                ));
                return;
            }
        };
        let Some(remote_group) = &remote_state.group else {
            return;
        };
        let Some(local_group) = &self.managed_state.group else {
            self.logger.log(&format!(
                "omniput-core: ignoring sync from {sender}: local node is not in a group"
            ));
            return;
        };
        if local_group.id != remote_group.id {
            self.logger.log(&format!(
                "omniput-core: ignoring sync from {sender}: group mismatch (`{}` vs `{}`)",
                local_group.id, remote_group.id
            ));
            return;
        }

        let sender_hex = sender.to_hex();
        let sender_is_direct_bootstrap = self.managed_state.members.is_empty()
            && self
                .net_node
                .trusted_peers()
                .iter()
                .any(|p| p.fingerprint == sender && p.trust_scope == TrustScope::Direct);
        if !self.managed_state.is_active_member(&sender_hex) && !sender_is_direct_bootstrap {
            self.logger.log(&format!(
                "omniput-core: rejecting sync from non-member {sender}"
            ));
            return;
        }

        let outcome = match self.managed_state.merge_from(&remote_state) {
            Ok(o) => o,
            Err(err) => {
                self.logger.log(&format!(
                    "omniput-core: failed to merge sync from {sender}: {err}"
                ));
                return;
            }
        };

        let local_hex = self.local_fingerprint.to_hex();
        // Check if this node itself was removed in the merged state.
        if self
            .managed_state
            .member(&local_hex)
            .is_some_and(|m| m.removed)
        {
            self.handle_self_removed_by(sender, "removed from group");
            return;
        }

        if outcome.changed {
            let _ = self.managed_state.save_atomic(&self.state_path);
        }

        for fp_hex in &outcome.removed_members {
            if let Ok(fp) = Fingerprint::from_hex(fp_hex) {
                let name = self.member_name_for_fp(&fp);
                let _ = self.net_node.remove_peer(&fp);
                self.pending_reconnects.remove(&fp);
                self.runtime_speed_overrides.remove(&fp);
                if self.controlled_by == Some(fp) {
                    self.exit_controlled_mode();
                }
                if self.active_remote_focus_matches(fp) {
                    self.request_return_to_local(
                        FocusReturnReason::TargetDisconnected,
                        "peer removed from group".to_string(),
                        Some(ReleaseCursorHint::Center),
                        None,
                    );
                }
                let message = format!("PC `{name}` removed from group");
                self.logger.log(&format!("omniput-core: {message}"));
                self.push_notice(GroupNotice {
                    kind: "removed".to_string(),
                    peer_name: name.clone(),
                    peer_fingerprint: fp_hex.clone(),
                    actor_name: self.member_name_for_fp(&sender),
                    actor_fingerprint: sender_hex.clone(),
                    message: message.clone(),
                });
                self.broadcast_event(&IpcEvent {
                    kind: Some(ipc_event::Kind::GroupMemberRemoved(
                        GroupMemberRemovedEvent {
                            peer_name: name.clone(),
                            peer_fingerprint: fp_hex.clone(),
                            removed_by_name: self.member_name_for_fp(&sender),
                            removed_by_fingerprint: sender_hex.clone(),
                            is_self: false,
                            message,
                        },
                    )),
                });
                self.broadcast_event(&IpcEvent {
                    kind: Some(ipc_event::Kind::PeerChanged(PeerChangedEvent {
                        peer_name: name,
                        peer_fingerprint: fp_hex.clone(),
                        connected: false,
                        reason: "removed from group".to_string(),
                    })),
                });
            }
        }

        self.sync_trust_from_state(&sender, &outcome);

        if outcome.membership_updated || !outcome.joined_members.is_empty() {
            for w in self.collect_duplicate_warnings() {
                log_duplicate_warning(&self.logger, &w);
            }
        }

        if outcome.layout_changed || outcome.membership_updated {
            self.refresh_capture_routes();
        }
        if outcome.layout_changed {
            let proto_adj: Vec<_> = self
                .managed_state
                .adjacencies
                .iter()
                .map(adj_to_proto)
                .collect();
            self.broadcast_event(&IpcEvent {
                kind: Some(ipc_event::Kind::LayoutChanged(LayoutChangedEvent {
                    adjacencies: proto_adj,
                })),
            });
        }

        if outcome.changed {
            self.broadcast_group_sync(Some(sender));
        }
        if !states_equivalent(&self.managed_state, &remote_state) {
            self.send_group_sync_to(sender);
        }
    }

    fn sync_trust_from_state(
        &mut self,
        sync_sender: &Fingerprint,
        outcome: &omniput_config::MergeOutcome,
    ) {
        let local_hex = self.local_fingerprint.to_hex();
        let group_id = self
            .managed_state
            .group
            .as_ref()
            .map_or_else(String::new, |g| g.id.clone());
        let _ = self
            .net_node
            .set_trust_group(TrustMode::Group, self.managed_state.group.clone());

        let existing_peers: HashMap<Fingerprint, omniput_net::TrustedPeer> = self
            .net_node
            .trusted_peers()
            .into_iter()
            .map(|p| (p.fingerprint, p))
            .collect();

        let active_members: Vec<_> = self.managed_state.active_members().cloned().collect();
        for m in &active_members {
            if m.fingerprint == local_hex {
                continue;
            }
            let Ok(fp) = Fingerprint::from_hex(&m.fingerprint) else {
                continue;
            };
            let Some(pk) = decode_hex_32(&m.public_key_hex) else {
                continue;
            };
            let addr = m
                .addr_hints
                .iter()
                .find_map(|s| s.parse::<SocketAddr>().ok());

            let (scope, intro_fp) = match existing_peers.get(&fp) {
                Some(existing) if existing.trust_scope == TrustScope::Direct => {
                    (TrustScope::Direct, None)
                }
                _ => {
                    let intro = m
                        .introduced_by
                        .as_deref()
                        .and_then(|s| Fingerprint::from_hex(s).ok())
                        .or(Some(*sync_sender));
                    (TrustScope::Group, intro)
                }
            };
            let _ = self
                .net_node
                .upsert_trusted_peer(m.name.clone(), pk, scope, intro_fp, addr);

            if fp != *sync_sender && !self.net_node.is_peer_connected(&fp) {
                self.schedule_reconnect(fp, true);
            }
        }

        for fp_hex in &outcome.joined_members {
            if fp_hex == &local_hex {
                continue;
            }
            if let Some(m) = self.managed_state.member(fp_hex)
                && !m.removed
                && let Some(intro_hex) = &m.introduced_by
                && let Ok(intro_fp) = Fingerprint::from_hex(intro_hex)
            {
                let peer_name = m.name.clone();
                let peer_fp_hex = m.fingerprint.clone();
                let intro_hex = intro_hex.clone();
                let intro_name = self.member_name_for_fp(&intro_fp);
                self.emit_member_joined_notice(
                    &peer_name,
                    &peer_fp_hex,
                    &intro_name,
                    &intro_hex,
                    &group_id,
                );
            }
        }
    }

    fn emit_member_joined_notice(
        &mut self,
        peer_name: &str,
        peer_fp_hex: &str,
        intro_name: &str,
        intro_fp_hex: &str,
        group_id: &str,
    ) {
        let message = format!("PC `{peer_name}` joined the group, introduced by `{intro_name}`");
        self.logger.log(&format!("omniput-core: {message}"));
        self.push_notice(GroupNotice {
            kind: "joined".to_string(),
            peer_name: peer_name.to_string(),
            peer_fingerprint: peer_fp_hex.to_string(),
            actor_name: intro_name.to_string(),
            actor_fingerprint: intro_fp_hex.to_string(),
            message: message.clone(),
        });
        self.broadcast_event(&IpcEvent {
            kind: Some(ipc_event::Kind::GroupMemberJoined(GroupMemberJoinedEvent {
                peer_name: peer_name.to_string(),
                peer_fingerprint: peer_fp_hex.to_string(),
                introduced_by_name: intro_name.to_string(),
                introduced_by_fingerprint: intro_fp_hex.to_string(),
                group_id: group_id.to_string(),
                message,
            })),
        });
    }

    fn handle_self_removed_by(&mut self, actor: Fingerprint, reason: &str) {
        let actor_name = self.member_name_for_fp(&actor);
        let actor_hex = actor.to_hex();
        let message = format!("removed from group by `{actor_name}` ({reason})");
        self.logger.log(&format!("omniput-core: {message}"));

        self.push_notice(GroupNotice {
            kind: "removed".to_string(),
            peer_name: self.local_name.clone(),
            peer_fingerprint: self.local_fingerprint.to_hex(),
            actor_name: actor_name.clone(),
            actor_fingerprint: actor_hex.clone(),
            message: message.clone(),
        });

        let _ = self.net_node.leave_group();
        if self.controlled_by.is_some() {
            self.exit_controlled_mode();
        }
        self.managed_state = ManagedState::default();
        let _ = self.managed_state.save_atomic(&self.state_path);
        self.pending_reconnects.clear();
        self.runtime_speed_overrides.clear();
        self.refresh_capture_routes();

        self.broadcast_event(&IpcEvent {
            kind: Some(ipc_event::Kind::GroupMemberRemoved(
                GroupMemberRemovedEvent {
                    peer_name: self.local_name.clone(),
                    peer_fingerprint: self.local_fingerprint.to_hex(),
                    removed_by_name: actor_name.clone(),
                    removed_by_fingerprint: actor_hex.clone(),
                    is_self: true,
                    message: message.clone(),
                },
            )),
        });
        self.broadcast_event(&IpcEvent {
            kind: Some(ipc_event::Kind::PeerChanged(PeerChangedEvent {
                peer_name: actor_name,
                peer_fingerprint: actor_hex,
                connected: false,
                reason: message,
            })),
        });
        self.broadcast_event(&IpcEvent {
            kind: Some(ipc_event::Kind::LayoutChanged(LayoutChangedEvent {
                adjacencies: Vec::new(),
            })),
        });
    }

    fn send_group_sync_to(&self, peer_fp: Fingerprint) {
        if let Some(sync) = managed_state_to_proto(&self.managed_state) {
            let _ = self.net_node.send_group_sync(&peer_fp, sync);
        }
    }

    fn broadcast_group_sync(&self, except: Option<Fingerprint>) {
        let Some(sync) = managed_state_to_proto(&self.managed_state) else {
            return;
        };
        let local_hex = self.local_fingerprint.to_hex();
        for m in self.managed_state.active_members() {
            if m.fingerprint == local_hex {
                continue;
            }
            if let Ok(fp) = Fingerprint::from_hex(&m.fingerprint)
                && except != Some(fp)
                && self.net_node.is_peer_connected(&fp)
            {
                let _ = self.net_node.send_group_sync(&fp, sync.clone());
            }
        }
    }

    fn broadcast_event(&mut self, ev: &IpcEvent) {
        let mut dropped_slow_subs: Option<Vec<u64>> = None;
        self.subscribers
            .retain(|sub| match sub.send_event_checked(ev) {
                SendEventStatus::Sent => true,
                SendEventStatus::Closed => false,
                SendEventStatus::SlowSubscriberDropped => {
                    dropped_slow_subs
                        .get_or_insert_with(Vec::new)
                        .push(sub.id());
                    false
                }
            });
        if let Some(ids) = dropped_slow_subs {
            for id in ids {
                self.logger.log(&format!(
                    "omniput-core: dropped slow IPC subscriber (client_id={id})"
                ));
            }
        }
        for client in self.module_registry.clients() {
            let cid = client.id();
            if !self.subscribers.iter().any(|s| s.id() == cid)
                && client.send_event_checked(ev) == SendEventStatus::SlowSubscriberDropped
            {
                self.logger.log(&format!(
                    "omniput-core: dropped slow IPC module subscriber (client_id={cid})"
                ));
            }
        }
    }

    fn local_endpoint(&self) -> FocusEndpoint {
        FocusEndpoint {
            name: self.local_name.clone(),
            fingerprint: self.local_fingerprint.to_hex(),
            is_local: true,
        }
    }

    fn peer_endpoint(&self, fp: Fingerprint) -> FocusEndpoint {
        FocusEndpoint {
            name: self.peer_name_for_fp(&fp),
            fingerprint: fp.to_hex(),
            is_local: false,
        }
    }

    fn focus_endpoint_for(&self, target: &FocusTarget) -> FocusEndpoint {
        match target {
            FocusTarget::Local => self.local_endpoint(),
            FocusTarget::Remote { peer_fp, peer_name } => FocusEndpoint {
                name: peer_name.clone(),
                fingerprint: peer_fp.to_hex(),
                is_local: false,
            },
        }
    }

    fn broadcast_focus_changed(
        &mut self,
        from: FocusEndpoint,
        to: FocusEndpoint,
        reason: FocusChangeReason,
        detail: String,
    ) {
        self.broadcast_event(&IpcEvent {
            kind: Some(ipc_event::Kind::FocusChanged(FocusChangedEvent {
                focus: Some(focus_to_proto(&self.current_focus)),
                from: Some(from),
                to: Some(to),
                reason: reason as i32,
                detail,
            })),
        });
    }

    fn module_transport_for_peer(
        &self,
        fp: &Fingerprint,
        module_name: &str,
    ) -> (Vec<String>, Vec<u8>) {
        match self.net_node.peer_module_transport(fp, module_name) {
            Some((addrs, key)) => (
                addrs.into_iter().map(|a| a.to_string()).collect(),
                key.to_vec(),
            ),
            None => (Vec::new(), Vec::new()),
        }
    }

    fn collect_module_peers(&self, module_name: &str) -> Vec<ModulePeerInfo> {
        self.net_node
            .trusted_peers()
            .into_iter()
            .filter(|p| p.fingerprint != self.local_fingerprint)
            .map(|p| {
                let connected = self.net_node.is_peer_connected(&p.fingerprint);
                let modules = if connected {
                    self.net_node
                        .peer_modules(&p.fingerprint)
                        .into_iter()
                        .map(|m| ModuleInfo {
                            name: m.name,
                            protocol_version: m.protocol_version,
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let (peer_addrs, module_key) = if connected {
                    self.module_transport_for_peer(&p.fingerprint, module_name)
                } else {
                    (Vec::new(), Vec::new())
                };
                ModulePeerInfo {
                    name: p.name,
                    fingerprint: p.fingerprint.to_hex(),
                    connected,
                    modules,
                    peer_addrs,
                    module_key,
                }
            })
            .collect()
    }

    fn sync_local_modules_presence(&self) {
        let infos = self.module_registry.net_module_infos();
        self.net_node.set_local_modules(infos.clone());
        for (fp, _) in self.net_node.connected_peers() {
            let _ = self.net_node.send_module_presence(&fp, infos.clone());
        }
    }

    fn unregister_module_client(&mut self, client_id: u64) {
        if let Some(_name) = self
            .module_registry
            .unregister_by_client_id(client_id, &self.net_node)
        {
            self.sync_local_modules_presence();
        }
    }

    fn deliver_module_configs(&mut self) {
        self.module_registry
            .deliver_config_updates(&self.active_user_config, &self.active_provenance);
    }

    fn check_pending_measure_timeout(&mut self, now: BootTime) {
        if let Some(pending) = &self.pending_measure
            && now >= pending.deadline
            && let Some(pending) = self.pending_measure.take()
        {
            pending.client.send_response(error_resp(
                pending.req_id,
                "pointer measurement timed out waiting for peer response",
            ));
        }
    }

    fn fail_pending_measure_for_peer(&mut self, peer: Fingerprint, reason: &str) {
        if self
            .pending_measure
            .as_ref()
            .is_some_and(|p| p.peer_fp == peer)
            && let Some(pending) = self.pending_measure.take()
        {
            pending
                .client
                .send_response(error_resp(pending.req_id, reason));
        }
        if self
            .active_local_measure
            .as_ref()
            .is_some_and(|a| a.controller_fp == peer)
        {
            self.stop_active_local_measure();
        }
    }

    fn stop_active_local_measure(&mut self) {
        if let Some(mut active) = self.active_local_measure.take() {
            active.cancel.store(true, Ordering::Release);
            if let Some(h) = active.handle.take() {
                let _ = h.join();
            }
        }
    }
}

fn reconcile_trust_and_state_on_startup(
    trust: &mut TrustStore,
    state: &mut ManagedState,
) -> Result<(), CoreError> {
    let Some(group) = state.group.clone() else {
        return Ok(());
    };
    let local_fp = trust.local_fingerprint();
    let local_hex = local_fp.to_hex();
    let mut trust_changed = trust.trust_mode() != TrustMode::Group || trust.group() != Some(&group);
    trust.set_group(TrustMode::Group, Some(group));

    for m in &state.members {
        if m.fingerprint == local_hex {
            continue;
        }
        let Ok(fp) = Fingerprint::from_hex(&m.fingerprint) else {
            continue;
        };
        if m.removed {
            if trust.remove_peer(&fp).is_some() {
                trust_changed = true;
            }
        } else if let Some(pk) = decode_hex_32(&m.public_key_hex) {
            let addr = m
                .addr_hints
                .iter()
                .find_map(|s| s.parse::<SocketAddr>().ok());
            let (scope, intro) = match trust.get_peer(&fp) {
                Some(existing) if existing.trust_scope == TrustScope::Direct => {
                    (TrustScope::Direct, None)
                }
                _ => (
                    TrustScope::Group,
                    m.introduced_by
                        .as_deref()
                        .and_then(|s| Fingerprint::from_hex(s).ok()),
                ),
            };
            let existed = trust.get_peer(&fp).cloned();
            let updated = trust.upsert_peer(m.name.clone(), pk, scope, intro, addr);
            if existed.as_ref() != Some(&updated) {
                trust_changed = true;
            }
        }
    }

    if trust_changed {
        trust.save_atomic()?;
    }
    Ok(())
}

fn sync_local_remap_keys<C: EdgeMonitor>(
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

fn flush_local_chain(
    local_chain: &mut StageChain,
    stage_cx: &mut StageCx,
    emit_tx: &mpsc::Sender<EmitCmd>,
) {
    stage_cx.clear();
    local_chain.on_focus_change(FocusChange::Lost, stage_cx);
    for &ev in stage_cx.as_slice() {
        let _ = emit_tx.send(EmitCmd::LocalInject(ev));
    }
}

#[allow(clippy::too_many_arguments)]
fn run_capture_thread<C, CF>(
    make_capture: CF,
    mut source_pipeline: SourcePipeline,
    mut local_chain: StageChain,
    mut local_remap_keys: EvdevBitset,
    chain_rx: mpsc::Receiver<SourceChainUpdate>,
    mut hotkey: HotkeyDetector,
    ctrl: Arc<SharedCaptureCtrl>,
    net_node: Arc<NetNode>,
    core_tx: mpsc::Sender<CoreMsg>,
    emit_tx: mpsc::Sender<EmitCmd>,
    measure_tap: Arc<PointerMeasureTap>,
    clock: Arc<dyn Clock>,
    max_grab: Option<Duration>,
    idle_step: Duration,
    grab_step: Duration,
    ready_tx: mpsc::SyncSender<Result<(), String>>,
    fatal: Arc<FatalState>,
) where
    C: CaptureBackend + EdgeMonitor + 'static,
    CF: FnOnce() -> Result<C, <C as CaptureBackend>::Error>,
{
    let mut worker_guard = WorkerGuard::new("omniput-core-capture", Arc::clone(&fatal));
    let mut backend = match make_capture() {
        Ok(mut b) => {
            b.set_pointer_measure_tap(Some(measure_tap));
            let report_tx = core_tx.clone();
            b.set_grab_report_sink(Some(Arc::new(move |report| {
                let _ = report_tx.send(CoreMsg::GrabReport(Box::new(report)));
            })));
            b
        }
        Err(err) => {
            worker_guard.disarm();
            let _ = ready_tx.send(Err(err.to_string()));
            return;
        }
    };
    let _ = ready_tx.send(Ok(()));

    let mut guard = EmergencyHomeGuard::from_handle(ctrl.emergency_handle.clone());
    let mut scratch = SendScratch::new();
    let mut stage_cx = StageCx::new();
    let mut sent_keys = EvdevBitset::new();
    let mut sent_buttons = EvdevBitset::new();

    let mut routes;
    let mut last_seq;
    let mut desired_focus;
    let mut desired_reason;
    let mut desired_detail;
    let mut initial_entry_hint: Option<(Edge, f64)> = None;
    let mut pending_return_info: Option<FocusReturnInfo> = None;
    let mut last_controlled = false;
    let mut last_controlled_seq;
    let mut last_config_gen;
    {
        let g = ctrl.state.lock().unwrap();
        routes = g.routes.clone();
        last_seq = g.desired_seq;
        desired_focus = g.desired_focus.clone();
        desired_reason = g.desired_reason;
        desired_detail = g.desired_detail.clone();
        last_controlled_seq = g.controlled_seq;
        last_config_gen = g.config_gen;
    }
    let mut last_monitored = routes.monitored_edges();
    if let Err(err) = backend.set_monitored_edges(&last_monitored)
        && err.is_fatal()
    {
        worker_guard.disarm();
        fatal.trigger("omniput-core-capture", &err.to_string());
        return;
    }
    let initial_paused = ctrl.remap_paused.load(Ordering::Acquire);
    if initial_paused {
        stage_cx.clear();
        source_pipeline.set_paused(None, true, &mut stage_cx);
    }
    if let Err(err) = sync_local_remap_keys(&mut backend, &local_remap_keys, initial_paused)
        && err.is_fatal()
    {
        worker_guard.disarm();
        fatal.trigger("omniput-core-capture", &err.to_string());
        return;
    }
    let mut focus_gen = 0u64;

    while !ctrl.shutdown.load(Ordering::Acquire) {
        let mut local_keys_dirty = false;
        if ctrl.chains_dirty.swap(false, Ordering::AcqRel) {
            let mut latest: Option<SourceChainUpdate> = None;
            while let Ok(u) = chain_rx.try_recv() {
                latest = Some(u);
            }
            if let Some(u) = latest {
                stage_cx.clear();
                source_pipeline.swap_rules(
                    None,
                    u.source_rules,
                    u.source_per_target,
                    &mut stage_cx,
                );
                flush_local_chain(&mut local_chain, &mut stage_cx, &emit_tx);
                local_chain = u.local_chain;
                local_remap_keys = u.local_remap_keys;
                local_keys_dirty = true;
            }
        }
        let paused_now = ctrl.remap_paused.load(Ordering::Acquire);
        if paused_now != source_pipeline.is_paused() {
            stage_cx.clear();
            source_pipeline.set_paused(None, paused_now, &mut stage_cx);
            if paused_now {
                flush_local_chain(&mut local_chain, &mut stage_cx, &emit_tx);
            }
            local_keys_dirty = true;
        }
        if local_keys_dirty
            && let Err(err) = sync_local_remap_keys(&mut backend, &local_remap_keys, paused_now)
            && err.is_fatal()
        {
            worker_guard.disarm();
            fatal.trigger("omniput-core-capture", &err.to_string());
            break;
        }
        if ctrl.clear_held_requested.swap(false, Ordering::AcqRel) {
            flush_local_chain(&mut local_chain, &mut stage_cx, &emit_tx);
            guard.reset();
            hotkey.reset();
            backend.clear_held_state();
        }
        if ctrl.dirty.swap(false, Ordering::AcqRel) {
            let mut g = ctrl.state.lock().unwrap();
            routes = g.routes.clone();
            if g.config_gen != last_config_gen {
                last_config_gen = g.config_gen;
                hotkey.update_config(&g.hotkeys);
            }
            if g.desired_seq != last_seq {
                last_seq = g.desired_seq;
                desired_focus = g.desired_focus.clone();
                desired_reason = g.desired_reason;
                desired_detail = g.desired_detail.clone();
                initial_entry_hint = g.entry_hint.take();
                pending_return_info = g
                    .return_info
                    .take()
                    .and_then(|(s, info)| (s == last_seq).then_some(info));
            }
            let next_controlled = ctrl.controlled.load(Ordering::Acquire);
            let mut controlled_entry = None;
            let mut ack_controlled_seq = None;
            if g.controlled_seq != last_controlled_seq {
                last_controlled_seq = g.controlled_seq;
                controlled_entry = g.controlled_entry_edge.take();
                if next_controlled {
                    ack_controlled_seq = Some(last_controlled_seq);
                }
            }
            if desired_focus == FocusTarget::Local {
                g.ack_client_if_seq(last_seq, ok_resp);
            }
            drop(g);

            if next_controlled {
                if last_monitored != ALL_OUTER_EDGES {
                    last_monitored = ALL_OUTER_EDGES.to_vec();
                    if let Err(err) = backend.set_monitored_edges(&last_monitored)
                        && err.is_fatal()
                    {
                        worker_guard.disarm();
                        fatal.trigger("omniput-core-capture", &err.to_string());
                        break;
                    }
                }
                if !last_controlled || ack_controlled_seq.is_some() {
                    if !last_controlled {
                        flush_local_chain(&mut local_chain, &mut stage_cx, &emit_tx);
                    }
                    last_controlled = true;
                    if let Err(err) = backend.set_controlled_mode(ControlledState::Controlled {
                        entry_edge: controlled_entry,
                    }) && err.is_fatal()
                    {
                        worker_guard.disarm();
                        fatal.trigger("omniput-core-capture", &err.to_string());
                        break;
                    }
                }
                if let Some(c_seq) = ack_controlled_seq {
                    // Drain any immediate grant-time check (e.g. elevated foreground on Windows)
                    // before confirming readiness to place the cursor.
                    let mut blocked_at_grant = false;
                    let grant_res =
                        backend.dispatch_idle(Some(Duration::ZERO), &mut |ev| match ev {
                            IdleEvent::CannotInject(reason) => {
                                blocked_at_grant = true;
                                let _ = core_tx.send(CoreMsg::ControlledCannotInject {
                                    reason,
                                    detail: "blocked at moment control was granted".to_string(),
                                });
                                ControlFlow::Break(())
                            }
                            IdleEvent::PowerSuspend => {
                                blocked_at_grant = true;
                                let _ = core_tx.send(CoreMsg::PowerSuspend);
                                ControlFlow::Break(())
                            }
                            IdleEvent::PowerResume => {
                                blocked_at_grant = true;
                                let _ = core_tx.send(CoreMsg::PowerResume);
                                ControlFlow::Break(())
                            }
                            IdleEvent::EndSession => {
                                blocked_at_grant = true;
                                let _ = core_tx.send(CoreMsg::EndSession);
                                ControlFlow::Break(())
                            }
                            IdleEvent::EdgeHit(_)
                            | IdleEvent::Key(_)
                            | IdleEvent::LocalRemapKey { .. } => ControlFlow::Continue(()),
                        });
                    if let Err(err) = grant_res {
                        if err.is_fatal() {
                            worker_guard.disarm();
                            fatal.trigger("omniput-core-capture", &err.to_string());
                            break;
                        }
                        thread::sleep(idle_step);
                    }
                    if !blocked_at_grant {
                        let _ = core_tx.send(CoreMsg::CaptureControlledReady { seq: c_seq });
                    }
                }
            } else {
                if last_controlled {
                    last_controlled = false;
                    if let Err(err) = backend.set_controlled_mode(ControlledState::Local)
                        && err.is_fatal()
                    {
                        worker_guard.disarm();
                        fatal.trigger("omniput-core-capture", &err.to_string());
                        break;
                    }
                }
                let next_edges = routes.monitored_edges();
                if next_edges != last_monitored {
                    last_monitored = next_edges;
                    if let Err(err) = backend.set_monitored_edges(&last_monitored)
                        && err.is_fatal()
                    {
                        worker_guard.disarm();
                        fatal.trigger("omniput-core-capture", &err.to_string());
                        break;
                    }
                }
            }
        }

        let is_controlled = last_controlled || ctrl.controlled.load(Ordering::Acquire);
        let (mut target_to_grab, mut grab_reason, mut grab_detail) = if is_controlled {
            (None, FocusChangeReason::Unspecified, String::new())
        } else {
            match &desired_focus {
                FocusTarget::Remote { peer_fp, peer_name } => (
                    Some((*peer_fp, peer_name.clone())),
                    desired_reason,
                    desired_detail.clone(),
                ),
                FocusTarget::Local => (None, FocusChangeReason::Unspecified, String::new()),
            }
        };

        if target_to_grab.is_none() {
            let mut hit_to_report: Option<(Edge, f64)> = None;
            let mut cannot_inject: Option<CannotInjectReason> = None;
            let mut power_suspend = false;
            let mut power_resume = false;
            let mut end_session = false;
            let mut dispatch_timeout = idle_step;
            if !last_controlled
                && !ctrl.remap_paused.load(Ordering::Acquire)
                && let Some(dl) = local_chain.next_deadline()
            {
                dispatch_timeout =
                    dispatch_timeout.min(dl.saturating_duration_since(Instant::now()));
            }
            let idle_res = backend.dispatch_idle(Some(dispatch_timeout), &mut |ev| {
                if ctrl.shutdown.load(Ordering::Acquire) {
                    return ControlFlow::Break(());
                }
                // `dispatch_idle` already popped `ev` from the backend queue,
                // so never discard it when `ctrl.dirty` is set unless a
                // `Local <-> Controlled` transition is pending (in which case
                // `ev` belongs to the outgoing mode and must not trigger the
                // incoming mode).
                let dirty_now = ctrl.dirty.load(Ordering::Acquire);
                if dirty_now {
                    let mut g = ctrl.state.lock().unwrap();
                    routes = g.routes.clone();
                    if g.config_gen != last_config_gen {
                        last_config_gen = g.config_gen;
                        hotkey.update_config(&g.hotkeys);
                    }
                    if g.desired_seq != last_seq {
                        last_seq = g.desired_seq;
                        desired_focus = g.desired_focus.clone();
                        desired_reason = g.desired_reason;
                        desired_detail = g.desired_detail.clone();
                        if let Some(hint) = g.entry_hint.take() {
                            initial_entry_hint = Some(hint);
                        }
                        pending_return_info = g
                            .return_info
                            .take()
                            .and_then(|(s, info)| (s == last_seq).then_some(info));
                    }
                    if desired_focus == FocusTarget::Local {
                        g.ack_client_if_seq(last_seq, ok_resp);
                    }
                }
                let controlled_now = ctrl.controlled.load(Ordering::Acquire);
                if controlled_now != last_controlled {
                    return ControlFlow::Break(());
                }
                match ev {
                    IdleEvent::EdgeHit(hit) => {
                        if last_controlled {
                            hit_to_report = Some((hit.edge, hit.position));
                            return ControlFlow::Break(());
                        }
                        if let Some(FocusTarget::Remote { peer_fp, peer_name }) =
                            routes.connected_neighbor_on(&routes.local_name, edge_to_dir(hit.edge))
                        {
                            target_to_grab = Some((peer_fp, peer_name));
                            grab_reason = FocusChangeReason::EdgeCrossing;
                            grab_detail = "crossed screen edge".to_string();
                            initial_entry_hint = Some((hit.edge, hit.position));
                            return ControlFlow::Break(());
                        }
                    }
                    IdleEvent::Key(key_ev) => {
                        if !last_controlled
                            && let HotkeyOutcome::Consumed(Some(HotkeyAction::Switch(dir))) =
                                hotkey.on_event(key_ev)
                            && let Some(FocusTarget::Remote { peer_fp, peer_name }) =
                                routes.connected_neighbor_on(&routes.local_name, dir)
                        {
                            target_to_grab = Some((peer_fp, peer_name));
                            grab_reason = FocusChangeReason::Hotkey;
                            grab_detail = "focus switch hotkey".to_string();
                            initial_entry_hint = None;
                            return ControlFlow::Break(());
                        }
                    }
                    IdleEvent::LocalRemapKey { code, state } => {
                        if !last_controlled && !ctrl.remap_paused.load(Ordering::Acquire) {
                            stage_cx.clear();
                            local_chain.on_event(Event::Key { code, state }, &mut stage_cx);
                            for &emitted in stage_cx.as_slice() {
                                let _ = emit_tx.send(EmitCmd::LocalInject(emitted));
                            }
                            if local_chain.next_deadline().is_some() {
                                return ControlFlow::Break(());
                            }
                        }
                    }
                    IdleEvent::CannotInject(reason) => {
                        if last_controlled {
                            cannot_inject = Some(reason);
                            return ControlFlow::Break(());
                        }
                    }
                    IdleEvent::PowerSuspend => {
                        power_suspend = true;
                        return ControlFlow::Break(());
                    }
                    IdleEvent::PowerResume => {
                        power_resume = true;
                        return ControlFlow::Break(());
                    }
                    IdleEvent::EndSession => {
                        end_session = true;
                        return ControlFlow::Break(());
                    }
                }
                if dirty_now
                    || ctrl.dirty.load(Ordering::Acquire)
                    || ctrl.chains_dirty.load(Ordering::Acquire)
                    || ctrl.remap_paused.load(Ordering::Acquire) != source_pipeline.is_paused()
                {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            });
            if let Err(err) = idle_res {
                if err.is_fatal() {
                    worker_guard.disarm();
                    fatal.trigger("omniput-core-capture", &err.to_string());
                    break;
                }
                // Transient error: never busy-loop; wait at least `idle_step`.
                thread::sleep(idle_step);
                continue;
            }
            if !last_controlled
                && !ctrl.remap_paused.load(Ordering::Acquire)
                && let Some(dl) = local_chain.next_deadline()
            {
                let now = Instant::now();
                if now >= dl {
                    stage_cx.clear();
                    local_chain.on_tick(now, &mut stage_cx);
                    for &emitted in stage_cx.as_slice() {
                        let _ = emit_tx.send(EmitCmd::LocalInject(emitted));
                    }
                }
            }
            if end_session {
                flush_local_chain(&mut local_chain, &mut stage_cx, &emit_tx);
                guard.reset();
                hotkey.reset();
                backend.clear_held_state();
                let _ = core_tx.send(CoreMsg::EndSession);
                break;
            } else if power_suspend {
                flush_local_chain(&mut local_chain, &mut stage_cx, &emit_tx);
                guard.reset();
                hotkey.reset();
                backend.clear_held_state();
                let _ = core_tx.send(CoreMsg::PowerSuspend);
                continue;
            } else if power_resume {
                flush_local_chain(&mut local_chain, &mut stage_cx, &emit_tx);
                guard.reset();
                hotkey.reset();
                backend.clear_held_state();
                let _ = core_tx.send(CoreMsg::PowerResume);
                continue;
            } else if let Some(reason) = cannot_inject {
                let detail = match reason {
                    CannotInjectReason::HigherIntegrityForeground => {
                        "foreground window has higher integrity level"
                    }
                    CannotInjectReason::TargetLocked => "session locked or secure desktop active",
                    CannotInjectReason::EmitFailed => "emit backend failed to inject input",
                };
                let _ = core_tx.send(CoreMsg::ControlledCannotInject {
                    reason,
                    detail: detail.to_string(),
                });
            } else if let Some((edge, position)) = hit_to_report {
                let _ = core_tx.send(CoreMsg::ControlledEdgeHit { edge, position });
            }
        }

        if last_controlled || ctrl.controlled.load(Ordering::Acquire) {
            continue;
        }
        let Some((initial_fp, initial_name)) = target_to_grab else {
            continue;
        };
        let entry_hint = initial_entry_hint.take();
        pending_return_info = None;

        // Ensure target peer is still connected before acquiring exclusive grab.
        if !routes.connected_fps.contains(&initial_fp) {
            backend.clear_pending_edge_hit();
            let mut g = ctrl.state.lock().unwrap();
            if g.desired_seq == last_seq {
                g.ack_client_if_seq(last_seq, |req_id| {
                    error_resp(req_id, "target peer is not connected")
                });
                g.desired_focus = FocusTarget::Local;
                desired_focus = FocusTarget::Local;
            }
            continue;
        }

        // Release any held local remapped keys before entering an exclusive KVM grab,
        // and reset hotkey detector so modifiers released locally right after a
        // hotkey-initiated grab cannot combine with bare keys.
        flush_local_chain(&mut local_chain, &mut stage_cx, &emit_tx);
        guard.reset();
        hotkey.reset();

        let grab_deadline = max_grab.map(|d| clock.now() + d);

        struct GrabLoopState<'a> {
            active_fp: Fingerprint,
            active_name: String,
            announced_grab: bool,
            send_failed: bool,
            /// Why the last `send_input` failed, kept for the focus-return detail.
            send_error: Option<String>,
            local_return: Option<FocusReturnInfo>,
            local_keys_need_sync: bool,
            focus_gen: &'a mut u64,
            last_seq: &'a mut u64,
            last_controlled_seq: u64,
            last_config_gen: &'a mut u64,
            desired_focus: &'a mut FocusTarget,
            routes: &'a mut CaptureRoutes,
            last_monitored: &'a mut Vec<Edge>,
            source_pipeline: &'a mut SourcePipeline,
            local_chain: &'a mut StageChain,
            local_remap_keys: &'a mut EvdevBitset,
            chain_rx: &'a mpsc::Receiver<SourceChainUpdate>,
            hotkey: &'a mut HotkeyDetector,
            stage_cx: &'a mut StageCx,
            sent_keys: &'a mut EvdevBitset,
            sent_buttons: &'a mut EvdevBitset,
            scratch: &'a mut SendScratch,
        }

        impl GrabLoopState<'_> {
            fn sync_chains_and_pause(
                &mut self,
                ctrl: &SharedCaptureCtrl,
                net_node: &NetNode,
            ) -> bool {
                if ctrl.chains_dirty.swap(false, Ordering::AcqRel) {
                    let mut latest: Option<SourceChainUpdate> = None;
                    while let Ok(u) = self.chain_rx.try_recv() {
                        latest = Some(u);
                    }
                    if let Some(u) = latest {
                        self.stage_cx.clear();
                        self.source_pipeline.swap_rules(
                            Some(self.active_name.as_str()),
                            u.source_rules,
                            u.source_per_target,
                            self.stage_cx,
                        );
                        *self.local_chain = u.local_chain;
                        *self.local_remap_keys = u.local_remap_keys;
                        self.local_keys_need_sync = true;
                        if !self.forward_stage_output(net_node) {
                            return false;
                        }
                    }
                }
                let paused_now = ctrl.remap_paused.load(Ordering::Acquire);
                if paused_now != self.source_pipeline.is_paused() {
                    self.stage_cx.clear();
                    self.source_pipeline.set_paused(
                        Some(self.active_name.as_str()),
                        paused_now,
                        self.stage_cx,
                    );
                    self.local_keys_need_sync = true;
                    if !self.forward_stage_output(net_node) {
                        return false;
                    }
                }
                true
            }

            #[allow(clippy::too_many_arguments)]
            fn switch_target(
                &mut self,
                ctrl: &SharedCaptureCtrl,
                net_node: &NetNode,
                core_tx: &mpsc::Sender<CoreMsg>,
                new_fp: Fingerprint,
                new_name: String,
                entry_hint: Option<(Edge, f64)>,
                reason: FocusChangeReason,
                detail: String,
            ) {
                release_held_to_target(
                    net_node,
                    self.active_fp,
                    self.source_pipeline,
                    Some(self.active_name.as_str()),
                    self.sent_keys,
                    self.sent_buttons,
                    self.scratch,
                );
                let _ = net_node.send_focus_leave(&self.active_fp);
                self.active_fp = new_fp;
                self.active_name = new_name;
                {
                    let mut g = ctrl.state.lock().unwrap();
                    g.active_grab_fp = Some(self.active_fp);
                    g.sync_active_factor(&ctrl.active_factor);
                }
                self.stage_cx.clear();
                self.source_pipeline.on_focus_change(
                    Some(self.active_name.as_str()),
                    FocusChange::Gained,
                    self.stage_cx,
                );
                let _ = self.forward_stage_output(net_node);
                let _ = net_node.send_focus_enter(
                    &self.active_fp,
                    entry_hint.map(|(e, _)| edge_to_net(e)),
                    entry_hint.map_or(0.5, |(_, p)| p),
                );
                *self.focus_gen += 1;
                let _ = core_tx.send(CoreMsg::CaptureFocusChanged {
                    focus: FocusTarget::Remote {
                        peer_fp: self.active_fp,
                        peer_name: self.active_name.clone(),
                    },
                    seq: *self.focus_gen,
                    return_info: None,
                    reason,
                    detail,
                });
            }

            fn forward_stage_output(&mut self, net_node: &NetNode) -> bool {
                for &ev in self.stage_cx.as_slice() {
                    track_sent_held(ev, self.sent_keys, self.sent_buttons);
                    if let Err(err) = net_node.send_input(&self.active_fp, ev, self.scratch) {
                        self.send_failed = true;
                        self.send_error = Some(err.to_string());
                        return false;
                    }
                }
                true
            }
        }

        {
            let mut g = ctrl.state.lock().unwrap();
            g.active_grab_fp = Some(initial_fp);
            g.sync_active_factor(&ctrl.active_factor);
        }

        let _ = net_node.send_focus_enter(
            &initial_fp,
            entry_hint.map(|(e, _)| edge_to_net(e)),
            entry_hint.map_or(0.5, |(_, p)| p),
        );

        let mut loop_state = GrabLoopState {
            active_fp: initial_fp,
            active_name: initial_name,
            announced_grab: false,
            send_failed: false,
            send_error: None,
            local_return: None,
            local_keys_need_sync: false,
            focus_gen: &mut focus_gen,
            last_seq: &mut last_seq,
            last_controlled_seq,
            last_config_gen: &mut last_config_gen,
            desired_focus: &mut desired_focus,
            routes: &mut routes,
            last_monitored: &mut last_monitored,
            source_pipeline: &mut source_pipeline,
            local_chain: &mut local_chain,
            local_remap_keys: &mut local_remap_keys,
            chain_rx: &chain_rx,
            hotkey: &mut hotkey,
            stage_cx: &mut stage_cx,
            sent_keys: &mut sent_keys,
            sent_buttons: &mut sent_buttons,
            scratch: &mut scratch,
        };

        loop_state.stage_cx.clear();
        loop_state.source_pipeline.on_focus_change(
            Some(loop_state.active_name.as_str()),
            FocusChange::Gained,
            loop_state.stage_cx,
        );
        let pre_send_ok = loop_state.forward_stage_output(&net_node);
        let loop_cell = std::cell::RefCell::new(loop_state);

        let grab_res = if !pre_send_ok {
            loop_cell.borrow_mut().local_return = Some(FocusReturnInfo {
                reason: FocusReturnReason::CaptureFailed,
                detail: "failed to forward focus-gained input".to_string(),
                centered_cursor: true,
            });
            Ok(ExitReason::Stopped)
        } else {
            if entry_hint.is_none() {
                backend.clear_pending_edge_hit();
            }
            run_guarded_with_release_hint(
                &mut backend,
                &mut guard,
                |now| {
                    let mut st = loop_cell.borrow_mut();
                    if !st.announced_grab {
                        st.announced_grab = true;
                        *st.focus_gen += 1;
                        let mut g = ctrl.state.lock().unwrap();
                        g.ack_client_if_seq(*st.last_seq, ok_resp);
                        drop(g);
                        let _ = core_tx.send(CoreMsg::CaptureFocusChanged {
                            focus: FocusTarget::Remote {
                                peer_fp: st.active_fp,
                                peer_name: st.active_name.clone(),
                            },
                            seq: *st.focus_gen,
                            return_info: None,
                            reason: grab_reason,
                            detail: grab_detail.clone(),
                        });
                    }
                    if ctrl.dirty.load(Ordering::Acquire) {
                        return Some(Duration::ZERO);
                    }
                    let mut step = grab_step;
                    if let Some(dl) = grab_deadline {
                        step = step.min(dl.saturating_duration_since(clock.now()));
                    }
                    if let Some(stage_dl) = st
                        .source_pipeline
                        .next_deadline(Some(st.active_name.as_str()))
                    {
                        step = step.min(stage_dl.saturating_duration_since(now));
                    }
                    Some(step)
                },
                |now| {
                    let mut st = loop_cell.borrow_mut();
                    if ctrl.shutdown.load(Ordering::Acquire) {
                        st.local_return = Some(FocusReturnInfo {
                            reason: FocusReturnReason::DaemonShutdown,
                            detail: "daemon shutting down".to_string(),
                            centered_cursor: true,
                        });
                        return GrabControl::ReleaseCenter;
                    }
                    if let Some(dl) = grab_deadline
                        && clock.now() >= dl
                    {
                        st.local_return = Some(FocusReturnInfo {
                            reason: FocusReturnReason::MaxGrab,
                            detail: "--max-grab timeout reached".to_string(),
                            centered_cursor: true,
                        });
                        return GrabControl::ReleaseCenter;
                    }

                    if ctrl.dirty.swap(false, Ordering::AcqRel) {
                        let mut g = ctrl.state.lock().unwrap();
                        *st.routes = g.routes.clone();
                        if g.config_gen != *st.last_config_gen {
                            *st.last_config_gen = g.config_gen;
                            st.hotkey.update_config(&g.hotkeys);
                        }
                        let seq_changed = g.desired_seq != *st.last_seq;
                        let mut next_entry_hint = None;
                        let mut release_hint = None;
                        let mut ret_info = None;
                        if seq_changed {
                            *st.last_seq = g.desired_seq;
                            *st.desired_focus = g.desired_focus.clone();
                            desired_reason = g.desired_reason;
                            desired_detail = g.desired_detail.clone();
                            next_entry_hint = g.entry_hint.take();
                            release_hint = g.release_hint.take();
                            ret_info = g
                                .return_info
                                .take()
                                .and_then(|(s, info)| (s == *st.last_seq).then_some(info));
                        }
                        let controlled_changed = g.controlled_seq != st.last_controlled_seq;
                        g.ack_client_if_seq(*st.last_seq, ok_resp);
                        drop(g);

                        if controlled_changed {
                            ctrl.dirty.store(true, Ordering::Release);
                        }

                        if !ctrl.controlled.load(Ordering::Acquire) {
                            let next_edges = st.routes.monitored_edges();
                            if next_edges != *st.last_monitored {
                                *st.last_monitored = next_edges;
                            }
                        }

                        if seq_changed {
                            let desired = st.desired_focus.clone();
                            match desired {
                                FocusTarget::Local => {
                                    st.local_return = ret_info;
                                    return match release_hint {
                                        Some(ReleaseCursorHint::Edge { edge, position }) => {
                                            GrabControl::ReleaseAt { edge, position }
                                        }
                                        Some(ReleaseCursorHint::Center) => {
                                            GrabControl::ReleaseCenter
                                        }
                                        None => GrabControl::Release,
                                    };
                                }
                                FocusTarget::Remote { peer_fp, peer_name } => {
                                    if peer_fp != st.active_fp {
                                        st.switch_target(
                                            &ctrl,
                                            &net_node,
                                            &core_tx,
                                            peer_fp,
                                            peer_name,
                                            next_entry_hint,
                                            desired_reason,
                                            desired_detail.clone(),
                                        );
                                    }
                                }
                            }
                        }
                    }

                    if !st.routes.connected_fps.contains(&st.active_fp) {
                        st.local_return = Some(FocusReturnInfo {
                            reason: FocusReturnReason::TargetDisconnected,
                            detail: "peer disconnected".to_string(),
                            centered_cursor: true,
                        });
                        return GrabControl::ReleaseCenter;
                    }

                    if !st.sync_chains_and_pause(&ctrl, &net_node) {
                        st.local_return = Some(FocusReturnInfo {
                            reason: FocusReturnReason::CaptureFailed,
                            detail: send_failure_detail(st.send_error.as_deref()),
                            centered_cursor: true,
                        });
                        return GrabControl::ReleaseCenter;
                    }

                    if let Some(dl) = st
                        .source_pipeline
                        .next_deadline(Some(st.active_name.as_str()))
                        && now >= dl
                    {
                        let st = &mut *st;
                        st.stage_cx.clear();
                        st.source_pipeline
                            .on_tick(Some(st.active_name.as_str()), now, st.stage_cx);
                        if !st.forward_stage_output(&net_node) {
                            st.local_return = Some(FocusReturnInfo {
                                reason: FocusReturnReason::CaptureFailed,
                                detail: send_failure_detail(st.send_error.as_deref()),
                                centered_cursor: true,
                            });
                            return GrabControl::ReleaseCenter;
                        }
                    }
                    GrabControl::Continue
                },
                |raw| {
                    let mut st = loop_cell.borrow_mut();
                    let st = &mut *st;
                    if ctrl.shutdown.load(Ordering::Acquire) {
                        st.local_return = Some(FocusReturnInfo {
                            reason: FocusReturnReason::DaemonShutdown,
                            detail: "daemon shutting down".to_string(),
                            centered_cursor: true,
                        });
                        return GrabControl::ReleaseCenter;
                    }
                    if let Some(dl) = grab_deadline
                        && clock.now() >= dl
                    {
                        st.local_return = Some(FocusReturnInfo {
                            reason: FocusReturnReason::MaxGrab,
                            detail: "--max-grab timeout reached".to_string(),
                            centered_cursor: true,
                        });
                        return GrabControl::ReleaseCenter;
                    }

                    if (ctrl.chains_dirty.load(Ordering::Acquire)
                        || ctrl.remap_paused.load(Ordering::Acquire)
                            != st.source_pipeline.is_paused())
                        && !st.sync_chains_and_pause(&ctrl, &net_node)
                    {
                        st.local_return = Some(FocusReturnInfo {
                            reason: FocusReturnReason::CaptureFailed,
                            detail: send_failure_detail(st.send_error.as_deref()),
                            centered_cursor: true,
                        });
                        return GrabControl::ReleaseCenter;
                    }

                    st.stage_cx.clear();
                    st.source_pipeline
                        .on_event(Some(st.active_name.as_str()), raw, st.stage_cx);
                    let mut idx = 0usize;
                    while idx < st.stage_cx.len() {
                        let ev = st.stage_cx.as_slice()[idx];
                        idx += 1;
                        match st.hotkey.on_event(ev) {
                            HotkeyOutcome::Consumed(Some(HotkeyAction::Home)) => {
                                st.local_return = Some(FocusReturnInfo {
                                    reason: FocusReturnReason::Hotkey,
                                    detail: "focus home hotkey".to_string(),
                                    centered_cursor: false,
                                });
                                return GrabControl::Release;
                            }
                            HotkeyOutcome::Consumed(Some(HotkeyAction::Switch(dir))) => {
                                match st.routes.connected_neighbor_on(&st.active_name, dir) {
                                    Some(FocusTarget::Local) => {
                                        st.local_return = Some(FocusReturnInfo {
                                            reason: FocusReturnReason::Hotkey,
                                            detail: "focus switch hotkey".to_string(),
                                            centered_cursor: false,
                                        });
                                        return GrabControl::Release;
                                    }
                                    Some(FocusTarget::Remote { peer_fp, peer_name })
                                        if peer_fp != st.active_fp =>
                                    {
                                        st.switch_target(
                                            &ctrl,
                                            &net_node,
                                            &core_tx,
                                            peer_fp,
                                            peer_name,
                                            None,
                                            FocusChangeReason::Hotkey,
                                            "focus switch hotkey".to_string(),
                                        );
                                    }
                                    _ => {}
                                }
                            }
                            HotkeyOutcome::Consumed(None) => {}
                            HotkeyOutcome::Pass => {
                                track_sent_held(ev, st.sent_keys, st.sent_buttons);
                                if let Err(err) = net_node.send_input(&st.active_fp, ev, st.scratch)
                                {
                                    st.send_failed = true;
                                    st.local_return = Some(FocusReturnInfo {
                                        reason: FocusReturnReason::CaptureFailed,
                                        detail: send_failure_detail(Some(&err.to_string())),
                                        centered_cursor: true,
                                    });
                                    return GrabControl::ReleaseCenter;
                                }
                            }
                        }
                    }
                    GrabControl::Continue
                },
            )
        };

        let final_state = loop_cell.into_inner();
        let active_fp = final_state.active_fp;
        let active_name = final_state.active_name;
        let announced_grab = final_state.announced_grab;
        let send_failed = final_state.send_failed;
        let local_keys_need_sync = final_state.local_keys_need_sync;
        let mut final_return_info = final_state.local_return;

        let mut grab_fatal_err: Option<String> = None;
        match &grab_res {
            Ok(ExitReason::EmergencyHome) => {
                final_return_info = Some(match guard.last_trigger() {
                    Some(EmergencyTrigger::Mouse) => FocusReturnInfo {
                        reason: FocusReturnReason::EmergencyMouse,
                        detail: "mouse left+right 2s hold".to_string(),
                        centered_cursor: true,
                    },
                    Some(EmergencyTrigger::Keyboard) | None => FocusReturnInfo {
                        reason: FocusReturnReason::EmergencyKeyboard,
                        detail: "keyboard emergency sequence".to_string(),
                        centered_cursor: true,
                    },
                });
            }
            Ok(ExitReason::Stopped) => {
                if final_return_info.is_none() {
                    final_return_info = pending_return_info.take();
                }
            }
            Err(err) => {
                // GrabGuard has already dropped and released the OS grab here.
                final_return_info = Some(FocusReturnInfo {
                    reason: FocusReturnReason::CaptureFailed,
                    detail: err.to_string(),
                    centered_cursor: true,
                });
                let mut g = ctrl.state.lock().unwrap();
                g.ack_client_if_seq(last_seq, |req_id| error_resp(req_id, &err.to_string()));
                if err.is_fatal() {
                    grab_fatal_err = Some(err.to_string());
                }
            }
        }

        guard.reset();
        hotkey.reset();
        backend.clear_held_state();
        let target_already_lost = matches!(
            final_return_info.as_ref().map(|i| i.reason),
            Some(
                FocusReturnReason::TargetDisconnected
                    | FocusReturnReason::TargetShutdown
                    | FocusReturnReason::PeerTimeout
            )
        );
        if !send_failed && !target_already_lost && routes.connected_fps.contains(&active_fp) {
            release_held_to_target(
                &net_node,
                active_fp,
                &mut source_pipeline,
                Some(active_name.as_str()),
                &mut sent_keys,
                &mut sent_buttons,
                &mut scratch,
            );
            let _ = net_node.send_focus_leave(&active_fp);
        } else {
            sent_keys.clear();
            sent_buttons.clear();
            stage_cx.clear();
            source_pipeline.on_focus_change(
                Some(active_name.as_str()),
                FocusChange::Lost,
                &mut stage_cx,
            );
        }

        // Return desired_focus to Local unless a newer GoPeer command superseded it.
        {
            let mut g = ctrl.state.lock().unwrap();
            g.active_grab_fp = None;
            g.sync_active_factor(&ctrl.active_factor);
            if g.desired_seq == last_seq {
                g.desired_focus = FocusTarget::Local;
                desired_focus = FocusTarget::Local;
                if !announced_grab && send_failed {
                    g.ack_client_if_seq(last_seq, |req_id| {
                        error_resp(req_id, "failed to forward focus-gained input")
                    });
                } else {
                    g.ack_client_if_seq(last_seq, ok_resp);
                }
            }
        }

        if announced_grab {
            focus_gen += 1;
            let (reason, detail) = final_return_info.as_ref().map_or_else(
                || (FocusChangeReason::Unspecified, String::new()),
                |info| {
                    (
                        return_reason_to_change_reason(info.reason),
                        info.detail.clone(),
                    )
                },
            );
            let _ = core_tx.send(CoreMsg::CaptureFocusChanged {
                focus: FocusTarget::Local,
                seq: focus_gen,
                return_info: final_return_info,
                reason,
                detail,
            });
        }
        if let Some(err_msg) = grab_fatal_err {
            worker_guard.disarm();
            fatal.trigger("omniput-core-capture", &err_msg);
            break;
        }
        if grab_res.is_err() {
            // Transient grab/capture failure: back off before retrying.
            thread::sleep(idle_step);
        }
        if local_keys_need_sync
            && let Err(err) =
                sync_local_remap_keys(&mut backend, &local_remap_keys, source_pipeline.is_paused())
            && err.is_fatal()
        {
            worker_guard.disarm();
            fatal.trigger("omniput-core-capture", &err.to_string());
            break;
        }
        if !ctrl.controlled.load(Ordering::Acquire)
            && let Err(err) = backend.set_monitored_edges(&last_monitored)
            && err.is_fatal()
        {
            worker_guard.disarm();
            fatal.trigger("omniput-core-capture", &err.to_string());
            break;
        }
    }

    // Flush any pending ack if shutting down.
    let mut g = ctrl.state.lock().unwrap();
    if let Some((_, req_id, client)) = g.pending_client_ack.take() {
        client.send_response(error_resp(req_id, "daemon shutting down"));
    }
    worker_guard.disarm();
}

fn track_sent_held(ev: Event, keys: &mut EvdevBitset, buttons: &mut EvdevBitset) {
    match ev {
        Event::Key {
            code,
            state: KeyState::Press,
        } => keys.insert(code.raw()),
        Event::Key {
            code,
            state: KeyState::Release,
        } => keys.remove(code.raw()),
        Event::Button {
            code,
            state: KeyState::Press,
        } => buttons.insert(code.raw()),
        Event::Button {
            code,
            state: KeyState::Release,
        } => buttons.remove(code.raw()),
        Event::PointerMotion { .. } | Event::Scroll { .. } => {}
    }
}

fn release_held_to_target(
    net_node: &NetNode,
    peer_fp: Fingerprint,
    source_pipeline: &mut SourcePipeline,
    active_target: Option<&str>,
    sent_keys: &mut EvdevBitset,
    sent_buttons: &mut EvdevBitset,
    scratch: &mut SendScratch,
) {
    let mut cx = StageCx::new();
    source_pipeline.on_focus_change(active_target, FocusChange::Lost, &mut cx);
    for &ev in cx.as_slice() {
        track_sent_held(ev, sent_keys, sent_buttons);
        let _ = net_node.send_input(&peer_fp, ev, scratch);
    }

    let mut codes = Vec::with_capacity(16);
    sent_keys.collect_u32_into(&mut codes);
    for code in codes.drain(..) {
        let _ = net_node.send_input(
            &peer_fp,
            Event::Key {
                code: KeyCode::from_raw(code as u16),
                state: KeyState::Release,
            },
            scratch,
        );
    }
    sent_buttons.collect_u32_into(&mut codes);
    for code in codes.drain(..) {
        let _ = net_node.send_input(
            &peer_fp,
            Event::Button {
                code: omniput_proto::ButtonCode::from_raw(code as u16),
                state: KeyState::Release,
            },
            scratch,
        );
    }
    sent_keys.clear();
    sent_buttons.clear();
}

fn run_env_thread<R, RF>(
    make_reader: RF,
    shutdown: Arc<AtomicBool>,
    core_tx: mpsc::Sender<CoreMsg>,
    ready_tx: mpsc::SyncSender<Result<Arc<dyn EnvironmentReaderWaker>, String>>,
    idle_step: Duration,
    fatal: Arc<FatalState>,
) where
    R: PointerEnvironmentReader + 'static,
    RF: FnOnce() -> Result<R, <R as PointerEnvironmentReader>::Error>,
{
    let mut worker_guard = WorkerGuard::new("omniput-core-env", Arc::clone(&fatal));
    let mut reader = match make_reader() {
        Ok(r) => r,
        Err(err) => {
            worker_guard.disarm();
            let _ = ready_tx.send(Err(err.to_string()));
            return;
        }
    };
    let waker: Arc<dyn EnvironmentReaderWaker> = Arc::new(reader.waker());
    let _ = ready_tx.send(Ok(waker));

    let mut last_sent: Option<PointerEnvironment> = None;

    while !shutdown.load(Ordering::Acquire) {
        let env = reader.read_environment();
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        if last_sent.as_ref() != Some(&env) {
            last_sent = Some(env.clone());
            if core_tx.send(CoreMsg::LocalPointerEnv(env)).is_err() {
                break;
            }
        }
        match reader.wait_for_change() {
            Ok(ControlFlow::Continue(())) => {}
            Ok(ControlFlow::Break(())) => {
                if !shutdown.load(Ordering::Acquire) {
                    worker_guard.disarm();
                    fatal.trigger("omniput-core-env", "environment reader closed unexpectedly");
                    return;
                }
                break;
            }
            Err(err) => {
                if err.is_fatal() {
                    worker_guard.disarm();
                    fatal.trigger("omniput-core-env", &err.to_string());
                    return;
                }
                thread::sleep(idle_step);
            }
        }
    }
    worker_guard.disarm();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveKeyRepeat {
    code: KeyCode,
    interval: Duration,
    next_deadline: Instant,
}

/// Pure, allocation-free state machine driving synthesized typematic key repeat
/// on the emit thread for backends that return `Some(KeyRepeat)`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct KeyRepeatState {
    active: Option<ActiveKeyRepeat>,
}

impl KeyRepeatState {
    pub(crate) const fn new() -> Self {
        Self { active: None }
    }

    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.active.map(|a| a.next_deadline)
    }

    pub(crate) fn repeating_key(&self) -> Option<KeyCode> {
        self.active.map(|a| a.code)
    }

    pub(crate) fn stop(&mut self) {
        self.active = None;
    }

    pub(crate) fn on_event(&mut self, event: Event, repeat: Option<KeyRepeat>, now: Instant) {
        match event {
            Event::Key {
                code,
                state: KeyState::Press,
            } => {
                self.active = repeat.map(|params| ActiveKeyRepeat {
                    code,
                    interval: params.interval,
                    next_deadline: now + params.delay,
                });
            }
            Event::Key {
                code,
                state: KeyState::Release,
            } => {
                if self.active.is_some_and(|a| a.code == code) {
                    self.active = None;
                }
            }
            Event::Button { .. } | Event::PointerMotion { .. } | Event::Scroll { .. } => {}
        }
    }

    pub(crate) fn on_tick(&mut self, now: Instant) -> Option<Event> {
        let active = self.active.as_mut()?;
        if now < active.next_deadline {
            return None;
        }
        let code = active.code;
        if active.interval.is_zero() {
            self.active = None;
        } else {
            // Advance phase-aligned past `now` without burst catch-up after stalls.
            let mut next = active.next_deadline + active.interval;
            if next <= now {
                let elapsed = now.saturating_duration_since(active.next_deadline);
                let steps = elapsed.as_nanos() / active.interval.as_nanos() + 1;
                let advance = active
                    .interval
                    .saturating_mul(steps.min(u128::from(u32::MAX)) as u32);
                next = active.next_deadline + advance;
                if next <= now {
                    next = now + active.interval;
                }
            }
            active.next_deadline = next;
        }
        Some(Event::Key {
            code,
            state: KeyState::Press,
        })
    }
}

fn handle_emit_error<E: EmitBackend>(
    err: E::Error,
    emit: &mut E,
    target_chain: &mut StageChain,
    key_repeat: &mut KeyRepeatState,
    core_tx: &mpsc::Sender<CoreMsg>,
) -> Option<String> {
    // Release all held keys/buttons and notify controller on any emit error.
    let _ = emit.release_all();
    key_repeat.stop();
    let mut tmp = StageCx::new();
    target_chain.on_focus_change(FocusChange::Lost, &mut tmp);
    if err.is_fatal() {
        Some(err.to_string())
    } else {
        let _ = core_tx.send(CoreMsg::ControlledCannotInject {
            reason: CannotInjectReason::EmitFailed,
            detail: err.to_string(),
        });
        None
    }
}

fn emit_stage_slice<E: EmitBackend>(
    events: &[Event],
    emit: &mut E,
    target_chain: &mut StageChain,
    key_repeat: &mut KeyRepeatState,
    measure_tap: &PointerMeasureTap,
    core_tx: &mpsc::Sender<CoreMsg>,
    now: Option<Instant>,
) -> Option<String> {
    for &out_ev in events {
        if let Event::PointerMotion { dx, dy } = out_ev {
            measure_tap.push_emit_motion(dx, dy);
        }
        if let Err(err) = emit.emit(out_ev) {
            return handle_emit_error(err, emit, target_chain, key_repeat, core_tx);
        }
        match out_ev {
            Event::Key {
                code,
                state: KeyState::Press,
            } => {
                let repeat = if emit.is_key_held(code) {
                    emit.key_repeat()
                } else {
                    None
                };
                if repeat.is_some() {
                    key_repeat.on_event(out_ev, repeat, now.unwrap_or_else(Instant::now));
                } else {
                    key_repeat.stop();
                }
            }
            Event::Key {
                state: KeyState::Release,
                ..
            } => {
                key_repeat.on_event(out_ev, None, now.unwrap_or_else(Instant::now));
            }
            Event::Button { .. } | Event::PointerMotion { .. } | Event::Scroll { .. } => {}
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn run_emit_thread<E, EF>(
    make_emit: EF,
    mut target_chain: StageChain,
    rx: mpsc::Receiver<EmitCmd>,
    measure_tap: Arc<PointerMeasureTap>,
    core_tx: mpsc::Sender<CoreMsg>,
    ready_tx: mpsc::SyncSender<Result<(), String>>,
    ctrl: Arc<SharedCaptureCtrl>,
    fatal: Arc<FatalState>,
) where
    E: EmitBackend + 'static,
    EF: FnOnce() -> Result<E, <E as EmitBackend>::Error>,
{
    let mut worker_guard = WorkerGuard::new("omniput-core-emit", Arc::clone(&fatal));
    let mut emit = match make_emit() {
        Ok(mut b) => {
            b.set_pointer_measure_tap(Some(Arc::clone(&measure_tap)));
            let alert_tx = core_tx.clone();
            b.set_alert_sink(Some(Arc::new(move |alert| match alert {
                EmitAlert::CannotInject { reason, detail } => {
                    let _ = alert_tx.send(CoreMsg::ControlledCannotInject { reason, detail });
                }
            })));
            b
        }
        Err(err) => {
            worker_guard.disarm();
            let _ = ready_tx.send(Err(err.to_string()));
            return;
        }
    };
    let _ = ready_tx.send(Ok(()));

    let mut stage_cx = StageCx::new();
    let mut key_repeat = KeyRepeatState::new();
    let mut remap_paused = ctrl.remap_paused.load(Ordering::Acquire);

    loop {
        let chain_dl = if remap_paused {
            None
        } else {
            target_chain.next_deadline()
        };
        if let Some(dl) = chain_dl {
            let now = Instant::now();
            if now >= dl {
                stage_cx.clear();
                target_chain.on_tick(now, &mut stage_cx);
                if let Some(msg) = emit_stage_slice(
                    stage_cx.as_slice(),
                    &mut emit,
                    &mut target_chain,
                    &mut key_repeat,
                    &measure_tap,
                    &core_tx,
                    Some(now),
                ) {
                    worker_guard.disarm();
                    fatal.trigger("omniput-core-emit", &msg);
                    return;
                }
                continue;
            }
        }
        let repeat_dl = key_repeat.next_deadline();
        let next_dl = match (chain_dl, repeat_dl) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let cmd = match next_dl {
            Some(dl) => {
                let rem = dl.saturating_duration_since(Instant::now());
                match rx.recv_timeout(rem) {
                    Ok(c) => c,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let now = Instant::now();
                        if chain_dl.is_some_and(|d| d <= now) {
                            stage_cx.clear();
                            target_chain.on_tick(now, &mut stage_cx);
                            if let Some(msg) = emit_stage_slice(
                                stage_cx.as_slice(),
                                &mut emit,
                                &mut target_chain,
                                &mut key_repeat,
                                &measure_tap,
                                &core_tx,
                                Some(now),
                            ) {
                                worker_guard.disarm();
                                fatal.trigger("omniput-core-emit", &msg);
                                return;
                            }
                        }
                        if let Some(code) = key_repeat.repeating_key()
                            && !emit.is_key_held(code)
                        {
                            key_repeat.stop();
                        }
                        if let Some(repeat_ev) = key_repeat.on_tick(now) {
                            if let Err(err) = emit.emit(repeat_ev) {
                                if let Some(msg) = handle_emit_error(
                                    err,
                                    &mut emit,
                                    &mut target_chain,
                                    &mut key_repeat,
                                    &core_tx,
                                ) {
                                    worker_guard.disarm();
                                    fatal.trigger("omniput-core-emit", &msg);
                                    return;
                                }
                            } else if let Event::Key { code, .. } = repeat_ev
                                && !emit.is_key_held(code)
                            {
                                key_repeat.stop();
                            }
                        }
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        key_repeat.stop();
                        emit.set_controlled_mode(false);
                        let _ = emit.release_all();
                        if !ctrl.shutdown.load(Ordering::Acquire) {
                            worker_guard.disarm();
                            fatal.trigger("omniput-core-emit", "emit channel disconnected");
                            return;
                        }
                        break;
                    }
                }
            }
            None => match rx.recv() {
                Ok(c) => c,
                Err(_) => {
                    key_repeat.stop();
                    emit.set_controlled_mode(false);
                    let _ = emit.release_all();
                    if !ctrl.shutdown.load(Ordering::Acquire) {
                        worker_guard.disarm();
                        fatal.trigger("omniput-core-emit", "emit channel disconnected");
                        return;
                    }
                    break;
                }
            },
        };

        match cmd {
            EmitCmd::SetControlled(controlled) => {
                key_repeat.stop();
                emit.set_controlled_mode(controlled);
            }
            EmitCmd::PlaceCursor { edge, position } => {
                measure_tap.push_emit_reset();
                if let Err(err) = emit.place_cursor(edge, position) {
                    let _ = emit.release_all();
                    key_repeat.stop();
                    if err.is_fatal() {
                        worker_guard.disarm();
                        fatal.trigger("omniput-core-emit", &err.to_string());
                        return;
                    }
                    let _ = core_tx.send(CoreMsg::ControlledCannotInject {
                        reason: CannotInjectReason::EmitFailed,
                        detail: err.to_string(),
                    });
                }
            }
            EmitCmd::CenterCursor => {
                measure_tap.push_emit_reset();
                if let Err(err) = emit.center_cursor() {
                    let _ = emit.release_all();
                    key_repeat.stop();
                    if err.is_fatal() {
                        worker_guard.disarm();
                        fatal.trigger("omniput-core-emit", &err.to_string());
                        return;
                    }
                    let _ = core_tx.send(CoreMsg::ControlledCannotInject {
                        reason: CannotInjectReason::EmitFailed,
                        detail: err.to_string(),
                    });
                }
            }
            EmitCmd::Input(ev) => {
                stage_cx.clear();
                if remap_paused {
                    stage_cx.emit(ev);
                } else {
                    target_chain.on_event(ev, &mut stage_cx);
                }
                if let Some(msg) = emit_stage_slice(
                    stage_cx.as_slice(),
                    &mut emit,
                    &mut target_chain,
                    &mut key_repeat,
                    &measure_tap,
                    &core_tx,
                    None,
                ) {
                    worker_guard.disarm();
                    fatal.trigger("omniput-core-emit", &msg);
                    return;
                }
            }
            EmitCmd::LocalInject(ev) => {
                // Local-PC remap injection: emit directly without running the
                // remote `target_chain`, altering `Controlled` state, or
                // starting remote-control key-repeat timers (the local OS
                // keyboard driver already generates repeat key-downs for held
                // physical keys).
                if let Err(err) = emit.emit(ev)
                    && err.is_fatal()
                {
                    worker_guard.disarm();
                    fatal.trigger("omniput-core-emit", &err.to_string());
                    return;
                }
            }
            EmitCmd::UpdateTargetChain(next_chain) => {
                if !remap_paused {
                    stage_cx.clear();
                    target_chain.on_focus_change(FocusChange::Lost, &mut stage_cx);
                    if !stage_cx.is_empty()
                        && let Some(msg) = emit_stage_slice(
                            stage_cx.as_slice(),
                            &mut emit,
                            &mut target_chain,
                            &mut key_repeat,
                            &measure_tap,
                            &core_tx,
                            None,
                        )
                    {
                        worker_guard.disarm();
                        fatal.trigger("omniput-core-emit", &msg);
                        return;
                    }
                }
                target_chain = next_chain;
            }
            EmitCmd::SetRemapPaused(paused) => {
                if paused && !remap_paused {
                    stage_cx.clear();
                    target_chain.on_focus_change(FocusChange::Lost, &mut stage_cx);
                    if !stage_cx.is_empty()
                        && let Some(msg) = emit_stage_slice(
                            stage_cx.as_slice(),
                            &mut emit,
                            &mut target_chain,
                            &mut key_repeat,
                            &measure_tap,
                            &core_tx,
                            None,
                        )
                    {
                        worker_guard.disarm();
                        fatal.trigger("omniput-core-emit", &msg);
                        return;
                    }
                }
                remap_paused = paused;
            }
            EmitCmd::ReleaseAll => {
                key_repeat.stop();
                stage_cx.clear();
                target_chain.on_focus_change(FocusChange::Lost, &mut stage_cx);
                if let Err(err) = emit.release_all()
                    && err.is_fatal()
                {
                    worker_guard.disarm();
                    fatal.trigger("omniput-core-emit", &err.to_string());
                    return;
                }
            }
            EmitCmd::StartPointerMeasure(reply) => {
                emit.set_pointer_measuring(true);
                let _ = reply.send(());
            }
            EmitCmd::StopPointerMeasure(reply) => {
                emit.set_pointer_measuring(false);
                let _ = reply.send(());
            }
            EmitCmd::Shutdown => {
                key_repeat.stop();
                emit.set_controlled_mode(false);
                emit.set_pointer_measuring(false);
                let _ = emit.release_all();
                break;
            }
        }
    }
    worker_guard.disarm();
}

const fn return_reason_to_change_reason(reason: FocusReturnReason) -> FocusChangeReason {
    match reason {
        FocusReturnReason::Unspecified => FocusChangeReason::Unspecified,
        FocusReturnReason::EdgeCrossing => FocusChangeReason::EdgeCrossing,
        FocusReturnReason::EmergencyMouse => FocusChangeReason::EmergencyMouse,
        FocusReturnReason::EmergencyKeyboard => FocusChangeReason::EmergencyKeyboard,
        FocusReturnReason::Hotkey => FocusChangeReason::Hotkey,
        FocusReturnReason::CliOrIpc => FocusChangeReason::CliOrIpc,
        FocusReturnReason::PeerTimeout => FocusChangeReason::PeerTimeout,
        FocusReturnReason::TargetHigherIntegrity => FocusChangeReason::TargetHigherIntegrity,
        FocusReturnReason::TargetEmitFailed => FocusChangeReason::TargetEmitFailed,
        FocusReturnReason::TargetShutdown => FocusChangeReason::TargetShutdown,
        FocusReturnReason::TargetDisconnected => FocusChangeReason::TargetDisconnected,
        FocusReturnReason::CaptureFailed => FocusChangeReason::CaptureFailed,
        FocusReturnReason::MaxGrab => FocusChangeReason::MaxGrab,
        FocusReturnReason::DaemonShutdown => FocusChangeReason::DaemonShutdown,
        FocusReturnReason::TargetLocked => FocusChangeReason::TargetLocked,
    }
}

const fn focus_return_reason_label(reason: FocusReturnReason) -> &'static str {
    match reason {
        FocusReturnReason::Unspecified => "unspecified",
        FocusReturnReason::EdgeCrossing => "edge-crossing",
        FocusReturnReason::EmergencyMouse => "emergency-mouse",
        FocusReturnReason::EmergencyKeyboard => "emergency-keyboard",
        FocusReturnReason::Hotkey => "hotkey",
        FocusReturnReason::CliOrIpc => "cli-or-ipc",
        FocusReturnReason::PeerTimeout => "peer-timeout",
        FocusReturnReason::TargetHigherIntegrity => "target-higher-integrity",
        FocusReturnReason::TargetLocked => "target-locked",
        FocusReturnReason::TargetEmitFailed => "target-emit-failed",
        FocusReturnReason::TargetShutdown => "target-shutdown",
        FocusReturnReason::TargetDisconnected => "target-disconnected",
        FocusReturnReason::CaptureFailed => "capture-failed",
        FocusReturnReason::MaxGrab => "max-grab",
        FocusReturnReason::DaemonShutdown => "daemon-shutdown",
    }
}

const fn dir_to_edge(dir: LayoutDirection) -> Edge {
    match dir {
        LayoutDirection::Left => Edge::Left,
        LayoutDirection::Right => Edge::Right,
        LayoutDirection::Up => Edge::Top,
        LayoutDirection::Down => Edge::Bottom,
    }
}

const fn edge_to_dir(edge: Edge) -> LayoutDirection {
    match edge {
        Edge::Left => LayoutDirection::Left,
        Edge::Right => LayoutDirection::Right,
        Edge::Top => LayoutDirection::Up,
        Edge::Bottom => LayoutDirection::Down,
    }
}

const fn edge_to_net(edge: Edge) -> NetEdge {
    match edge {
        Edge::Left => NetEdge::Left,
        Edge::Right => NetEdge::Right,
        Edge::Top => NetEdge::Top,
        Edge::Bottom => NetEdge::Bottom,
    }
}

const fn net_to_edge(edge: NetEdge) -> Edge {
    match edge {
        NetEdge::Left | NetEdge::Unspecified => Edge::Left,
        NetEdge::Right => Edge::Right,
        NetEdge::Top => Edge::Top,
        NetEdge::Bottom => Edge::Bottom,
    }
}

fn normalize_config_path(path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        return path;
    }
    match std::env::current_dir() {
        Ok(cwd) => cwd.join(path),
        Err(_) => path,
    }
}

fn focus_to_proto(focus: &FocusTarget) -> FocusState {
    match focus {
        FocusTarget::Local => FocusState {
            kind: FocusKind::Local as i32,
            peer_name: String::new(),
            peer_fingerprint: String::new(),
        },
        FocusTarget::Remote { peer_fp, peer_name } => FocusState {
            kind: FocusKind::Remote as i32,
            peer_name: peer_name.clone(),
            peer_fingerprint: peer_fp.to_hex(),
        },
    }
}

fn adj_to_proto(adj: &LayoutAdjacency) -> ipc::LayoutAdjacency {
    ipc::LayoutAdjacency {
        first: adj.first.clone(),
        axis: match adj.axis {
            LayoutAxis::Horizontal => ipc::LayoutAxis::Horizontal as i32,
            LayoutAxis::Vertical => ipc::LayoutAxis::Vertical as i32,
        },
        second: adj.second.clone(),
    }
}

fn proto_to_layout_relation(raw: i32) -> Option<LayoutRelation> {
    match ipc::LayoutRelation::try_from(raw) {
        Ok(ipc::LayoutRelation::LeftOf) => Some(LayoutRelation::LeftOf),
        Ok(ipc::LayoutRelation::RightOf) => Some(LayoutRelation::RightOf),
        Ok(ipc::LayoutRelation::Above) => Some(LayoutRelation::Above),
        Ok(ipc::LayoutRelation::Below) => Some(LayoutRelation::Below),
        _ => None,
    }
}

fn ok_resp(request_id: u64) -> DaemonResponse {
    DaemonResponse {
        request_id,
        result: Some(daemon_response::Result::Ok(OkResponse {})),
    }
}

fn error_resp(request_id: u64, message: &str) -> DaemonResponse {
    DaemonResponse {
        request_id,
        result: Some(daemon_response::Result::Error(ErrorResponse {
            message: message.to_string(),
            ..Default::default()
        })),
    }
}

#[derive(Debug, Clone)]
struct TargetCandidateInfo {
    name: String,
    fingerprint: Fingerprint,
    online: bool,
    is_local: bool,
    addr: Option<SocketAddr>,
}

#[derive(Debug)]
enum ResolveError {
    Empty,
    Unknown {
        query: String,
        short_hex_hint: bool,
    },
    Ambiguous {
        query: String,
        candidates: Vec<TargetCandidateInfo>,
    },
    Custom(String),
}

fn push_unique_candidate(list: &mut Vec<TargetCandidateInfo>, cand: &TargetCandidateInfo) {
    if !list.iter().any(|c| c.fingerprint == cand.fingerprint) {
        list.push(cand.clone());
    }
}

fn resolve_candidates(
    query: &str,
    candidates: &[TargetCandidateInfo],
) -> Result<TargetCandidateInfo, ResolveError> {
    let q = query.trim();
    if q.is_empty() {
        return Err(ResolveError::Empty);
    }

    let is_all_hex = q.bytes().all(|b| b.is_ascii_hexdigit());
    if q.len() == 32
        && is_all_hex
        && let Ok(fp) = Fingerprint::from_hex(q)
    {
        let mut matches = Vec::new();
        for c in candidates {
            if c.fingerprint == fp || c.name == q {
                push_unique_candidate(&mut matches, c);
            }
        }
        return finish_candidate_match(q, matches, false);
    }

    if (8..32).contains(&q.len()) && is_all_hex {
        let q_lower = q.to_ascii_lowercase();
        let mut matches = Vec::new();
        for c in candidates {
            if c.fingerprint.to_hex().starts_with(&q_lower) || c.name.eq_ignore_ascii_case(q) {
                push_unique_candidate(&mut matches, c);
            }
        }
        return finish_candidate_match(q, matches, false);
    }

    let mut exact = Vec::new();
    for c in candidates {
        if c.name == q {
            push_unique_candidate(&mut exact, c);
        }
    }
    if !exact.is_empty() {
        return finish_candidate_match(q, exact, false);
    }

    let mut ci = Vec::new();
    for c in candidates {
        if c.name.eq_ignore_ascii_case(q) {
            push_unique_candidate(&mut ci, c);
        }
    }
    let short_hex_hint = q.len() < 8 && is_all_hex;
    finish_candidate_match(q, ci, short_hex_hint)
}

fn finish_candidate_match(
    query: &str,
    mut matches: Vec<TargetCandidateInfo>,
    short_hex_hint: bool,
) -> Result<TargetCandidateInfo, ResolveError> {
    match matches.len() {
        0 => Err(ResolveError::Unknown {
            query: query.to_string(),
            short_hex_hint,
        }),
        1 => Ok(matches.into_iter().next().unwrap()),
        _ => {
            matches.sort_by_key(|c| (!c.online, c.fingerprint));
            Err(ResolveError::Ambiguous {
                query: query.to_string(),
                candidates: matches,
            })
        }
    }
}

fn send_resolve_error(client: &ClientHandle, req_id: u64, err: ResolveError) {
    match err {
        ResolveError::Empty => {
            client.send_response(error_resp(req_id, "PC target must not be empty"));
        }
        ResolveError::Custom(msg) => {
            client.send_response(error_resp(req_id, &msg));
        }
        ResolveError::Unknown {
            query,
            short_hex_hint,
        } => {
            let message = if short_hex_hint {
                format!(
                    "unknown peer `{query}` (pair first; fingerprint prefixes must be at least 8 hex characters)"
                )
            } else {
                format!("unknown peer `{query}` (pair first)")
            };
            client.send_error_response(
                req_id,
                ErrorResponse {
                    message,
                    code: ErrorCode::UnknownTarget as i32,
                    query,
                    candidates: Vec::new(),
                    path: String::new(),
                },
            );
        }
        ResolveError::Ambiguous { query, candidates } => {
            let mut lines = vec![format!(
                "ambiguous PC `{query}` matches {} members:",
                candidates.len()
            )];
            let mut proto_candidates = Vec::with_capacity(candidates.len());
            for c in &candidates {
                let state = if c.online { "online" } else { "offline" };
                let local_tag = if c.is_local { ", this PC" } else { "" };
                lines.push(format!(
                    "  - {} (fp={}, {state}{local_tag})",
                    c.name,
                    c.fingerprint.to_hex()
                ));
                proto_candidates.push(TargetCandidate {
                    name: c.name.clone(),
                    fingerprint: c.fingerprint.to_hex(),
                    online: c.online,
                    is_local: c.is_local,
                });
            }
            lines.push(
                "Pass the fingerprint instead (full 32-char hex or unique >=8-char prefix)."
                    .to_string(),
            );
            client.send_error_response(
                req_id,
                ErrorResponse {
                    message: lines.join("\n"),
                    code: ErrorCode::AmbiguousTarget as i32,
                    query,
                    candidates: proto_candidates,
                    path: String::new(),
                },
            );
        }
    }
}

fn collect_duplicate_warnings_from_peers(
    local_name: &str,
    local_fp: Fingerprint,
    local_addr: SocketAddr,
    trusted_peers: &[omniput_net::TrustedPeer],
    net_node: &NetNode,
) -> Vec<DuplicateNameWarning> {
    let mut by_name: BTreeMap<String, Vec<DuplicateMemberCandidate>> = BTreeMap::new();
    by_name
        .entry(local_name.to_ascii_lowercase())
        .or_default()
        .push(DuplicateMemberCandidate {
            name: local_name.to_string(),
            fingerprint: local_fp.to_hex(),
            online: true,
            is_local: true,
            last_addr: local_addr.to_string(),
        });

    for p in trusted_peers {
        if p.fingerprint == local_fp {
            continue;
        }
        by_name
            .entry(p.name.to_ascii_lowercase())
            .or_default()
            .push(DuplicateMemberCandidate {
                name: p.name.clone(),
                fingerprint: p.fingerprint.to_hex(),
                online: net_node.is_peer_connected(&p.fingerprint),
                is_local: false,
                last_addr: p.last_addr.map_or_else(String::new, |a| a.to_string()),
            });
    }

    let mut warnings = Vec::new();
    for (_key, mut members) in by_name {
        if members.len() < 2 {
            continue;
        }
        members.sort_by(|a, b| {
            (!a.is_local, !a.online, &a.fingerprint).cmp(&(!b.is_local, !b.online, &b.fingerprint))
        });
        let name = members[0].name.clone();
        warnings.push(DuplicateNameWarning { name, members });
    }
    warnings
}

fn log_duplicate_warning(logger: &DaemonLogger, w: &DuplicateNameWarning) {
    let summary: Vec<String> = w
        .members
        .iter()
        .map(|m| {
            let state = if m.online { "online" } else { "offline" };
            format!("fp={} [{state}]", m.fingerprint)
        })
        .collect();
    logger.log(&format!(
        "omniput-core: WARNING: duplicate PC name `{}` shared by {} members ({}); run `omniput status` or `omniput peers` for removal command",
        w.name,
        w.members.len(),
        summary.join(", ")
    ));
}

fn format_pairing_failure(reason: &PairingFailure) -> String {
    match reason {
        PairingFailure::PairingWindowClosed => "pairing window is closed on peer".to_string(),
        PairingFailure::LocalRejected => "rejected locally".to_string(),
        PairingFailure::RemoteRejected => "rejected by remote peer".to_string(),
        PairingFailure::TimedOut => "pairing timed out".to_string(),
        PairingFailure::DuplicateOnlineName(msg) => msg.clone(),
        PairingFailure::ProtocolError(msg) => format!("protocol error: {msg}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grab_report_renders_counts_and_transitions_on_one_line() {
        let mut report = GrabReport::default();
        report.duration = Duration::from_millis(812);
        report.buttons = 3;
        report.buttons_off_grab_focus = 1;
        report.relative_motions = 140;
        report.record(
            Duration::ZERO,
            GrabTransition::PointerFocus(GrabFocus::EdgeStrip),
        );
        report.record(
            Duration::from_millis(4),
            GrabTransition::KeyboardFocus(GrabFocus::GrabSurface),
        );
        report.record(
            Duration::from_millis(5),
            GrabTransition::PointerLock { active: false },
        );
        assert_eq!(
            format_grab_report(&report),
            "omniput-core: grab report: 812ms, buttons 3 (1 off grab focus), relative motions 140; \
             +0ms pointer=edge-strip, +4ms keyboard=grab-surface, +5ms lock=off"
        );
    }

    fn cand(name: &str, fp_hex: &str, online: bool, is_local: bool) -> TargetCandidateInfo {
        TargetCandidateInfo {
            name: name.to_string(),
            fingerprint: Fingerprint::from_hex(fp_hex).unwrap(),
            online,
            is_local,
            addr: None,
        }
    }

    #[test]
    fn resolve_candidates_handles_name_fp_prefix_and_ambiguities() {
        let fp_live = "5e9b1111222233334444555566667777";
        let fp_stale = "badd1111222233334444555566667777";
        let fp_shared_prefix_a = "cafe1234000000000000000000000001";
        let fp_shared_prefix_b = "cafe1234000000000000000000000002";

        let list = vec![
            cand("hyprland", "11111111111111111111111111111111", true, true),
            cand("windows", fp_live, true, false),
            cand("windows", fp_stale, false, false),
            cand("alpha", fp_shared_prefix_a, true, false),
            cand("beta", fp_shared_prefix_b, false, false),
        ];

        // Unique name (exact and case-insensitive).
        assert_eq!(
            resolve_candidates("hyprland", &list).unwrap().name,
            "hyprland"
        );
        assert_eq!(resolve_candidates("ALPHA", &list).unwrap().name, "alpha");

        // Full 32-char hex fingerprint (upper and lower case).
        assert_eq!(
            resolve_candidates(&fp_stale.to_ascii_uppercase(), &list)
                .unwrap()
                .fingerprint
                .to_hex(),
            fp_stale
        );

        // Unique >=8-char hex prefix.
        assert_eq!(
            resolve_candidates("5e9b1111", &list)
                .unwrap()
                .fingerprint
                .to_hex(),
            fp_live
        );
        assert_eq!(
            resolve_candidates("BADD111122", &list)
                .unwrap()
                .fingerprint
                .to_hex(),
            fp_stale
        );

        // <8-char hex prefix is rejected (never matches as prefix).
        assert!(matches!(
            resolve_candidates("5e9b111", &list),
            Err(ResolveError::Unknown {
                short_hex_hint: true,
                ..
            })
        ));

        // Ambiguous name returns both candidates (online first).
        match resolve_candidates("windows", &list) {
            Err(ResolveError::Ambiguous { query, candidates }) => {
                assert_eq!(query, "windows");
                assert_eq!(candidates.len(), 2);
                assert_eq!(candidates[0].fingerprint.to_hex(), fp_live);
                assert!(candidates[0].online);
                assert_eq!(candidates[1].fingerprint.to_hex(), fp_stale);
                assert!(!candidates[1].online);
            }
            other => panic!("expected Ambiguous for `windows`, got {}", other.is_ok()),
        }

        // Ambiguous >=8-char hex prefix returns both matching fingerprints.
        match resolve_candidates("cafe1234", &list) {
            Err(ResolveError::Ambiguous { query, candidates }) => {
                assert_eq!(query, "cafe1234");
                assert_eq!(candidates.len(), 2);
                assert_eq!(candidates[0].name, "alpha");
                assert_eq!(candidates[1].name, "beta");
            }
            other => panic!("expected Ambiguous for `cafe1234`, got {}", other.is_ok()),
        }

        // Longer unique prefix disambiguates.
        assert_eq!(
            resolve_candidates("cafe1234000000000000000000000002", &list)
                .unwrap()
                .name,
            "beta"
        );
    }

    #[test]
    fn reconnect_backoff_respects_bounds_caps_and_jitter() {
        let min_first = RECONNECT_BASE_DELAY.mul_f64(0.75);
        assert_eq!(compute_reconnect_delay(0, 0.0), min_first);
        assert_eq!(compute_reconnect_delay(0, 1.0), RECONNECT_BASE_DELAY);

        let mut prev_max = RECONNECT_BASE_DELAY;
        for attempt in 1..16 {
            let low = compute_reconnect_delay(attempt, 0.0);
            let high = compute_reconnect_delay(attempt, 1.0);
            assert!(low >= RECONNECT_BASE_DELAY.mul_f64(0.75));
            assert!(high <= RECONNECT_MAX_DELAY);
            assert!(high >= prev_max);
            assert!(low <= high);
            prev_max = high;
        }

        // Large attempt counts must never overflow and must stay capped within [0.75 * max, max].
        let capped_low = compute_reconnect_delay(u32::MAX, 0.0);
        let capped_high = compute_reconnect_delay(u32::MAX, 1.0);
        assert_eq!(capped_low, RECONNECT_MAX_DELAY.mul_f64(0.75));
        assert_eq!(capped_high, RECONNECT_MAX_DELAY);
    }

    #[test]
    fn controlled_input_gating_buffers_early_handoff_and_drops_after_exit() {
        use omniput_net::ManualClock;
        use std::sync::atomic::AtomicU64;

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "omniput-core-ctl-gate-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let clock = Arc::new(ManualClock::new());
        let trust = TrustStore::load_or_create(dir.join("trust.ctmt"), "local").unwrap();
        let (node, _net_rx) =
            NetNode::bind_with_clock(NetConfig::loopback("local"), trust, clock.clone()).unwrap();
        let local_addr = node.local_addr();
        let local_fp = node.local_fingerprint();
        let peer_a = Fingerprint::from_bytes([0xAA; 16]);
        let net_node = Arc::new(node);
        let (emit_tx, emit_rx) = mpsc::channel();
        let (core_tx, core_rx) = mpsc::channel();
        let (source_chain_tx, _source_chain_rx) = mpsc::channel();
        let capture_ctrl = Arc::new(SharedCaptureCtrl {
            shutdown: AtomicBool::new(false),
            dirty: AtomicBool::new(false),
            controlled: AtomicBool::new(false),
            clear_held_requested: AtomicBool::new(false),
            remap_paused: AtomicBool::new(false),
            chains_dirty: AtomicBool::new(false),
            active_factor: PointerFactorHandle::new(1.0),
            emergency_handle: EmergencyConfigHandle::new(&Default::default()),
            state: Mutex::new(CaptureSharedState {
                desired_focus: FocusTarget::Local,
                desired_seq: 0,
                desired_reason: FocusChangeReason::Unspecified,
                desired_detail: String::new(),
                entry_hint: None,
                release_hint: None,
                return_info: None,
                controlled_seq: 0,
                controlled_entry_edge: None,
                routes: CaptureRoutes {
                    local_name: "local".to_string(),
                    layout: ManagedState::default(),
                    connected_by_name: HashMap::new(),
                    ambiguous_names: HashSet::new(),
                    connected_fps: HashSet::new(),
                },
                pending_client_ack: None,
                active_grab_fp: None,
                peer_factors: HashMap::new(),
                config_gen: 0,
                hotkeys: HotkeyConfig::default(),
            }),
        });
        let fatal = Arc::new(FatalState {
            error: Mutex::new(None),
            triggered: AtomicBool::new(false),
            on_fatal: None,
            capture_ctrl: Arc::clone(&capture_ctrl),
            env_shutdown: AtomicBool::new(false).into(),
            env_waker: Mutex::new(None),
            core_tx: core_tx.clone(),
            logger: DaemonLogger::default(),
        });
        let mut ctl = ControlLoop {
            local_name: "local".to_string(),
            name_overridden: false,
            local_addr,
            listen_overridden: false,
            local_fingerprint: local_fp,
            clock: clock.clone(),
            resume_detector: ResumeDetector::new(&*clock),
            last_resume_clock: None,
            fatal,
            state_path: dir.join("state.ctmt"),
            managed_state: ManagedState::default(),
            base_config_paths: Vec::new(),
            base_files_exist: Vec::new(),
            config_path: None,
            startup_user_config: UserConfig::default(),
            active_user_config: UserConfig::default(),
            active_provenance: UserConfigProvenance::default(),
            config_file_exists: false,
            config_error: None,
            config_write_seq: Arc::new(AtomicU64::new(0)),
            rules_write_seq: Arc::new(AtomicU64::new(0)),
            rules_watcher: None,
            watched_rule_files: Vec::new(),
            remap_paused: false,
            source_chain_tx,
            restart_required: Vec::new(),
            runtime_speed_overrides: HashMap::new(),
            net_node: Arc::clone(&net_node),
            mdns: None,
            on_shutdown: None,
            capture_ctrl,
            emit_tx,
            core_tx,
            core_rx,
            measure_tap: Arc::new(PointerMeasureTap::new()),
            discovered: HashMap::new(),
            peer_working_addrs: HashMap::new(),
            peer_rtts_ms: HashMap::new(),
            local_env: PointerEnvironment::default(),
            has_local_env: false,
            peer_pointer_settings: HashMap::new(),
            next_measure_session_id: 0,
            pending_measure: None,
            active_local_measure: None,
            pairing_window_deadline: None,
            current_focus: FocusTarget::Local,
            focus_seq: 0,
            active_remote_sender: None,
            controlled_by: None,
            controlled_seq: 0,
            controlled_focus_seq: 0,
            last_ended_focus_seq: HashMap::new(),
            pre_enter_inputs: VecDeque::new(),
            pending_controlled_place: None,
            pending_controlled_inputs: Vec::new(),
            subscribers: Vec::new(),
            module_registry: ModuleRegistry::default(),
            notices: Vec::new(),
            pending_reconnects: HashMap::new(),
            jitter_seq: 1,
            logger: DaemonLogger::default(),
        };

        // 1. Legitimate UDP hand-off: InputReceived (focus_seq=1) arrives BEFORE FocusEnter(seq=1).
        ctl.handle_net_event(NetEvent::InputReceived {
            peer: peer_a,
            focus_seq: 1,
            event: Event::Key {
                code: KeyCode::A,
                state: KeyState::Press,
            },
        });
        assert!(
            emit_rx.try_recv().is_err(),
            "early input must be buffered, never injected before FocusEnter"
        );

        // FocusEnter(seq=1) arrives (no edge placement) -> once capture confirms
        // controlled readiness, CenterCursor is sent followed by buffered key A.
        ctl.handle_net_event(NetEvent::FocusEnterReceived {
            peer: peer_a,
            seq: 1,
            exit_edge: None,
            position: 0.5,
        });
        ctl.handle_capture_controlled_ready(ctl.controlled_seq);
        let cmds: Vec<EmitCmd> = std::iter::from_fn(|| emit_rx.try_recv().ok()).collect();
        assert!(
            cmds.iter().any(|c| matches!(c, EmitCmd::CenterCursor)),
            "explicit FocusEnter without entry_edge must center the cursor"
        );
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                EmitCmd::Input(Event::Key {
                    code: KeyCode::A,
                    state: KeyState::Press
                })
            )),
            "legitimate early hand-off input must be delivered on FocusEnter"
        );

        // 2. Exit controlled mode (simulating target lock / cannot-inject) for seq=1,
        // then confirm late in-flight input with focus_seq=1 is dropped and not re-buffered.
        ctl.exit_controlled_mode();
        while emit_rx.try_recv().is_ok() {}
        ctl.handle_net_event(NetEvent::InputReceived {
            peer: peer_a,
            focus_seq: 1,
            event: Event::Key {
                code: KeyCode::B,
                state: KeyState::Press,
            },
        });
        assert!(emit_rx.try_recv().is_err());
        assert!(
            ctl.pre_enter_inputs.is_empty(),
            "late input for ended focus_seq=1 must be dropped immediately, not buffered"
        );

        // 3. Stale FocusLeave(seq=2) ends turn 2 before arrival; in-flight input(seq=2) dropped.
        ctl.handle_net_event(NetEvent::FocusLeaveReceived {
            peer: peer_a,
            seq: 2,
        });
        ctl.handle_net_event(NetEvent::InputReceived {
            peer: peer_a,
            focus_seq: 2,
            event: Event::Key {
                code: KeyCode::C,
                state: KeyState::Press,
            },
        });
        assert!(ctl.pre_enter_inputs.is_empty());
        assert!(emit_rx.try_recv().is_err());

        // 4. Expired pre-enter input past PRE_ENTER_TTL is dropped without injection.
        ctl.handle_net_event(NetEvent::InputReceived {
            peer: peer_a,
            focus_seq: 3,
            event: Event::Key {
                code: KeyCode::D,
                state: KeyState::Press,
            },
        });
        assert_eq!(ctl.pre_enter_inputs.len(), 1);
        clock.advance(PRE_ENTER_TTL + Duration::from_millis(10));
        ctl.handle_net_event(NetEvent::FocusEnterReceived {
            peer: peer_a,
            seq: 3,
            exit_edge: None,
            position: 0.5,
        });
        let cmds_expired: Vec<EmitCmd> = std::iter::from_fn(|| emit_rx.try_recv().ok()).collect();
        assert!(
            !cmds_expired.iter().any(|c| matches!(c, EmitCmd::Input(_))),
            "expired pre-enter input must not be injected"
        );

        // 5. After PeerLivenessLost / session reset, new transport session seq=1 works cleanly again.
        ctl.handle_net_event(NetEvent::PeerLivenessLost { peer: peer_a });
        while emit_rx.try_recv().is_ok() {}
        ctl.handle_net_event(NetEvent::FocusEnterReceived {
            peer: peer_a,
            seq: 1,
            exit_edge: None,
            position: 0.5,
        });
        ctl.handle_capture_controlled_ready(ctl.controlled_seq);
        ctl.handle_net_event(NetEvent::InputReceived {
            peer: peer_a,
            focus_seq: 1,
            event: Event::Key {
                code: KeyCode::E,
                state: KeyState::Press,
            },
        });
        let cmds_new: Vec<EmitCmd> = std::iter::from_fn(|| emit_rx.try_recv().ok()).collect();
        assert!(cmds_new.iter().any(|c| matches!(
            c,
            EmitCmd::Input(Event::Key {
                code: KeyCode::E,
                state: KeyState::Press
            })
        )));

        drop(ctl);
        if let Ok(mut n) = Arc::try_unwrap(net_node) {
            n.shutdown();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn key_repeat_state_starts_after_delay_and_continues_at_interval() {
        let t0 = Instant::now();
        let params = Some(KeyRepeat {
            delay: Duration::from_millis(500),
            interval: Duration::from_millis(50),
        });
        let mut st = KeyRepeatState::new();
        assert_eq!(st.next_deadline(), None);
        assert_eq!(st.on_tick(t0), None);

        st.on_event(
            Event::Key {
                code: KeyCode::A,
                state: KeyState::Press,
            },
            params,
            t0,
        );
        assert_eq!(st.repeating_key(), Some(KeyCode::A));
        assert_eq!(st.next_deadline(), Some(t0 + Duration::from_millis(500)));

        // Not due before delay elapses.
        assert_eq!(st.on_tick(t0 + Duration::from_millis(499)), None);

        // First repeat fires at delay, then schedules at interval.
        assert_eq!(
            st.on_tick(t0 + Duration::from_millis(500)),
            Some(Event::Key {
                code: KeyCode::A,
                state: KeyState::Press,
            })
        );
        assert_eq!(st.next_deadline(), Some(t0 + Duration::from_millis(550)));
        assert_eq!(st.on_tick(t0 + Duration::from_millis(549)), None);
        assert_eq!(
            st.on_tick(t0 + Duration::from_millis(550)),
            Some(Event::Key {
                code: KeyCode::A,
                state: KeyState::Press,
            })
        );
        assert_eq!(st.next_deadline(), Some(t0 + Duration::from_millis(600)));

        // Stall recovery emits one repeat and jumps phase-aligned past `now`.
        assert_eq!(
            st.on_tick(t0 + Duration::from_millis(720)),
            Some(Event::Key {
                code: KeyCode::A,
                state: KeyState::Press,
            })
        );
        assert_eq!(st.next_deadline(), Some(t0 + Duration::from_millis(750)));

        // Releasing the repeating key stops repeat.
        st.on_event(
            Event::Key {
                code: KeyCode::A,
                state: KeyState::Release,
            },
            None,
            t0 + Duration::from_millis(760),
        );
        assert_eq!(st.repeating_key(), None);
        assert_eq!(st.next_deadline(), None);
        assert_eq!(st.on_tick(t0 + Duration::from_millis(800)), None);
    }

    #[test]
    fn key_repeat_state_switches_keys_and_does_not_resume_earlier_key() {
        let t0 = Instant::now();
        let params = Some(KeyRepeat {
            delay: Duration::from_millis(250),
            interval: Duration::from_millis(40),
        });
        let mut st = KeyRepeatState::new();

        st.on_event(
            Event::Key {
                code: KeyCode::A,
                state: KeyState::Press,
            },
            params,
            t0,
        );
        // Pressing B moves repeat to B with a fresh delay.
        st.on_event(
            Event::Key {
                code: KeyCode::B,
                state: KeyState::Press,
            },
            params,
            t0 + Duration::from_millis(100),
        );
        assert_eq!(st.repeating_key(), Some(KeyCode::B));
        assert_eq!(st.next_deadline(), Some(t0 + Duration::from_millis(350)));
        assert_eq!(st.on_tick(t0 + Duration::from_millis(250)), None);

        // Releasing non-repeating key A keeps B repeating.
        st.on_event(
            Event::Key {
                code: KeyCode::A,
                state: KeyState::Release,
            },
            None,
            t0 + Duration::from_millis(260),
        );
        assert_eq!(st.repeating_key(), Some(KeyCode::B));
        assert_eq!(
            st.on_tick(t0 + Duration::from_millis(350)),
            Some(Event::Key {
                code: KeyCode::B,
                state: KeyState::Press,
            })
        );

        // Releasing B stops repeat completely (even if another key had been held).
        st.on_event(
            Event::Key {
                code: KeyCode::C,
                state: KeyState::Press,
            },
            params,
            t0 + Duration::from_millis(360),
        );
        st.on_event(
            Event::Key {
                code: KeyCode::C,
                state: KeyState::Release,
            },
            None,
            t0 + Duration::from_millis(370),
        );
        assert_eq!(st.repeating_key(), None);
        assert_eq!(st.next_deadline(), None);
    }

    #[test]
    fn key_repeat_state_handles_modifiers_mouse_buttons_stop_and_none() {
        let t0 = Instant::now();
        let params = Some(KeyRepeat {
            delay: Duration::from_millis(200),
            interval: Duration::from_millis(30),
        });
        let mut st = KeyRepeatState::new();

        // Mouse buttons, motion, and scroll never arm repeat.
        st.on_event(
            Event::Button {
                code: omniput_proto::ButtonCode::LEFT,
                state: KeyState::Press,
            },
            params,
            t0,
        );
        st.on_event(Event::PointerMotion { dx: 10, dy: -5 }, params, t0);
        st.on_event(
            Event::Scroll {
                vertical: 120,
                horizontal: 0,
            },
            params,
            t0,
        );
        assert_eq!(st.next_deadline(), None);

        // Modifiers repeat like any other key, and mouse buttons do not disturb them.
        st.on_event(
            Event::Key {
                code: KeyCode::LEFT_SHIFT,
                state: KeyState::Press,
            },
            params,
            t0,
        );
        st.on_event(
            Event::Button {
                code: omniput_proto::ButtonCode::LEFT,
                state: KeyState::Press,
            },
            params,
            t0 + Duration::from_millis(50),
        );
        assert_eq!(
            st.on_tick(t0 + Duration::from_millis(200)),
            Some(Event::Key {
                code: KeyCode::LEFT_SHIFT,
                state: KeyState::Press,
            })
        );

        // stop() clears active repeat (ReleaseAll / SetControlled(false) / Shutdown).
        st.stop();
        assert_eq!(st.next_deadline(), None);
        assert_eq!(st.on_tick(t0 + Duration::from_millis(300)), None);

        // Backends returning None never arm repeat.
        st.on_event(
            Event::Key {
                code: KeyCode::A,
                state: KeyState::Press,
            },
            None,
            t0,
        );
        assert_eq!(st.next_deadline(), None);
        assert_eq!(st.on_tick(t0 + Duration::from_secs(1)), None);
    }

    #[derive(Debug, Error)]
    #[error("{0}")]
    struct RepeatFakeError(&'static str);

    impl omniput_backend::BackendError for RepeatFakeError {
        fn classify(&self) -> omniput_backend::ErrorClass {
            omniput_backend::ErrorClass::Transient
        }
    }

    struct FakeRepeatState {
        emitted: Mutex<Vec<Event>>,
        repeat: Mutex<Option<KeyRepeat>>,
        drop_hold_on_emit: AtomicBool,
        held: Mutex<EvdevBitset>,
        not_held_checks: Mutex<usize>,
        controlled: AtomicBool,
        release_all_count: Mutex<usize>,
        wake: std::sync::Condvar,
    }

    impl FakeRepeatState {
        fn new(repeat: Option<KeyRepeat>) -> Arc<Self> {
            Arc::new(Self {
                emitted: Mutex::new(Vec::new()),
                repeat: Mutex::new(repeat),
                drop_hold_on_emit: AtomicBool::new(false),
                held: Mutex::new(EvdevBitset::new()),
                not_held_checks: Mutex::new(0),
                controlled: AtomicBool::new(false),
                release_all_count: Mutex::new(0),
                wake: std::sync::Condvar::new(),
            })
        }

        fn wait_until<T>(
            &self,
            timeout: Duration,
            mut pred: impl FnMut(&[Event]) -> Option<T>,
        ) -> T {
            let deadline = Instant::now() + timeout;
            let mut guard = self.emitted.lock().unwrap();
            loop {
                if let Some(val) = pred(&guard) {
                    return val;
                }
                let rem = deadline.saturating_duration_since(Instant::now());
                assert!(!rem.is_zero(), "timed out waiting for fake emit condition");
                let (next, _) = self.wake.wait_timeout(guard, rem).unwrap();
                guard = next;
            }
        }

        fn wait_release_all(&self, min_count: usize, timeout: Duration) {
            let deadline = Instant::now() + timeout;
            let mut guard = self.release_all_count.lock().unwrap();
            while *guard < min_count {
                let rem = deadline.saturating_duration_since(Instant::now());
                assert!(!rem.is_zero(), "timed out waiting for release_all");
                let (next, _) = self.wake.wait_timeout(guard, rem).unwrap();
                guard = next;
            }
        }

        fn wait_not_held_check(&self, min_count: usize, timeout: Duration) {
            let deadline = Instant::now() + timeout;
            let mut guard = self.not_held_checks.lock().unwrap();
            while *guard < min_count {
                let rem = deadline.saturating_duration_since(Instant::now());
                assert!(!rem.is_zero(), "timed out waiting for is_key_held=false");
                let (next, _) = self.wake.wait_timeout(guard, rem).unwrap();
                guard = next;
            }
        }

        fn count_since(&self, start: usize, target: Event) -> usize {
            self.emitted.lock().unwrap()[start..]
                .iter()
                .filter(|&&e| e == target)
                .count()
        }
    }

    struct FakeRepeatEmit {
        shared: Arc<FakeRepeatState>,
    }

    impl EmitBackend for FakeRepeatEmit {
        type Error = RepeatFakeError;

        fn place_cursor(&mut self, _edge: Edge, _position: f64) -> Result<(), Self::Error> {
            Ok(())
        }

        fn emit(&mut self, event: Event) -> Result<(), Self::Error> {
            if let Event::Key { code, state } = event {
                let mut held = self.shared.held.lock().unwrap();
                match state {
                    KeyState::Press => {
                        if !self.shared.drop_hold_on_emit.load(Ordering::Acquire) {
                            held.insert(code.raw());
                        }
                    }
                    KeyState::Release => {
                        held.remove(code.raw());
                    }
                }
            }
            self.shared.emitted.lock().unwrap().push(event);
            self.shared.wake.notify_all();
            Ok(())
        }

        fn release_all(&mut self) -> Result<(), Self::Error> {
            self.shared.held.lock().unwrap().clear();
            let mut count = self.shared.release_all_count.lock().unwrap();
            *count += 1;
            self.shared.wake.notify_all();
            Ok(())
        }

        fn set_controlled_mode(&mut self, controlled: bool) {
            self.shared.controlled.store(controlled, Ordering::Release);
            self.shared.wake.notify_all();
        }

        fn key_repeat(&self) -> Option<KeyRepeat> {
            *self.shared.repeat.lock().unwrap()
        }

        fn is_key_held(&self, code: KeyCode) -> bool {
            let held = self.shared.held.lock().unwrap().contains(code.raw());
            if !held {
                let mut checks = self.shared.not_held_checks.lock().unwrap();
                *checks += 1;
                self.shared.wake.notify_all();
            }
            held
        }
    }

    fn sync_emit_thread(tx: &mpsc::Sender<EmitCmd>) {
        let (ack_tx, ack_rx) = mpsc::channel();
        tx.send(EmitCmd::StopPointerMeasure(ack_tx)).unwrap();
        ack_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("emit thread did not acknowledge sync");
    }

    #[test]
    fn emit_thread_synthesizes_repeat_switches_keys_and_stops_cleanly() {
        let state = FakeRepeatState::new(Some(KeyRepeat {
            delay: Duration::from_millis(12),
            interval: Duration::from_millis(6),
        }));
        let emit_state = Arc::clone(&state);
        let (emit_tx, emit_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (core_tx, _core_rx) = mpsc::channel();
        let ctrl = Arc::new(SharedCaptureCtrl {
            shutdown: AtomicBool::new(false),
            dirty: AtomicBool::new(false),
            controlled: AtomicBool::new(false),
            clear_held_requested: AtomicBool::new(false),
            remap_paused: AtomicBool::new(false),
            chains_dirty: AtomicBool::new(false),
            active_factor: PointerFactorHandle::new(1.0),
            emergency_handle: EmergencyConfigHandle::new(&Default::default()),
            state: Mutex::new(CaptureSharedState {
                desired_focus: FocusTarget::Local,
                desired_seq: 0,
                desired_reason: FocusChangeReason::Unspecified,
                desired_detail: String::new(),
                entry_hint: None,
                release_hint: None,
                return_info: None,
                controlled_seq: 0,
                controlled_entry_edge: None,
                routes: CaptureRoutes {
                    local_name: "local".to_string(),
                    layout: ManagedState::default(),
                    connected_by_name: HashMap::new(),
                    ambiguous_names: HashSet::new(),
                    connected_fps: HashSet::new(),
                },
                pending_client_ack: None,
                active_grab_fp: None,
                peer_factors: HashMap::new(),
                config_gen: 0,
                hotkeys: HotkeyConfig::default(),
            }),
        });
        let fatal = Arc::new(FatalState {
            error: Mutex::new(None),
            triggered: AtomicBool::new(false),
            on_fatal: None,
            capture_ctrl: Arc::clone(&ctrl),
            env_shutdown: Arc::new(AtomicBool::new(false)),
            env_waker: Mutex::new(None),
            core_tx: core_tx.clone(),
            logger: DaemonLogger::default(),
        });

        let handle = thread::spawn(move || {
            run_emit_thread(
                move || Ok(FakeRepeatEmit { shared: emit_state }),
                StageChain::new(),
                emit_rx,
                Arc::new(PointerMeasureTap::new()),
                core_tx,
                ready_tx,
                ctrl,
                fatal,
            );
        });
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();

        let press_a = Event::Key {
            code: KeyCode::A,
            state: KeyState::Press,
        };
        let release_a = Event::Key {
            code: KeyCode::A,
            state: KeyState::Release,
        };
        let press_b = Event::Key {
            code: KeyCode::B,
            state: KeyState::Press,
        };
        let release_b = Event::Key {
            code: KeyCode::B,
            state: KeyState::Release,
        };
        let btn_press = Event::Button {
            code: omniput_proto::ButtonCode::LEFT,
            state: KeyState::Press,
        };
        let btn_release = Event::Button {
            code: omniput_proto::ButtonCode::LEFT,
            state: KeyState::Release,
        };

        // 1. Key Press starts repeating after delay; mouse buttons never repeat.
        emit_tx.send(EmitCmd::SetControlled(true)).unwrap();
        emit_tx.send(EmitCmd::Input(btn_press)).unwrap();
        emit_tx.send(EmitCmd::Input(press_a)).unwrap();
        state.wait_until(Duration::from_secs(2), |evs| {
            (evs.iter().filter(|&&e| e == press_a).count() >= 3).then_some(())
        });
        emit_tx.send(EmitCmd::Input(btn_release)).unwrap();

        // 2. Pressing B switches repeat to B; releasing A keeps B repeating; releasing B stops it.
        emit_tx.send(EmitCmd::Input(press_b)).unwrap();
        let b_start = state.wait_until(Duration::from_secs(2), |evs| {
            evs.iter().position(|&e| e == press_b)
        });
        emit_tx.send(EmitCmd::Input(release_a)).unwrap();
        state.wait_until(Duration::from_secs(2), |evs| {
            (evs[b_start..].iter().filter(|&&e| e == press_b).count() >= 3).then_some(())
        });
        assert_eq!(state.count_since(b_start, press_a), 0);
        emit_tx.send(EmitCmd::Input(release_b)).unwrap();
        sync_emit_thread(&emit_tx);
        let b_release_idx = state.wait_until(Duration::from_secs(2), |evs| {
            evs.iter().rposition(|&e| e == release_b)
        });
        assert_eq!(state.count_since(b_release_idx + 1, press_b), 0);
        assert_eq!(state.count_since(0, btn_press), 1);
        assert_eq!(state.count_since(0, btn_release), 1);

        // 3. ReleaseAll and SetControlled(false) stop repeat; dynamic settings update applies on next Press.
        *state.repeat.lock().unwrap() = Some(KeyRepeat {
            delay: Duration::from_millis(8),
            interval: Duration::from_millis(5),
        });
        let press_c = Event::Key {
            code: KeyCode::C,
            state: KeyState::Press,
        };
        let c_start = state.emitted.lock().unwrap().len();
        emit_tx.send(EmitCmd::Input(press_c)).unwrap();
        state.wait_until(Duration::from_secs(2), |evs| {
            (evs[c_start..].iter().filter(|&&e| e == press_c).count() >= 2).then_some(())
        });
        emit_tx.send(EmitCmd::ReleaseAll).unwrap();
        state.wait_release_all(1, Duration::from_secs(2));
        sync_emit_thread(&emit_tx);

        let press_d = Event::Key {
            code: KeyCode::D,
            state: KeyState::Press,
        };
        let d_start = state.emitted.lock().unwrap().len();
        emit_tx.send(EmitCmd::Input(press_d)).unwrap();
        state.wait_until(Duration::from_secs(2), |evs| {
            (evs[d_start..].iter().filter(|&&e| e == press_d).count() >= 2).then_some(())
        });
        emit_tx.send(EmitCmd::SetControlled(false)).unwrap();
        sync_emit_thread(&emit_tx);
        assert!(!state.controlled.load(Ordering::Acquire));

        // 4. Backend reporting key not held stops repeat (both on initial press and mid-repeat).
        state.drop_hold_on_emit.store(true, Ordering::Release);
        let press_e = Event::Key {
            code: KeyCode::E,
            state: KeyState::Press,
        };
        let e_start = state.emitted.lock().unwrap().len();
        emit_tx.send(EmitCmd::Input(press_e)).unwrap();
        sync_emit_thread(&emit_tx);
        assert_eq!(state.count_since(e_start, press_e), 1);
        state.drop_hold_on_emit.store(false, Ordering::Release);

        let not_held_before = *state.not_held_checks.lock().unwrap();
        emit_tx.send(EmitCmd::Input(press_e)).unwrap();
        state.wait_until(Duration::from_secs(2), |evs| {
            (evs[e_start..].iter().filter(|&&e| e == press_e).count() >= 3).then_some(())
        });
        state.held.lock().unwrap().clear();
        state.wait_not_held_check(not_held_before + 1, Duration::from_secs(2));
        sync_emit_thread(&emit_tx);

        // 5. Backend returning None never repeats.
        *state.repeat.lock().unwrap() = None;
        let press_f = Event::Key {
            code: KeyCode::F,
            state: KeyState::Press,
        };
        let release_f = Event::Key {
            code: KeyCode::F,
            state: KeyState::Release,
        };
        let f_start = state.emitted.lock().unwrap().len();
        emit_tx.send(EmitCmd::Input(press_f)).unwrap();
        sync_emit_thread(&emit_tx);
        emit_tx.send(EmitCmd::Input(release_f)).unwrap();

        // 6. Normal input arrives immediately without waiting for a long repeat deadline.
        *state.repeat.lock().unwrap() = Some(KeyRepeat {
            delay: Duration::from_secs(5),
            interval: Duration::from_secs(5),
        });
        let motion = Event::PointerMotion { dx: 9, dy: -4 };
        emit_tx.send(EmitCmd::Input(press_a)).unwrap();
        emit_tx.send(EmitCmd::Input(motion)).unwrap();
        state.wait_until(Duration::from_secs(1), |evs| {
            evs.contains(&motion).then_some(())
        });

        emit_tx.send(EmitCmd::Shutdown).unwrap();
        handle.join().unwrap();
        assert_eq!(state.count_since(f_start, press_f), 1);
    }
}
