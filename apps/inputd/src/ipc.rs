//! Background IPC supervisor connecting `omniput-inputd` to `omniput-daemon`.
//!
//! Runs on a dedicated OS thread completely off the input hot path:
//! - Connects to `omniput-daemon` over `omniput-ipc` with capped exponential
//!   backoff (`250 ms` .. `5 s`).
//! - Queries `status()` (for `local_name`) and `get_remap_rules()` on every
//!   connect/reconnect.
//! - Subscribes to `IpcEvent::RemapRulesChanged`, parses/validates the protobuf
//!   rules into a [`RuleSet`] off the hot path, pushes the snapshot to the
//!   input loop, and triggers the platform wake callback.
//! - Accepts [`IpcCommand::SetRemapPaused`] from the input loop so a pre-stage
//!   emergency guard trip updates the daemon (and therefore the GUI) to
//!   `Paused` without blocking the input thread.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use omniput_config::RuleSet;
use omniput_core::pipeline::proto_to_ruleset;
use omniput_ipc::{IpcClient, IpcClientWriter, IpcEndpoint, IpcEventReceiver, default_ipc_endpoint};
use omniput_proto::ipc_wire::ipc::ipc_event;

const INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(5);
const EVENT_POLL_SLICE: Duration = Duration::from_millis(100);

/// Configuration for the background IPC supervisor thread.
#[derive(Debug, Clone)]
pub struct IpcSupervisorConfig {
    /// Explicit IPC socket path override; `None` resolves the default endpoint.
    pub endpoint: Option<IpcEndpoint>,
    /// Optional CLI `--name` override for `local_name`.
    pub local_name_override: Option<String>,
}

/// Live rule/pause snapshot pushed from the IPC supervisor to the input loop.
#[derive(Debug)]
pub struct IpcRulesSnapshot {
    pub local_name: String,
    pub ruleset: RuleSet,
    pub paused: bool,
}

/// Commands sent from the input loop to the IPC supervisor thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcCommand {
    /// Notify `omniput-daemon` to change remap pause state (e.g. emergency trip).
    SetRemapPaused(bool),
    /// Terminate the IPC supervisor thread cleanly.
    Shutdown,
}

