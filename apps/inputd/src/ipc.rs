//! Background IPC supervisor connecting `omniput-inputd` to `omniput-daemon`.
//!
//! Runs on a dedicated OS thread completely off the input hot path:
//! - Connects to `omniput-daemon` over `omniput-ipc` with capped exponential
//!   backoff (`250 ms` .. `15 s`), resetting backoff only after the full startup
//!   handshake (`subscribe` + `status` + `get_remap_rules`) succeeds.
//! - Deduplicates identical consecutive connection/handshake error messages so
//!   an unreachable or older `omniput-daemon` never spams logs.
//! - Queries `status()` (for `local_name` and `overlay` module hotkey config)
//!   and `get_remap_rules()` on every connect/reconnect.
//! - Subscribes to `IpcEvent::RemapRulesChanged` (parsing/validating protobuf
//!   rules into a [`RuleSet`] off the hot path) and `IpcEvent::ConfigReloaded`
//!   (refreshing `status()` so `overlay.hotkey` / `overlay.enabled` hot-reload
//!   automatically), pushing updates to the input loop and triggering the
//!   platform wake callback.
//! - Accepts [`IpcCommand::SetRemapPaused`] and [`IpcCommand::OverlayEvent`]
//!   from the input loop without blocking the input thread.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use omniput_config::RuleSet;
use omniput_core::pipeline::proto_to_ruleset;
use omniput_ipc::{
    IpcClient, IpcClientWriter, IpcEndpoint, IpcEventReceiver, default_ipc_endpoint,
};
use omniput_proto::ipc_wire::ipc::{FocusKind, FocusState, ipc_event};

use crate::hotkey::{
    OverlayHotkeyBinding, OverlayHotkeyEvent, extract_overlay_hotkeys_from_status,
};

const INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(15);
const EVENT_POLL_SLICE: Duration = Duration::from_millis(20);
#[cfg(unix)]
const OVERLAY_TOGGLE_TIMEOUT: Duration = Duration::from_millis(200);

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

/// Live state updates pushed from the IPC supervisor thread to the input loop.
#[derive(Debug)]
pub enum IpcUpdate {
    /// Updated remap ruleset and pause state.
    Rules(IpcRulesSnapshot),
    /// Updated `omniput-overlay` global hotkey bindings (empty when absent or disabled).
    OverlayHotkeys(Vec<OverlayHotkeyBinding>),
    /// Whether `omniput-daemon` focus is currently local (`true`) or controlling
    /// a remote peer (`false`).
    FocusLocal(bool),
}

