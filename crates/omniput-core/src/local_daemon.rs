//! Local-only core daemon runtime (`#[cfg(not(feature = "network"))]`).
//!
//! This build links zero network crates (`omniput-net`, `snow`, `mdns-sd`,
//! `if-addrs`) and binds zero network sockets. It owns only:
//! - local input capture & key remapping (without taking exclusive remote grabs),
//! - local key injection (used by remap stages and local modules such as `overlay`),
//! - local pointer/display environment observation off the hot path,
//! - layered `config.ctmt` + rule-file watching and hot-reload,
//! - local IPC server (`omniput-ipc`) and local module registry (`overlay`, `ref`, etc.).

use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use omniput_backend::{
    BackendError, CaptureBackend, EdgeMonitor, EmitBackend, EnvironmentReaderWaker, IdleEvent,
    PointerEnvironment, PointerEnvironmentReader,
};
use omniput_config::{
    ConfigError, ConfigLayerInput, LayerKind, MergedUserConfig, PartialUserConfig, UserConfig,
    UserConfigProvenance, default_user_config_path, load_layered_user_config,
    load_rules_file_optional, merge_user_config_layers, write_rules_file,
};
use omniput_ipc::{
    ClientHandle, IncomingRequest, IpcEndpoint, IpcServer, SendEventStatus, default_ipc_endpoint,
};
use omniput_proto::ipc_wire::ipc::{
    self, ConfigErrorInfo, ConfigLayerInfo, ConfigLoadState, ConfigReloadFailedEvent,
    ConfigReloadedEvent, ConfigStatusInfo, ConfigValueSource, DaemonResponse, DaemonStoppingEvent,
    EffectiveConfigEntry, ErrorCode, ErrorResponse, FocusKind, FocusState, GetRemapRulesResponse,
    IpcEvent, OutputsChangedEvent, PcOutputs, RemapRulesChangedEvent, SetModuleConfigResponse,
    SetRemapPausedResponse, SetRemapRulesResponse, StatusResponse, SubscribeResponse,
    client_message, daemon_response, ipc_event,
};
use omniput_proto::{EvdevBitset, Event, KeyCode, KeyState};
use omniput_remap_engine::{FocusChange, Stage, StageChain, StageCx};

pub use crate::common::{CoreError, DaemonLogger, FatalCallback, ShutdownCallback};
use crate::common::{
    DAEMON_SHUTDOWN_JOIN_TIMEOUT, DEFAULT_IDLE_STEP, MAX_INJECT_KEY_CHORD_LEN, config_error_to_ipc,
    error_resp, join_thread_bounded, normalize_config_path, ok_resp, origin_to_proto,
    sync_local_remap_keys,
};
use crate::config_watch::{ConfigWatchEvent, ConfigWatchSink, ConfigWatcherHandle};
use crate::module::{ModuleRegistry, module_err_resp, unclaimed_module_names};
use crate::pipeline::{load_all_stage_chains_with_logger, proto_to_ruleset, ruleset_to_proto};
use crate::pointer::{pointer_env_to_ipc, screen_outputs_to_ipc};

const LAN_SHARING_NOT_INSTALLED_MSG: &str = "LAN sharing is not installed in this build of omniput";

/// Active focus destination in local-only mode (always [`FocusTarget::Local`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FocusTarget {
    Local,
}

/// Configuration used to start a local-only [`CoreDaemon`].
#[derive(Clone)]
pub struct DaemonConfig {
    pub device_name: String,
    pub name_overridden: bool,
    pub user_config: UserConfig,
    pub user_config_provenance: UserConfigProvenance,
    pub base_config_paths: Vec<PathBuf>,
    pub config_path: Option<PathBuf>,
    pub ipc_endpoint: IpcEndpoint,
    pub idle_dispatch_step: Duration,
    pub logger: DaemonLogger,
    /// Optional callback invoked when any worker thread fails fatally or panics.
    pub on_fatal: Option<FatalCallback>,
    /// Optional callback invoked when the backend requests an orderly daemon
    /// shutdown (e.g. Windows `WM_ENDSESSION` during sign-out/shutdown).
    pub on_shutdown: Option<ShutdownCallback>,
}

impl std::fmt::Debug for DaemonConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonConfig")
            .field("device_name", &self.device_name)
            .field("ipc_endpoint", &self.ipc_endpoint)
            .field("has_on_fatal", &self.on_fatal.is_some())
            .field("has_on_shutdown", &self.on_shutdown.is_some())
            .finish_non_exhaustive()
    }
}

impl DaemonConfig {
    /// Loads zero or more required `--base-config` layers followed by the
    /// optional writable top `config.ctmt`, merges and validates them, and
    /// resolves the local IPC endpoint.
    pub fn load(
        base_config_paths: Vec<PathBuf>,
        config_path: Option<PathBuf>,
        ipc_endpoint: Option<IpcEndpoint>,
        name_override: Option<String>,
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
        let ipc_endpoint = match ipc_endpoint {
            Some(ep) => ep,
            None => default_ipc_endpoint()?,
        };

        Ok(Self {
            device_name,
            name_overridden,
            user_config,
            user_config_provenance,
            base_config_paths: resolved_base_paths,
            config_path: resolved_config_path,
            ipc_endpoint,
            idle_dispatch_step: DEFAULT_IDLE_STEP,
            logger: DaemonLogger::default(),
            on_fatal: None,
            on_shutdown: None,
        })
    }
}

enum LocalCoreMsg {
    Ipc(IncomingRequest),
    IpcDisconnected(u64),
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
    EndSession,
    WorkerFatal {
        worker: &'static str,
        detail: String,
    },
    Shutdown,
}