/// Handle owning the background IPC supervisor thread.
pub struct IpcSupervisorHandle {
    cmd_tx: Sender<IpcCommand>,
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl IpcSupervisorHandle {
    /// Spawns the background IPC supervisor thread.
    ///
    /// Returns `(handle, updates_rx)` where `updates_rx` receives validated
    /// [`IpcRulesSnapshot`]s and `wake` is invoked after every send so the
    /// input poll loop wakes immediately.
    pub fn spawn(
        config: IpcSupervisorConfig,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> std::io::Result<(Self, Receiver<IpcRulesSnapshot>)> {
        let (update_tx, update_rx) = mpsc::channel();
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_worker = Arc::clone(&shutdown);

        let thread = thread::Builder::new()
            .name("omniput-inputd-ipc".to_string())
            .spawn(move || {
                run_supervisor(config, update_tx, cmd_rx, shutdown_worker, wake);
            })?;

        Ok((
            Self {
                cmd_tx,
                shutdown,
                thread: Some(thread),
            },
            update_rx,
        ))
    }

    /// Requests that the IPC thread notify `omniput-daemon` that remapping has
    /// been paused by the pre-stage emergency guard.
    pub fn report_emergency_pause(&self) {
        let _ = self.cmd_tx.send(IpcCommand::SetRemapPaused(true));
    }

    /// Stops the IPC supervisor thread and waits for it to exit.
    pub fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = self.cmd_tx.send(IpcCommand::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for IpcSupervisorHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_supervisor(
    config: IpcSupervisorConfig,
    update_tx: Sender<IpcRulesSnapshot>,
    cmd_rx: Receiver<IpcCommand>,
    shutdown: Arc<AtomicBool>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let mut backoff = INITIAL_BACKOFF;
    let mut pending_pause: Option<bool> = None;

    while !shutdown.load(Ordering::Acquire) {
        if drain_offline_commands(&cmd_rx, &shutdown, &mut pending_pause) {
            return;
        }

        let endpoint = match &config.endpoint {
            Some(ep) => ep.clone(),
            None => match default_ipc_endpoint() {
                Ok(ep) => ep,
                Err(err) => {
                    eprintln!(
                        "omniput-inputd: IPC endpoint unavailable ({err}); retrying in {backoff:?}"
                    );
                    if sleep_with_commands(&cmd_rx, &shutdown, backoff, &mut pending_pause) {
                        return;
                    }
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
            },
        };

        let sub = match IpcClient::connect(&endpoint).and_then(IpcClient::subscribe) {
            Ok(sub) => {
                backoff = INITIAL_BACKOFF;
                eprintln!(
                    "omniput-inputd: connected to daemon IPC at {}",
                    endpoint.as_path().display()
                );
                sub
            }
            Err(_) => {
                if sleep_with_commands(&cmd_rx, &shutdown, backoff, &mut pending_pause) {
                    return;
                }
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
        };

        let (writer, events) = sub.split();

        let local_name = match resolve_local_name(&writer, config.local_name_override.as_deref()) {
            Ok(name) => name,
            Err(err) => {
                eprintln!("omniput-inputd: IPC status query failed ({err}); reconnecting");
                continue;
            }
        };

        // If an emergency pause occurred while disconnected, publish it first
        // so the daemon and GUI reflect the paused state immediately.
        if let Some(paused) = pending_pause.take()
            && let Err(err) = writer.set_remap_paused(paused)
        {
            eprintln!("omniput-inputd: failed to sync emergency pause state to daemon: {err}");
            pending_pause = Some(paused);
        }

        match writer.get_remap_rules() {
            Ok(resp) => match proto_to_ruleset(&resp.rules) {
                Ok(ruleset) => {
                    let snapshot = IpcRulesSnapshot {
                        local_name: local_name.clone(),
                        ruleset,
                        paused: resp.paused,
                    };
                    if update_tx.send(snapshot).is_err() {
                        return;
                    }
                    wake();
                }
                Err(err) => {
                    eprintln!("omniput-inputd: ignoring invalid initial remap rules: {err}");
                }
            },
            Err(err) => {
                eprintln!("omniput-inputd: get_remap_rules failed ({err}); reconnecting");
                continue;
            }
        }

        if run_connected_loop(
            &writer,
            &events,
            &local_name,
            &update_tx,
            &cmd_rx,
            &shutdown,
            &wake,
            &mut pending_pause,
        ) {
            return;
        }

        eprintln!("omniput-inputd: daemon IPC disconnected; reconnecting");
    }
}

fn resolve_local_name(
    writer: &IpcClientWriter,
    override_name: Option<&str>,
) -> Result<String, omniput_ipc::IpcError> {
    if let Some(name) = override_name {
        return Ok(name.to_string());
    }
    let st = writer.status()?;
    if st.local_name.is_empty() {
        Ok("local".to_string())
    } else {
        Ok(st.local_name)
    }
}

#[allow(clippy::too_many_arguments)]
fn run_connected_loop(
    writer: &IpcClientWriter,
    events: &IpcEventReceiver,
    local_name: &str,
    update_tx: &Sender<IpcRulesSnapshot>,
    cmd_rx: &Receiver<IpcCommand>,
    shutdown: &AtomicBool,
    wake: &Arc<dyn Fn() + Send + Sync>,
    pending_pause: &mut Option<bool>,
) -> bool {
    loop {
        if shutdown.load(Ordering::Acquire) {
            return true;
        }

        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                IpcCommand::Shutdown => return true,
                IpcCommand::SetRemapPaused(paused) => {
                    if let Err(err) = writer.set_remap_paused(paused) {
                        eprintln!(
                            "omniput-inputd: failed to notify daemon of pause state: {err}"
                        );
                        *pending_pause = Some(paused);
                        return false;
                    }
                }
            }
        }

        match events.recv_timeout(EVENT_POLL_SLICE) {
            Ok(Some(ev)) => match ev.kind {
                Some(ipc_event::Kind::RemapRulesChanged(changed)) => {
                    match proto_to_ruleset(&changed.rules) {
                        Ok(ruleset) => {
                            let snapshot = IpcRulesSnapshot {
                                local_name: local_name.to_string(),
                                ruleset,
                                paused: changed.paused,
                            };
                            if update_tx.send(snapshot).is_err() {
                                return true;
                            }
                            wake();
                        }
                        Err(err) => {
                            eprintln!(
                                "omniput-inputd: ignoring invalid RemapRulesChanged update: {err}"
                            );
                        }
                    }
                }
                Some(ipc_event::Kind::DaemonStopping(_)) => {
                    return false;
                }
                _ => {}
            },
            Ok(None) => {}
            Err(_) => return false,
        }
    }
}

fn drain_offline_commands(
    cmd_rx: &Receiver<IpcCommand>,
    shutdown: &AtomicBool,
    pending_pause: &mut Option<bool>,
) -> bool {
    if shutdown.load(Ordering::Acquire) {
        return true;
    }
    while let Ok(cmd) = cmd_rx.try_recv() {
        match cmd {
            IpcCommand::Shutdown => return true,
            IpcCommand::SetRemapPaused(paused) => *pending_pause = Some(paused),
        }
    }
    false
}

fn sleep_with_commands(
    cmd_rx: &Receiver<IpcCommand>,
    shutdown: &AtomicBool,
    duration: Duration,
    pending_pause: &mut Option<bool>,
) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        if shutdown.load(Ordering::Acquire) {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let slice = (deadline - now).min(EVENT_POLL_SLICE);
        match cmd_rx.recv_timeout(slice) {
            Ok(IpcCommand::Shutdown) => return true,
            Ok(IpcCommand::SetRemapPaused(paused)) => *pending_pause = Some(paused),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return true,
        }
    }
}