/// Commands sent from the input loop to the IPC supervisor thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcCommand {
    /// Notify `omniput-daemon` to change remap pause state (e.g. emergency trip).
    SetRemapPaused(bool),
    /// Send `"press <id>\n"` or `"release <id>\n"` to `omniput-overlay`'s local Unix control socket.
    OverlayEvent {
        id: Arc<str>,
        event: OverlayHotkeyEvent,
    },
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
    /// [`IpcUpdate`]s and `wake` is invoked after every send so the input poll
    /// loop wakes immediately.
    pub fn spawn(
        config: IpcSupervisorConfig,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> std::io::Result<(Self, Receiver<IpcUpdate>)> {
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

    /// Requests that the background IPC thread send `"press <id>\n"` or
    /// `"release <id>\n"` to `omniput-overlay`'s local Unix control socket
    /// without blocking the input hot path.
    pub fn trigger_overlay_event(&self, id: Arc<str>, event: OverlayHotkeyEvent) {
        let _ = self.cmd_tx.send(IpcCommand::OverlayEvent { id, event });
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

fn is_focus_local(focus: Option<&FocusState>) -> bool {
    focus.is_none_or(|f| f.kind != FocusKind::Remote as i32)
}

fn next_backoff(current: Duration) -> Duration {
    current.saturating_mul(2).min(MAX_BACKOFF)
}

fn should_log_error(last_logged_error: &mut Option<String>, msg: &str) -> bool {
    if last_logged_error.as_deref() == Some(msg) {
        return false;
    }
    *last_logged_error = Some(msg.to_string());
    true
}

fn log_error_once(last_logged_error: &mut Option<String>, msg: &str) {
    if should_log_error(last_logged_error, msg) {
        eprintln!("{msg}");
    }
}

fn is_outdated_daemon_error(err_msg: &str) -> bool {
    let lower = err_msg.to_ascii_lowercase();
    lower.contains("empty ipc request")
        || lower.contains("unsupported")
        || lower.contains("unknown request")
        || lower.contains("unimplemented")
}

fn format_get_remap_rules_error(err: &dyn std::fmt::Display) -> String {
    let err_str = err.to_string();
    if is_outdated_daemon_error(&err_str) {
        format!(
            "omniput-inputd: get_remap_rules failed ({err_str}) — the running omniput-daemon is older than omniput-inputd; please restart omniput-daemon"
        )
    } else {
        format!("omniput-inputd: get_remap_rules failed ({err_str}); retrying")
    }
}

fn run_supervisor(
    config: IpcSupervisorConfig,
    update_tx: Sender<IpcUpdate>,
    cmd_rx: Receiver<IpcCommand>,
    shutdown: Arc<AtomicBool>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let mut backoff = INITIAL_BACKOFF;
    let mut pending_pause: Option<bool> = None;
    let mut last_logged_error: Option<String> = None;

    while !shutdown.load(Ordering::Acquire) {
        if drain_offline_commands(&cmd_rx, &shutdown, &mut pending_pause) {
            return;
        }

        let endpoint = match &config.endpoint {
            Some(ep) => ep.clone(),
            None => match default_ipc_endpoint() {
                Ok(ep) => ep,
                Err(err) => {
                    let msg = format!("omniput-inputd: IPC endpoint unavailable ({err}); retrying");
                    log_error_once(&mut last_logged_error, &msg);
                    if sleep_with_commands(&cmd_rx, &shutdown, backoff, &mut pending_pause) {
                        return;
                    }
                    backoff = next_backoff(backoff);
                    continue;
                }
            },
        };

        let sub = match IpcClient::connect(&endpoint).and_then(IpcClient::subscribe) {
            Ok(sub) => sub,
            Err(_) => {
                if sleep_with_commands(&cmd_rx, &shutdown, backoff, &mut pending_pause) {
                    return;
                }
                backoff = next_backoff(backoff);
                continue;
            }
        };

        let (writer, events) = sub.split();

        let status = match writer.status() {
            Ok(st) => st,
            Err(err) => {
                let msg = format!("omniput-inputd: IPC status query failed ({err}); retrying");
                log_error_once(&mut last_logged_error, &msg);
                if sleep_with_commands(&cmd_rx, &shutdown, backoff, &mut pending_pause) {
                    return;
                }
                backoff = next_backoff(backoff);
                continue;
            }
        };

        // Push overlay hotkey config and current focus state as soon as `status()`
        // succeeds so overlay triggering and remote passthrough still work even if
        // an older daemon rejects `get_remap_rules`.
        let overlay_hotkeys = extract_overlay_hotkeys_from_status(&status);
        if update_tx
            .send(IpcUpdate::OverlayHotkeys(overlay_hotkeys))
            .is_err()
        {
            return;
        }
        let focus_is_local = is_focus_local(status.focus.as_ref());
        if update_tx
            .send(IpcUpdate::FocusLocal(focus_is_local))
            .is_err()
        {
            return;
        }
        wake();

        let remap_resp = match writer.get_remap_rules() {
            Ok(resp) => resp,
            Err(err) => {
                if !focus_is_local {
                    if update_tx.send(IpcUpdate::FocusLocal(true)).is_err() {
                        return;
                    }
                    wake();
                }
                let msg = format_get_remap_rules_error(&err);
                log_error_once(&mut last_logged_error, &msg);
                if sleep_with_commands(&cmd_rx, &shutdown, backoff, &mut pending_pause) {
                    return;
                }
                backoff = next_backoff(backoff);
                continue;
            }
        };

        // Full startup handshake (subscribe + status + get_remap_rules) succeeded;
        // only now reset reconnect backoff and error deduplication state.
        backoff = INITIAL_BACKOFF;
        last_logged_error = None;
        eprintln!(
            "omniput-inputd: connected to daemon IPC at {}",
            endpoint.as_path().display()
        );

        let local_name = match config.local_name_override.as_deref() {
            Some(name) => name.to_string(),
            None if status.local_name.is_empty() => "local".to_string(),
            None => status.local_name.clone(),
        };

        // If an emergency pause occurred while disconnected, publish it first
        // so the daemon and GUI reflect the paused state immediately.
        if let Some(paused) = pending_pause.take()
            && let Err(err) = writer.set_remap_paused(paused)
        {
            eprintln!("omniput-inputd: failed to sync emergency pause state to daemon: {err}");
            pending_pause = Some(paused);
        }

        match proto_to_ruleset(&remap_resp.rules) {
            Ok(ruleset) => {
                let snapshot = IpcRulesSnapshot {
                    local_name: local_name.clone(),
                    ruleset,
                    paused: remap_resp.paused,
                };
                if update_tx.send(IpcUpdate::Rules(snapshot)).is_err() {
                    return;
                }
                wake();
            }
            Err(err) => {
                eprintln!("omniput-inputd: ignoring invalid initial remap rules: {err}");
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

        // Reset focus to local on IPC disconnect so local input never stays
        // stuck in remote passthrough mode.
        if update_tx.send(IpcUpdate::FocusLocal(true)).is_err() {
            return;
        }
        wake();
        eprintln!("omniput-inputd: daemon IPC disconnected; reconnecting");
    }
}

#[allow(clippy::too_many_arguments)]
fn run_connected_loop(
    writer: &IpcClientWriter,
    events: &IpcEventReceiver,
    local_name: &str,
    update_tx: &Sender<IpcUpdate>,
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
                        eprintln!("omniput-inputd: failed to notify daemon of pause state: {err}");
                        *pending_pause = Some(paused);
                        return false;
                    }
                }
                IpcCommand::OverlayEvent { id, event } => {
                    dispatch_overlay_event(&id, event);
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
                            if update_tx.send(IpcUpdate::Rules(snapshot)).is_err() {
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
                Some(ipc_event::Kind::FocusChanged(ev)) => {
                    let focus_is_local = is_focus_local(ev.focus.as_ref());
                    if update_tx
                        .send(IpcUpdate::FocusLocal(focus_is_local))
                        .is_err()
                    {
                        return true;
                    }
                    wake();
                }
                Some(ipc_event::Kind::ConfigReloaded(_)) => match writer.status() {
                    Ok(status) => {
                        let overlay_hotkeys = extract_overlay_hotkeys_from_status(&status);
                        if update_tx
                            .send(IpcUpdate::OverlayHotkeys(overlay_hotkeys))
                            .is_err()
                        {
                            return true;
                        }
                        let focus_is_local = is_focus_local(status.focus.as_ref());
                        if update_tx
                            .send(IpcUpdate::FocusLocal(focus_is_local))
                            .is_err()
                        {
                            return true;
                        }
                        wake();
                    }
                    Err(err) => {
                        eprintln!(
                            "omniput-inputd: failed to refresh status after ConfigReloaded: {err}"
                        );
                        return false;
                    }
                },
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
            IpcCommand::OverlayEvent { id, event } => dispatch_overlay_event(&id, event),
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
            Ok(IpcCommand::OverlayEvent { id, event }) => dispatch_overlay_event(&id, event),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return true,
        }
    }
}

/// Resolves the per-user Unix socket path used by `omniput-overlay` for
/// local control commands (matching `modules/overlay/src/wayland.rs`).
#[cfg(unix)]
fn overlay_toggle_socket_path() -> std::path::PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
        && !dir.is_empty()
    {
        return std::path::PathBuf::from(dir).join("omniput-overlay.sock");
    }
    #[cfg(target_os = "linux")]
    {
        let uid = rustix::process::getuid().as_raw();
        std::path::PathBuf::from(format!("/tmp/omniput-overlay-{uid}.sock"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::path::PathBuf::from("/tmp/omniput-overlay.sock")
    }
}

/// Connects to `omniput-overlay`'s local Unix control socket and writes
/// `"press <id>\n"` or `"release <id>\n"` (or bare `"press\n"` / `"release\n"`
/// when `id` is empty) with a short I/O timeout so this background thread never
/// stalls.
#[cfg(unix)]
fn dispatch_overlay_event(id: &str, event: OverlayHotkeyEvent) {
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    let verb = match event {
        OverlayHotkeyEvent::Press => "press",
        OverlayHotkeyEvent::Release => "release",
    };
    let payload = if id.is_empty() {
        format!("{verb}\n")
    } else {
        format!("{verb} {id}\n")
    };

    let path = overlay_toggle_socket_path();
    let res = (|| -> std::io::Result<()> {
        let mut stream = UnixStream::connect(&path)?;
        let _ = stream.set_read_timeout(Some(OVERLAY_TOGGLE_TIMEOUT));
        let _ = stream.set_write_timeout(Some(OVERLAY_TOGGLE_TIMEOUT));
        stream.write_all(payload.as_bytes())?;
        stream.flush()
    })();
    if let Err(err) = res {
        eprintln!(
            "omniput-inputd: failed to notify omniput-overlay at {}: {err}",
            path.display()
        );
    }
}

#[cfg(not(unix))]
fn dispatch_overlay_event(_id: &str, _event: OverlayHotkeyEvent) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_exponentially_and_caps_at_max() {
        let mut b = INITIAL_BACKOFF;
        assert_eq!(b, Duration::from_millis(250));
        b = next_backoff(b);
        assert_eq!(b, Duration::from_millis(500));
        b = next_backoff(b);
        assert_eq!(b, Duration::from_secs(1));
        b = next_backoff(b);
        assert_eq!(b, Duration::from_secs(2));
        b = next_backoff(b);
        assert_eq!(b, Duration::from_secs(4));
        b = next_backoff(b);
        assert_eq!(b, Duration::from_secs(8));
        b = next_backoff(b);
        assert_eq!(b, Duration::from_secs(15));
        b = next_backoff(b);
        assert_eq!(b, Duration::from_secs(15));
    }

    #[test]
    fn deduplicates_identical_consecutive_errors_and_resets_after_clear() {
        let mut last = None;
        assert!(should_log_error(&mut last, "err A"));
        assert!(!should_log_error(&mut last, "err A"));
        assert!(should_log_error(&mut last, "err B"));
        assert!(!should_log_error(&mut last, "err B"));
        // Resetting after a successful connection allows logging again.
        last = None;
        assert!(should_log_error(&mut last, "err B"));
    }

    #[test]
    fn formats_outdated_daemon_error_clearly() {
        let msg = format_get_remap_rules_error(&"empty IPC request");
        assert!(msg.contains("older than omniput-inputd"));
        assert!(msg.contains("empty IPC request"));

        let generic = format_get_remap_rules_error(&"broken pipe");
        assert!(!generic.contains("older than omniput-inputd"));
        assert!(generic.contains("broken pipe"));
    }
}