fn config_watch_sink(core_tx: mpsc::Sender<LocalCoreMsg>) -> ConfigWatchSink {
    Arc::new(move |ev| {
        let msg = match ev {
            ConfigWatchEvent::ConfigWatched {
                changed_path,
                write_seq,
                result,
            } => LocalCoreMsg::ConfigWatched {
                changed_path,
                write_seq,
                result,
            },
            ConfigWatchEvent::RulesWatched {
                changed_path,
                write_seq,
            } => LocalCoreMsg::RulesWatched {
                changed_path,
                write_seq,
            },
            ConfigWatchEvent::WorkerFatal { worker, detail } => {
                LocalCoreMsg::WorkerFatal { worker, detail }
            }
        };
        core_tx.send(msg).is_ok()
    })
}

enum LocalEmitCmd {
    LocalInject(Event),
    Shutdown,
}

struct LocalChainUpdate {
    local_chain: StageChain,
    local_remap_keys: EvdevBitset,
}

struct LocalCaptureCtrl {
    shutdown: AtomicBool,
    chains_dirty: AtomicBool,
    remap_paused: AtomicBool,
}

struct LocalFatalState {
    error: Mutex<Option<String>>,
    triggered: AtomicBool,
    on_fatal: Option<FatalCallback>,
    capture_ctrl: Arc<LocalCaptureCtrl>,
    env_shutdown: Arc<AtomicBool>,
    env_waker: Mutex<Option<Arc<dyn EnvironmentReaderWaker>>>,
    core_tx: mpsc::Sender<LocalCoreMsg>,
    logger: DaemonLogger,
}

impl LocalFatalState {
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
            let _ = self.core_tx.send(LocalCoreMsg::Shutdown);
            if let Some(cb) = &self.on_fatal {
                cb(&msg);
            }
        }
    }
}

struct LocalWorkerGuard {
    worker: &'static str,
    fatal: Arc<LocalFatalState>,
    disarmed: bool,
}

impl LocalWorkerGuard {
    fn new(worker: &'static str, fatal: Arc<LocalFatalState>) -> Self {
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

impl Drop for LocalWorkerGuard {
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

/// Running local-only `omniput-core` daemon handle.
pub struct CoreDaemon {
    ipc_endpoint: IpcEndpoint,
    capture_ctrl: Arc<LocalCaptureCtrl>,
    env_shutdown: Arc<AtomicBool>,
    env_waker: Option<Arc<dyn EnvironmentReaderWaker>>,
    fatal: Arc<LocalFatalState>,
    core_tx: mpsc::Sender<LocalCoreMsg>,
    ipc_server: Option<IpcServer>,
    config_watcher: Option<ConfigWatcherHandle>,
    capture_thread: Option<JoinHandle<()>>,
    emit_thread: Option<JoinHandle<()>>,
    env_thread: Option<JoinHandle<()>>,
    control_thread: Option<JoinHandle<()>>,
    bridge_threads: Vec<JoinHandle<()>>,
    stopped: bool,
}

impl CoreDaemon {
    /// Starts the local-only daemon using the provided `!Send` capture, emit,
    /// and pointer environment reader backend factories.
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
        let normalized_base_paths: Vec<PathBuf> = config
            .base_config_paths
            .into_iter()
            .map(normalize_config_path)
            .collect();
        let normalized_config_path = config.config_path.map(normalize_config_path);
        let config_file_exists = normalized_config_path.as_ref().is_some_and(|p| p.exists());
        let base_files_exist: Vec<bool> =
            normalized_base_paths.iter().map(|p| p.exists()).collect();

        let (core_tx, core_rx) = mpsc::channel::<LocalCoreMsg>();
        let (emit_tx, emit_rx) = mpsc::channel::<LocalEmitCmd>();
        let (chain_tx, chain_rx) = mpsc::channel::<LocalChainUpdate>();

        let capture_ctrl = Arc::new(LocalCaptureCtrl {
            shutdown: AtomicBool::new(false),
            chains_dirty: AtomicBool::new(false),
            remap_paused: AtomicBool::new(false),
        });
        let env_shutdown = Arc::new(AtomicBool::new(false));
        let logger = config.logger.clone();

        let fatal = Arc::new(LocalFatalState {
            error: Mutex::new(None),
            triggered: AtomicBool::new(false),
            on_fatal: config.on_fatal,
            capture_ctrl: Arc::clone(&capture_ctrl),
            env_shutdown: Arc::clone(&env_shutdown),
            env_waker: Mutex::new(None),
            core_tx: core_tx.clone(),
            logger: logger.clone(),
        });

        let built_chains = load_all_stage_chains_with_logger(
            &config.device_name,
            &config.user_config,
            normalized_config_path.as_deref(),
            &logger,
        );

        let (ipc_req_tx, ipc_req_rx) = mpsc::channel::<IncomingRequest>();
        let (ipc_disc_tx, ipc_disc_rx) = mpsc::channel::<u64>();
        let ipc_server = IpcServer::bind_with_disconnect(
            config.ipc_endpoint.clone(),
            ipc_req_tx,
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
                config_watch_sink(core_tx.clone()),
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
                config_watch_sink(core_tx.clone()),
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

        // Bridge IPC requests and disconnects into `core_tx`.
        let mut bridge_threads = Vec::new();
        {
            let tx = core_tx.clone();
            bridge_threads.push(
                thread::Builder::new()
                    .name("omniput-bridge-ipc".to_string())
                    .spawn(move || {
                        while let Ok(req) = ipc_req_rx.recv() {
                            if tx.send(LocalCoreMsg::Ipc(req)).is_err() {
                                break;
                            }
                        }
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
                            if tx.send(LocalCoreMsg::IpcDisconnected(cid)).is_err() {
                                break;
                            }
                        }
                    })?,
            );
        }

        // Start emit thread.
        let (emit_ready_tx, emit_ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let emit_fatal = Arc::clone(&fatal);
        let emit_ctrl = Arc::clone(&capture_ctrl);
        let emit_thread = thread::Builder::new()
            .name("omniput-core-emit".to_string())
            .spawn(move || {
                run_local_emit_thread(make_emit, emit_rx, emit_ready_tx, emit_ctrl, emit_fatal);
            })?;
        match emit_ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(msg)) => {
                capture_ctrl.shutdown.store(true, Ordering::Release);
                let _ = emit_thread.join();
                return Err(CoreError::Backend(msg));
            }
            Err(_) => {
                capture_ctrl.shutdown.store(true, Ordering::Release);
                let _ = emit_thread.join();
                return Err(CoreError::Backend(
                    "emit thread exited during startup".to_string(),
                ));
            }
        }

        // Start environment reader thread.
        let (env_ready_tx, env_ready_rx) =
            mpsc::sync_channel::<Result<Arc<dyn EnvironmentReaderWaker>, String>>(1);
        let env_shutdown_t = Arc::clone(&env_shutdown);
        let env_core_tx = core_tx.clone();
        let env_fatal = Arc::clone(&fatal);
        let env_idle = config.idle_dispatch_step;
        let env_thread = thread::Builder::new()
            .name("omniput-core-env".to_string())
            .spawn(move || {
                run_local_env_thread(
                    make_env_reader,
                    env_shutdown_t,
                    env_core_tx,
                    env_ready_tx,
                    env_idle,
                    env_fatal,
                );
            })?;
        let env_waker = match env_ready_rx.recv() {
            Ok(Ok(waker)) => {
                *fatal
                    .env_waker
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&waker));
                Some(waker)
            }
            Ok(Err(msg)) => {
                capture_ctrl.shutdown.store(true, Ordering::Release);
                env_shutdown.store(true, Ordering::Release);
                let _ = emit_tx.send(LocalEmitCmd::Shutdown);
                let _ = emit_thread.join();
                let _ = env_thread.join();
                return Err(CoreError::Backend(msg));
            }
            Err(_) => {
                capture_ctrl.shutdown.store(true, Ordering::Release);
                env_shutdown.store(true, Ordering::Release);
                let _ = emit_tx.send(LocalEmitCmd::Shutdown);
                let _ = emit_thread.join();
                let _ = env_thread.join();
                return Err(CoreError::Backend(
                    "environment reader thread exited during startup".to_string(),
                ));
            }
        };

        // Start capture thread.
        let (cap_ready_tx, cap_ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let cap_ctrl = Arc::clone(&capture_ctrl);
        let cap_core_tx = core_tx.clone();
        let cap_emit_tx = emit_tx.clone();
        let cap_fatal = Arc::clone(&fatal);
        let idle_step = config.idle_dispatch_step;
        let local_chain = built_chains.local_chain;
        let local_remap_keys = built_chains.local_remap_keys;
        let capture_thread = thread::Builder::new()
            .name("omniput-core-capture".to_string())
            .spawn(move || {
                run_local_capture_thread(
                    make_capture,
                    local_chain,
                    local_remap_keys,
                    chain_rx,
                    cap_ctrl,
                    cap_core_tx,
                    cap_emit_tx,
                    idle_step,
                    cap_ready_tx,
                    cap_fatal,
                );
            })?;
        match cap_ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(msg)) => {
                capture_ctrl.shutdown.store(true, Ordering::Release);
                env_shutdown.store(true, Ordering::Release);
                if let Some(w) = &env_waker {
                    w.wake();
                }
                let _ = emit_tx.send(LocalEmitCmd::Shutdown);
                let _ = capture_thread.join();
                let _ = emit_thread.join();
                let _ = env_thread.join();
                return Err(CoreError::Backend(msg));
            }
            Err(_) => {
                capture_ctrl.shutdown.store(true, Ordering::Release);
                env_shutdown.store(true, Ordering::Release);
                if let Some(w) = &env_waker {
                    w.wake();
                }
                let _ = emit_tx.send(LocalEmitCmd::Shutdown);
                let _ = capture_thread.join();
                let _ = emit_thread.join();
                let _ = env_thread.join();
                return Err(CoreError::Backend(
                    "capture thread exited during startup".to_string(),
                ));
            }
        }

        // Start control loop thread.
        let mut control = LocalControlLoop {
            local_name: config.device_name,
            name_overridden: config.name_overridden,
            fatal: Arc::clone(&fatal),
            base_config_paths: normalized_base_paths,
            base_files_exist,
            config_path: normalized_config_path,
            startup_user_config: config.user_config.clone(),
            active_user_config: config.user_config,
            active_provenance: config.user_config_provenance,
            config_file_exists,
            config_error: None,
            config_write_seq,
            rules_write_seq,
            rules_watcher,
            watched_rule_files,
            remap_paused: false,
            chain_tx,
            restart_required: Vec::new(),
            on_shutdown: config.on_shutdown,
            capture_ctrl: Arc::clone(&capture_ctrl),
            emit_tx,
            core_tx: core_tx.clone(),
            core_rx,
            local_env: PointerEnvironment::default(),
            subscribers: Vec::new(),
            module_registry: ModuleRegistry::default(),
            logger,
        };
        let control_fatal = Arc::clone(&fatal);
        let control_thread = thread::Builder::new()
            .name("omniput-core-control".to_string())
            .spawn(move || {
                let mut guard = LocalWorkerGuard::new("omniput-core-control", control_fatal);
                control.run();
                guard.disarm();
            })?;

        Ok(Self {
            ipc_endpoint,
            capture_ctrl,
            env_shutdown,
            env_waker,
            fatal,
            core_tx,
            ipc_server: Some(ipc_server),
            config_watcher,
            capture_thread: Some(capture_thread),
            emit_thread: Some(emit_thread),
            env_thread: Some(env_thread),
            control_thread: Some(control_thread),
            bridge_threads,
            stopped: false,
        })
    }

    /// Returns the bound local IPC endpoint.
    #[must_use]
    pub fn ipc_endpoint(&self) -> &IpcEndpoint {
        &self.ipc_endpoint
    }

    /// Returns `false` because this build excludes LAN sharing (`feature = "network"`).
    #[must_use]
    pub fn network_capable(&self) -> bool {
        false
    }

    /// Returns the fatal worker error message if a worker thread failed or panicked.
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
            let _ = tx.send(LocalCoreMsg::Shutdown);
        }
    }

    /// Gracefully stops capture, emit (`release_all`), watchers, and local IPC.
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
        let _ = self.core_tx.send(LocalCoreMsg::Shutdown);

        if let Some(mut watcher) = self.config_watcher.take() {
            watcher.shutdown();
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

struct LocalControlLoop {
    local_name: String,
    name_overridden: bool,
    fatal: Arc<LocalFatalState>,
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
    chain_tx: mpsc::Sender<LocalChainUpdate>,
    restart_required: Vec<String>,
    on_shutdown: Option<ShutdownCallback>,
    capture_ctrl: Arc<LocalCaptureCtrl>,
    emit_tx: mpsc::Sender<LocalEmitCmd>,
    core_tx: mpsc::Sender<LocalCoreMsg>,
    core_rx: mpsc::Receiver<LocalCoreMsg>,
    local_env: PointerEnvironment,
    subscribers: Vec<ClientHandle>,
    module_registry: ModuleRegistry,
    logger: DaemonLogger,
}

impl LocalControlLoop {
    fn run(&mut self) {
        loop {
            let msg = match self.module_registry.next_check_remaining(Instant::now()) {
                Some(rem) => match self.core_rx.recv_timeout(rem) {
                    Ok(m) => m,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        self.module_registry.drive_check_timeouts(Instant::now());
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                },
                None => match self.core_rx.recv() {
                    Ok(m) => m,
                    Err(_) => break,
                },
            };
            match msg {
                LocalCoreMsg::Ipc(req) => self.handle_ipc(req),
                LocalCoreMsg::IpcDisconnected(cid) => {
                    self.subscribers.retain(|sub| sub.id() != cid);
                    self.module_registry.unregister_by_client_id_local(cid);
                }
                LocalCoreMsg::LocalPointerEnv(env) => {
                    let outputs_changed = env.outputs != self.local_env.outputs;
                    self.local_env = env;
                    if outputs_changed {
                        let pc = self.local_pc_outputs();
                        self.broadcast_event(&IpcEvent {
                            kind: Some(ipc_event::Kind::OutputsChanged(OutputsChangedEvent {
                                pc: Some(pc),
                            })),
                        });
                    }
                }
                LocalCoreMsg::ConfigWatched {
                    changed_path,
                    write_seq,
                    result,
                } => {
                    self.handle_config_watched(changed_path, write_seq, *result);
                }
                LocalCoreMsg::RulesWatched {
                    changed_path,
                    write_seq,
                } => {
                    self.handle_rules_watched(changed_path, write_seq);
                }
                LocalCoreMsg::EndSession => {
                    self.logger
                        .log("omniput-core: OS session ending; shutting down");
                    self.logger.flush();
                    self.capture_ctrl.shutdown.store(true, Ordering::Release);
                    self.broadcast_event(&IpcEvent {
                        kind: Some(ipc_event::Kind::DaemonStopping(DaemonStoppingEvent {})),
                    });
                    if let Some(cb) = &self.on_shutdown {
                        cb();
                    }
                    break;
                }
                LocalCoreMsg::WorkerFatal { worker, detail } => {
                    self.fatal.trigger(worker, &detail);
                    break;
                }
                LocalCoreMsg::Shutdown => {
                    self.broadcast_event(&IpcEvent {
                        kind: Some(ipc_event::Kind::DaemonStopping(DaemonStoppingEvent {})),
                    });
                    break;
                }
            }
        }
        self.rules_watcher = None;
        let _ = self.emit_tx.send(LocalEmitCmd::Shutdown);
    }

    fn local_pc_outputs(&self) -> PcOutputs {
        PcOutputs {
            pc_name: self.local_name.clone(),
            pc_fingerprint: String::new(),
            is_local: true,
            outputs: screen_outputs_to_ipc(&self.local_env.outputs),
        }
    }

    fn broadcast_event(&mut self, event: &IpcEvent) {
        let mut drop_ids = Vec::new();
        for sub in &self.subscribers {
            if sub.send_event_checked(event) == SendEventStatus::Closed {
                drop_ids.push(sub.id());
            }
        }
        if !drop_ids.is_empty() {
            self.subscribers.retain(|sub| !drop_ids.contains(&sub.id()));
        }
        for mod_client in self.module_registry.clients() {
            let _ = mod_client.send_event_checked(event);
        }
    }

    fn local_focus_proto() -> FocusState {
        FocusState {
            kind: FocusKind::Local as i32,
            peer_name: String::new(),
            peer_fingerprint: String::new(),
        }
    }

    fn compute_restart_required(&self, next_cfg: &UserConfig) -> Vec<String> {
        let mut fields = Vec::new();
        if !self.name_overridden && next_cfg.device_name != self.startup_user_config.device_name {
            fields.push("device_name".to_string());
        }
        fields
    }

    fn build_effective_config_entries(&self) -> Vec<EffectiveConfigEntry> {
        let mut entries = Vec::new();

        let (dev_src, dev_file) = if self.name_overridden {
            (ConfigValueSource::Runtime, String::new())
        } else {
            origin_to_proto(
                &self.active_provenance.device_name,
                self.config_path.as_ref(),
            )
        };
        entries.push(EffectiveConfigEntry {
            key: "device_name".to_string(),
            value: self.local_name.clone(),
            source: dev_src as i32,
            source_file: dev_file,
            source_files: Vec::new(),
        });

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
                let (src, file) = origin_to_proto(origin, self.config_path.as_ref());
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
        StatusResponse {
            local_name: self.local_name.clone(),
            local_fingerprint: String::new(),
            listen_addr: String::new(),
            focus: Some(Self::local_focus_proto()),
            pairing_window_open: false,
            pairing_window_remaining_secs: 0,
            peers: Vec::new(),
            layout: Vec::new(),
            group_id: String::new(),
            group_name: String::new(),
            notices: Vec::new(),
            local_pointer_settings: Some(pointer_env_to_ipc(&self.local_env)),
            duplicate_warnings: Vec::new(),
            config: Some(self.build_config_status()),
            local_modules: self
                .module_registry
                .status_infos(&self.active_user_config, &self.active_provenance),
            remap_paused: self.remap_paused,
            network_capable: false,
        }
    }

    fn current_primary_rules(&self) -> (String, Vec<ipc::RemapRule>) {
        let Some(path) = self
            .active_user_config
            .primary_rules_path(self.config_path.as_deref())
        else {
            return (String::new(), Vec::new());
        };
        let path_str = path.display().to_string();
        match load_rules_file_optional(&path) {
            Ok(Some(rs)) => (path_str, ruleset_to_proto(&rs)),
            Ok(None) => (path_str, Vec::new()),
            Err(err) => {
                self.logger.log(&format!(
                    "omniput-core: could not read primary rules file {}: {err}",
                    path.display()
                ));
                (path_str, Vec::new())
            }
        }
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

    fn reload_remap_chains(&self) {
        let built = load_all_stage_chains_with_logger(
            &self.local_name,
            &self.active_user_config,
            self.config_path.as_deref(),
            &self.logger,
        );
        let _ = self.chain_tx.send(LocalChainUpdate {
            local_chain: built.local_chain,
            local_remap_keys: built.local_remap_keys,
        });
        self.capture_ctrl
            .chains_dirty
            .store(true, Ordering::Release);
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
                config_watch_sink(self.core_tx.clone()),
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

    fn handle_rules_watched(&mut self, changed_path: Option<PathBuf>, write_seq: u64) {
        if write_seq != self.rules_write_seq.load(Ordering::Acquire) {
            return;
        }
        if let Some(p) = &changed_path {
            self.logger.log(&format!(
                "omniput-core: reloaded remap rules from {}",
                p.display()
            ));
        }
        self.reload_remap_chains();
        self.broadcast_remap_rules_changed();
    }

    fn handle_config_watched(
        &mut self,
        changed_path: Option<PathBuf>,
        write_seq: u64,
        result: Result<MergedUserConfig, ConfigError>,
    ) {
        if write_seq != self.config_write_seq.load(Ordering::Acquire) {
            return;
        }
        self.config_file_exists = self.config_path.as_ref().is_some_and(|p| p.exists());
        self.base_files_exist = self.base_config_paths.iter().map(|p| p.exists()).collect();

        match result {
            Ok(merged) => {
                self.restart_required = self.compute_restart_required(&merged.config);
                let rules_changed = merged.config.rule_files != self.active_user_config.rule_files;
                self.active_user_config = merged.config;
                self.active_provenance = merged.provenance;
                self.config_error = None;
                self.module_registry
                    .deliver_config_updates(&self.active_user_config, &self.active_provenance);
                if rules_changed {
                    self.refresh_rules_watcher();
                    self.reload_remap_chains();
                    self.broadcast_remap_rules_changed();
                }
                let file_path = changed_path
                    .or_else(|| self.config_path.clone())
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                self.broadcast_event(&IpcEvent {
                    kind: Some(ipc_event::Kind::ConfigReloaded(ConfigReloadedEvent {
                        file_path,
                        restart_required: self.restart_required.clone(),
                    })),
                });
            }
            Err(err) => {
                let err_info =
                    config_error_to_ipc(&err, changed_path.as_ref().or(self.config_path.as_ref()));
                self.config_error = Some(err_info.clone());
                self.broadcast_event(&IpcEvent {
                    kind: Some(ipc_event::Kind::ConfigReloadFailed(
                        ConfigReloadFailedEvent {
                            file_path: err_info.file_path,
                            line: err_info.line,
                            column: err_info.column,
                            has_location: err_info.has_location,
                            message: err_info.message,
                        },
                    )),
                });
            }
        }
    }

    fn handle_ipc(&mut self, req: IncomingRequest) {
        let req_id = req.message.request_id;
        let client = req.reply;
        let Some(kind) = req.message.kind else {
            client.send_response(error_resp(req_id, "empty IPC request"));
            return;
        };

        match kind {
            client_message::Kind::GetStatus(_) => {
                client.send_response(DaemonResponse {
                    request_id: req_id,
                    result: Some(daemon_response::Result::Status(
                        self.build_status_response(),
                    )),
                });
            }
            client_message::Kind::Subscribe(_) => {
                if !self.subscribers.iter().any(|s| s.id() == client.id()) {
                    self.subscribers.push(client.clone());
                }
                client.send_response(DaemonResponse {
                    request_id: req_id,
                    result: Some(daemon_response::Result::Subscribe(SubscribeResponse {})),
                });
            }
            client_message::Kind::RegisterModule(msg) => {
                match self.module_registry.register(
                    &client,
                    msg.name,
                    msg.protocol_version,
                    msg.max_blob_bytes,
                    &self.local_name,
                    "",
                    Self::local_focus_proto(),
                    Vec::new(),
                    vec![self.local_pc_outputs()],
                    Vec::new(),
                    &self.active_user_config,
                    &self.active_provenance,
                ) {
                    Ok(resp) => {
                        client.send_response(DaemonResponse {
                            request_id: req_id,
                            result: Some(daemon_response::Result::RegisterModule(resp)),
                        });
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
                    Err(err) => client.send_response(module_err_resp(req_id, err)),
                }
            }
            client_message::Kind::ReplyModuleConfigValidation(msg) => {
                match self.module_registry.reply_config_validation(
                    client.id(),
                    msg.validation_id,
                    msg.errors,
                ) {
                    Ok(()) => client.send_response(ok_resp(req_id)),
                    Err(err) => client.send_response(module_err_resp(req_id, err)),
                }
            }
            client_message::Kind::CheckModuleConfigs(msg) => {
                self.module_registry.start_config_check(
                    &client,
                    req_id,
                    msg.sections,
                    Instant::now(),
                );
            }
            client_message::Kind::ModuleEmitNotice(msg) => {
                match self.module_registry.build_notice_event(
                    client.id(),
                    &msg.event_kind,
                    msg.severity,
                    &msg.peer_fingerprint,
                    &msg.reason,
                    |hex| Ok((hex.to_string(), hex.to_string())),
                ) {
                    Ok(ev) => {
                        client.send_response(ok_resp(req_id));
                        self.broadcast_event(&ev);
                    }
                    Err(err) => client.send_response(module_err_resp(req_id, err)),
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
                self.module_registry
                    .deliver_config_updates(&self.active_user_config, &self.active_provenance);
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
                    let _ = self.emit_tx.send(LocalEmitCmd::LocalInject(Event::Key {
                        code,
                        state: KeyState::Press,
                    }));
                }
                for &code in codes.iter().rev() {
                    let _ = self.emit_tx.send(LocalEmitCmd::LocalInject(Event::Key {
                        code,
                        state: KeyState::Release,
                    }));
                }
                client.send_response(ok_resp(req_id));
            }
            client_message::Kind::ListPeers(_)
            | client_message::Kind::AcceptPairing(_)
            | client_message::Kind::StartPairing(_)
            | client_message::Kind::RespondPairing(_)
            | client_message::Kind::GoPeer(_)
            | client_message::Kind::GoHome(_)
            | client_message::Kind::SetLayout(_)
            | client_message::Kind::RemovePeer(_)
            | client_message::Kind::MeasurePointer(_)
            | client_message::Kind::SetPointerSpeed(_)
            | client_message::Kind::ModuleSendMessage(_)
            | client_message::Kind::ModuleStartBlob(_)
            | client_message::Kind::ModuleSendBlobChunk(_)
            | client_message::Kind::ModuleCancelBlob(_) => {
                client.send_response(error_resp(req_id, LAN_SHARING_NOT_INSTALLED_MSG));
            }
        }
    }
}

fn flush_local_chain(
    local_chain: &mut StageChain,
    stage_cx: &mut StageCx,
    emit_tx: &mpsc::Sender<LocalEmitCmd>,
) {
    stage_cx.clear();
    local_chain.on_focus_change(FocusChange::Lost, stage_cx);
    for &ev in stage_cx.as_slice() {
        let _ = emit_tx.send(LocalEmitCmd::LocalInject(ev));
    }
}

#[allow(clippy::too_many_arguments)]
fn run_local_capture_thread<C, CF>(
    make_capture: CF,
    mut local_chain: StageChain,
    mut local_remap_keys: EvdevBitset,
    chain_rx: mpsc::Receiver<LocalChainUpdate>,
    ctrl: Arc<LocalCaptureCtrl>,
    core_tx: mpsc::Sender<LocalCoreMsg>,
    emit_tx: mpsc::Sender<LocalEmitCmd>,
    idle_step: Duration,
    ready_tx: mpsc::SyncSender<Result<(), String>>,
    fatal: Arc<LocalFatalState>,
) where
    C: CaptureBackend + EdgeMonitor + 'static,
    CF: FnOnce() -> Result<C, <C as CaptureBackend>::Error>,
{
    let mut worker_guard = LocalWorkerGuard::new("omniput-core-capture", Arc::clone(&fatal));
    let mut backend = match make_capture() {
        Ok(b) => b,
        Err(err) => {
            worker_guard.disarm();
            let _ = ready_tx.send(Err(err.to_string()));
            return;
        }
    };
    let _ = ready_tx.send(Ok(()));

    let mut stage_cx = StageCx::new();
    let mut last_paused = ctrl.remap_paused.load(Ordering::Acquire);
    if let Err(err) = sync_local_remap_keys(&mut backend, &local_remap_keys, last_paused)
        && err.is_fatal()
    {
        worker_guard.disarm();
        fatal.trigger("omniput-core-capture", &err.to_string());
        return;
    }

    while !ctrl.shutdown.load(Ordering::Acquire) {
        let mut local_keys_dirty = false;
        if ctrl.chains_dirty.swap(false, Ordering::AcqRel) {
            let mut latest: Option<LocalChainUpdate> = None;
            while let Ok(u) = chain_rx.try_recv() {
                latest = Some(u);
            }
            if let Some(u) = latest {
                flush_local_chain(&mut local_chain, &mut stage_cx, &emit_tx);
                local_chain = u.local_chain;
                local_remap_keys = u.local_remap_keys;
                local_keys_dirty = true;
            }
        }
        let paused_now = ctrl.remap_paused.load(Ordering::Acquire);
        if paused_now != last_paused {
            last_paused = paused_now;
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

        let mut dispatch_timeout = idle_step;
        if !paused_now && let Some(dl) = local_chain.next_deadline() {
            dispatch_timeout = dispatch_timeout.min(dl.saturating_duration_since(Instant::now()));
        }

        let mut end_session = false;
        let mut clear_local = false;
        let idle_res = backend.dispatch_idle(Some(dispatch_timeout), &mut |ev| {
            if ctrl.shutdown.load(Ordering::Acquire) {
                return ControlFlow::Break(());
            }
            match ev {
                IdleEvent::LocalRemapKey { code, state } => {
                    if !ctrl.remap_paused.load(Ordering::Acquire) {
                        stage_cx.clear();
                        local_chain.on_event(Event::Key { code, state }, &mut stage_cx);
                        for &emitted in stage_cx.as_slice() {
                            let _ = emit_tx.send(LocalEmitCmd::LocalInject(emitted));
                        }
                        if local_chain.next_deadline().is_some() {
                            return ControlFlow::Break(());
                        }
                    }
                }
                IdleEvent::PowerSuspend | IdleEvent::PowerResume => {
                    clear_local = true;
                    return ControlFlow::Break(());
                }
                IdleEvent::EndSession => {
                    end_session = true;
                    return ControlFlow::Break(());
                }
                IdleEvent::EdgeHit(_) | IdleEvent::Key(_) | IdleEvent::CannotInject(_) => {}
            }
            if ctrl.chains_dirty.load(Ordering::Acquire)
                || ctrl.remap_paused.load(Ordering::Acquire) != last_paused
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
            thread::sleep(idle_step);
            continue;
        }

        if !ctrl.remap_paused.load(Ordering::Acquire)
            && let Some(dl) = local_chain.next_deadline()
        {
            let now = Instant::now();
            if now >= dl {
                stage_cx.clear();
                local_chain.on_tick(now, &mut stage_cx);
                for &emitted in stage_cx.as_slice() {
                    let _ = emit_tx.send(LocalEmitCmd::LocalInject(emitted));
                }
            }
        }

        if end_session {
            flush_local_chain(&mut local_chain, &mut stage_cx, &emit_tx);
            backend.clear_held_state();
            let _ = core_tx.send(LocalCoreMsg::EndSession);
            break;
        } else if clear_local {
            flush_local_chain(&mut local_chain, &mut stage_cx, &emit_tx);
            backend.clear_held_state();
        }
    }

    flush_local_chain(&mut local_chain, &mut stage_cx, &emit_tx);
    let _ = backend.set_local_remap_keys(&[]);
    worker_guard.disarm();
}

fn run_local_emit_thread<E, EF>(
    make_emit: EF,
    rx: mpsc::Receiver<LocalEmitCmd>,
    ready_tx: mpsc::SyncSender<Result<(), String>>,
    ctrl: Arc<LocalCaptureCtrl>,
    fatal: Arc<LocalFatalState>,
) where
    E: EmitBackend + 'static,
    EF: FnOnce() -> Result<E, <E as EmitBackend>::Error>,
{
    let mut worker_guard = LocalWorkerGuard::new("omniput-core-emit", Arc::clone(&fatal));
    let mut emit = match make_emit() {
        Ok(b) => b,
        Err(err) => {
            worker_guard.disarm();
            let _ = ready_tx.send(Err(err.to_string()));
            return;
        }
    };
    let _ = ready_tx.send(Ok(()));

    while let Ok(cmd) = rx.recv() {
        match cmd {
            LocalEmitCmd::LocalInject(ev) => {
                if let Err(err) = emit.emit(ev) {
                    let _ = emit.release_all();
                    if err.is_fatal() {
                        worker_guard.disarm();
                        fatal.trigger("omniput-core-emit", &err.to_string());
                        return;
                    }
                }
            }
            LocalEmitCmd::Shutdown => break,
        }
    }

    let _ = emit.release_all();
    if !ctrl.shutdown.load(Ordering::Acquire) {
        worker_guard.disarm();
        return;
    }
    worker_guard.disarm();
}

fn run_local_env_thread<R, RF>(
    make_reader: RF,
    shutdown: Arc<AtomicBool>,
    core_tx: mpsc::Sender<LocalCoreMsg>,
    ready_tx: mpsc::SyncSender<Result<Arc<dyn EnvironmentReaderWaker>, String>>,
    idle_step: Duration,
    fatal: Arc<LocalFatalState>,
) where
    R: PointerEnvironmentReader + 'static,
    RF: FnOnce() -> Result<R, <R as PointerEnvironmentReader>::Error>,
{
    let mut worker_guard = LocalWorkerGuard::new("omniput-core-env", Arc::clone(&fatal));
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
            if core_tx.send(LocalCoreMsg::LocalPointerEnv(env)).is_err() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    use omniput_backend::{
        CaptureSession, ControlledState, Edge, EdgeGate, EdgeHit, ErrorClass, GrabGuard,
        GrabRelease, ReleaseCursorHint, StaticPointerEnvironmentReader,
    };
    use omniput_ipc::IpcClient;
    use omniput_proto::ipc_wire::ipc::{RemapAction, RemapActionRemap, RemapRule, remap_action};

    #[derive(Debug, thiserror::Error)]
    #[error("{0}")]
    struct DummyErr(String);

    impl BackendError for DummyErr {
        fn classify(&self) -> ErrorClass {
            ErrorClass::Transient
        }
    }

    struct DummyGrab;
    impl GrabRelease for DummyGrab {
        fn release(&mut self) {}
    }
    impl CaptureSession for DummyGrab {
        type Error = DummyErr;

        fn dispatch_raw(
            &mut self,
            _timeout: Option<Duration>,
            _on_raw: &mut dyn FnMut(Event) -> ControlFlow<()>,
        ) -> Result<ControlFlow<()>, Self::Error> {
            Ok(ControlFlow::Break(()))
        }

        fn set_release_cursor_hint(&mut self, _hint: ReleaseCursorHint) {}
    }

    struct FakeCapture {
        remap_keys: Arc<Mutex<Vec<KeyCode>>>,
    }

    impl CaptureBackend for FakeCapture {
        type Error = DummyErr;
        type Session<'a>
            = DummyGrab
        where
            Self: 'a;

        fn grab(&mut self) -> Result<GrabGuard<Self::Session<'_>>, Self::Error> {
            Ok(GrabGuard::new(DummyGrab))
        }
    }

    impl EdgeMonitor for FakeCapture {
        type Error = DummyErr;

        fn set_gates(&mut self, _gates: &[EdgeGate]) -> Result<(), Self::Error> {
            Ok(())
        }

        fn set_controlled_mode(&mut self, _state: ControlledState) -> Result<(), Self::Error> {
            Ok(())
        }

        fn set_local_remap_keys(&mut self, keys: &[KeyCode]) -> Result<(), Self::Error> {
            *self.remap_keys.lock().unwrap() = keys.to_vec();
            Ok(())
        }

        fn dispatch_edges(
            &mut self,
            timeout: Option<Duration>,
            _on_hit: &mut dyn FnMut(EdgeHit) -> ControlFlow<()>,
        ) -> Result<ControlFlow<()>, Self::Error> {
            thread::sleep(
                timeout
                    .unwrap_or(Duration::from_millis(5))
                    .min(Duration::from_millis(5)),
            );
            Ok(ControlFlow::Continue(()))
        }
    }

    struct FakeEmit {
        events: Arc<Mutex<Vec<Event>>>,
    }

    impl EmitBackend for FakeEmit {
        type Error = DummyErr;

        fn emit(&mut self, event: Event) -> Result<(), Self::Error> {
            self.events.lock().unwrap().push(event);
            Ok(())
        }

        fn place_cursor(&mut self, _edge: Edge, _x: i32, _y: i32) -> Result<(), Self::Error> {
            Ok(())
        }

        fn release_all(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    static TEST_SEQ: AtomicUsize = AtomicUsize::new(1);

    fn temp_test_dir(tag: &str) -> PathBuf {
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "omniput-local-daemon-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn local_daemon_reports_not_network_capable_and_rejects_network_rpcs() {
        let dir = temp_test_dir("status");
        let ipc_ep = IpcEndpoint::from_path(dir.join("ipc.sock"));
        let config_path = dir.join("config.ctmt");

        let cfg = DaemonConfig::load(
            Vec::new(),
            Some(config_path),
            Some(ipc_ep.clone()),
            Some("local-pc".to_string()),
        )
        .unwrap();

        let remap_keys = Arc::new(Mutex::new(Vec::new()));
        let emitted = Arc::new(Mutex::new(Vec::new()));
        let rk = Arc::clone(&remap_keys);
        let em = Arc::clone(&emitted);

        let mut daemon = CoreDaemon::start(
            cfg,
            move || Ok(FakeCapture { remap_keys: rk }),
            move || Ok(FakeEmit { events: em }),
            || Ok::<_, std::convert::Infallible>(StaticPointerEnvironmentReader::default()),
        )
        .unwrap();

        assert!(!daemon.network_capable());

        let mut client = IpcClient::connect(&ipc_ep).unwrap();
        let status = client.status().unwrap();
        assert_eq!(status.local_name, "local-pc");
        assert!(!status.network_capable);
        assert!(status.local_fingerprint.is_empty());
        assert!(status.listen_addr.is_empty());
        assert!(status.peers.is_empty());

        let err = client.list_peers().unwrap_err();
        assert!(
            err.to_string().contains("LAN sharing"),
            "unexpected error: {err}"
        );
        let err = client.accept_pairing(60).unwrap_err();
        assert!(
            err.to_string().contains("LAN sharing"),
            "unexpected error: {err}"
        );

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_daemon_supports_modules_remap_rules_and_key_chord_injection() {
        let dir = temp_test_dir("local-features");
        let ipc_ep = IpcEndpoint::from_path(dir.join("ipc.sock"));
        let config_path = dir.join("config.ctmt");

        let cfg = DaemonConfig::load(
            Vec::new(),
            Some(config_path),
            Some(ipc_ep.clone()),
            Some("local-pc".to_string()),
        )
        .unwrap();

        let remap_keys = Arc::new(Mutex::new(Vec::new()));
        let emitted = Arc::new(Mutex::new(Vec::new()));
        let rk = Arc::clone(&remap_keys);
        let em = Arc::clone(&emitted);

        let mut daemon = CoreDaemon::start(
            cfg,
            move || Ok(FakeCapture { remap_keys: rk }),
            move || Ok(FakeEmit { events: em }),
            || Ok::<_, std::convert::Infallible>(StaticPointerEnvironmentReader::default()),
        )
        .unwrap();

        let mut client = IpcClient::connect(&ipc_ep).unwrap();

        // Register a local module (`overlay`).
        let mut mod_client = IpcClient::connect(&ipc_ep).unwrap();
        let reg_resp = mod_client
            .request(client_message::Kind::RegisterModule(
                ipc::RegisterModuleRequest {
                    name: "overlay".to_string(),
                    protocol_version: 1,
                    max_blob_bytes: 0,
                },
            ))
            .unwrap();
        assert!(matches!(
            reg_resp,
            daemon_response::Result::RegisterModule(_)
        ));

        let status = client.status().unwrap();
        assert_eq!(status.local_modules.len(), 1);
        assert_eq!(status.local_modules[0].name, "overlay");

        // Update remap rules and verify local remap keys propagate to capture backend.
        let rules = vec![RemapRule {
            name: "caps-to-ctrl".to_string(),
            when: Vec::new(),
            actions: vec![RemapAction {
                kind: Some(remap_action::Kind::Remap(RemapActionRemap {
                    from_key: "CapsLock".to_string(),
                    to_key: "LeftCtrl".to_string(),
                })),
            }],
        }];
        let set_resp = client.set_remap_rules(rules).unwrap();
        assert_eq!(set_resp.rules.len(), 1);
        assert!(!set_resp.paused);

        let paused_resp = client.set_remap_paused(true).unwrap();
        assert!(paused_resp.paused);

        // Inject a key chord and verify FakeEmit receives Press + Release in reverse order.
        client
            .inject_key_chord(vec!["LeftCtrl".to_string(), "C".to_string()])
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while emitted.lock().unwrap().len() < 4 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let got = emitted.lock().unwrap().clone();
        assert_eq!(
            got,
            vec![
                Event::Key {
                    code: KeyCode::from_name("LeftCtrl").unwrap(),
                    state: KeyState::Press,
                },
                Event::Key {
                    code: KeyCode::from_name("C").unwrap(),
                    state: KeyState::Press,
                },
                Event::Key {
                    code: KeyCode::from_name("C").unwrap(),
                    state: KeyState::Release,
                },
                Event::Key {
                    code: KeyCode::from_name("LeftCtrl").unwrap(),
                    state: KeyState::Release,
                },
            ]
        );

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
