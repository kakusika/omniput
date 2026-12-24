//! Background IPC client worker with automatic reconnect and event streaming.

use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use omniput_ipc::{IpcClient, IpcClientWriter, IpcError, default_ipc_endpoint};
use omniput_proto::ipc_wire::ipc::set_layout_request::Place;
use omniput_proto::ipc_wire::ipc::{IpcEvent, LayoutPoint};

use crate::layout::Move;
use crate::state::{GuiCommand, GuiNotification, GuiState};
use crate::{gui_info, gui_warn};

const INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const PERIODIC_REFRESH: Duration = Duration::from_secs(3);
const PEER_DISCONNECT_DEBOUNCE: Duration = Duration::from_secs(2);
const PAIRING_ACCEPT_SECS: u32 = 120;

pub trait IpcObserver: Send + 'static {
    fn on_state_changed(&mut self, state: &GuiState);
    fn on_notification(&mut self, notification: GuiNotification);
}

pub fn spawn_ipc_worker<O: IpcObserver>(
    cmd_rx: Receiver<GuiCommand>,
    mut observer: O,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("omniput-gui-ipc".into())
        .spawn(move || {
            let mut state = GuiState::default();
            observer.on_state_changed(&state);
            let mut backoff = INITIAL_BACKOFF;

            loop {
                if drain_offline_commands(&cmd_rx) {
                    return;
                }

                let endpoint = match default_ipc_endpoint() {
                    Ok(ep) => ep,
                    Err(err) => {
                        gui_warn!("IPC endpoint unavailable ({err}); retrying in {backoff:?}");
                        if sleep_with_commands(&cmd_rx, backoff) {
                            return;
                        }
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                        continue;
                    }
                };
                let sub = match IpcClient::connect(&endpoint).and_then(|c| c.subscribe()) {
                    Ok(sub) => {
                        backoff = INITIAL_BACKOFF;
                        gui_info!(
                            "connected to daemon IPC at {}",
                            endpoint.as_path().display()
                        );
                        sub
                    }
                    Err(err) => {
                        gui_warn!("IPC connect failed ({err}); retrying in {backoff:?}");
                        if sleep_with_commands(&cmd_rx, backoff) {
                            return;
                        }
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                        continue;
                    }
                };

                let (writer, events) = sub.split();
                if refresh_full_state(&writer, &mut state) {
                    observer.on_state_changed(&state);
                } else {
                    state.mark_disconnected();
                    observer.on_state_changed(&state);
                    continue;
                }

                let should_quit =
                    run_connected_loop(&writer, &events, &cmd_rx, &mut state, &mut observer);
                if should_quit {
                    return;
                }

                state.mark_disconnected();
                observer.on_state_changed(&state);
            }
        })
        .expect("failed to spawn IPC worker thread")
}

/// Re-reads the daemon's full state; returns whether anything changed, so a
/// periodic refresh that finds nothing new leaves the UI alone.
fn refresh_full_state(writer: &IpcClientWriter, state: &mut GuiState) -> bool {
    match writer.status() {
        Ok(status) => {
            let before = state.clone();
            state.apply_status(status);
            if let Ok(peers) = writer.list_peers() {
                state.apply_peers(peers);
            }
            if let Ok(remap) = writer.get_remap_rules() {
                state.apply_remap_rules(remap);
            }
            *state != before
        }
        Err(err) => {
            gui_warn!("IPC status failed: {err}");
            false
        }
    }
}

fn run_connected_loop<O: IpcObserver>(
    writer: &IpcClientWriter,
    events: &omniput_ipc::IpcEventReceiver,
    cmd_rx: &Receiver<GuiCommand>,
    state: &mut GuiState,
    observer: &mut O,
) -> bool {
    let mut last_refresh = Instant::now();
    let mut last_overlay_state_stamp = crate::hud_control::current_overlay_state_stamp();
    let mut last_ref_state_stamp = crate::ref_control::current_ref_state_stamp();

    loop {
        while let Ok(cmd) = cmd_rx.try_recv() {
            if matches!(cmd, GuiCommand::Quit) {
                return true;
            }
            handle_command(writer, cmd, state, observer);
        }

        match events.recv_timeout(POLL_INTERVAL) {
            Ok(Some(ev)) => {
                let was_stopping = matches!(
                    ev.kind,
                    Some(omniput_proto::ipc_wire::ipc::ipc_event::Kind::DaemonStopping(_))
                );
                apply_and_refresh(writer, &ev, state, observer);
                if was_stopping {
                    gui_info!("daemon stopping; will reconnect");
                    return false;
                }
            }
            Ok(None) => {
                let flushed =
                    state.flush_pending_disconnects(Instant::now(), PEER_DISCONNECT_DEBOUNCE);
                if !flushed.is_empty() {
                    observer.on_state_changed(state);
                    for note in flushed {
                        observer.on_notification(note);
                    }
                }
                let current_stamp = crate::hud_control::current_overlay_state_stamp();
                if current_stamp != last_overlay_state_stamp {
                    last_overlay_state_stamp = current_stamp;
                    if state.refresh_pinned_huds_from_state() {
                        observer.on_state_changed(state);
                    }
                }
                let current_ref_stamp = crate::ref_control::current_ref_state_stamp();
                if current_ref_stamp != last_ref_state_stamp {
                    last_ref_state_stamp = current_ref_stamp;
                    if state.refresh_ref_board_from_state() {
                        observer.on_state_changed(state);
                    }
                }
                if last_refresh.elapsed() >= PERIODIC_REFRESH {
                    last_refresh = Instant::now();
                    if refresh_full_state(writer, state) {
                        observer.on_state_changed(state);
                    }
                }
            }
            Err(err) => {
                gui_warn!("IPC event stream disconnected: {err}");
                return false;
            }
        }
    }
}

fn apply_and_refresh<O: IpcObserver>(
    writer: &IpcClientWriter,
    ev: &IpcEvent,
    state: &mut GuiState,
    observer: &mut O,
) {
    let maybe_note = state.apply_event(ev);
    let needs_full_refresh = matches!(
        ev.kind,
        Some(
            omniput_proto::ipc_wire::ipc::ipc_event::Kind::PeerChanged(_)
                | omniput_proto::ipc_wire::ipc::ipc_event::Kind::PairingSucceeded(_)
                | omniput_proto::ipc_wire::ipc::ipc_event::Kind::GroupMemberJoined(_)
                | omniput_proto::ipc_wire::ipc::ipc_event::Kind::GroupMemberRemoved(_)
                | omniput_proto::ipc_wire::ipc::ipc_event::Kind::ModulePresenceChanged(_)
                | omniput_proto::ipc_wire::ipc::ipc_event::Kind::ConfigReloaded(_)
        )
    );
    if needs_full_refresh {
        let _ = refresh_full_state(writer, state);
    }
    observer.on_state_changed(state);
    if let Some(note) = maybe_note {
        observer.on_notification(note);
    }
}

fn handle_command<O: IpcObserver>(
    writer: &IpcClientWriter,
    cmd: GuiCommand,
    state: &mut GuiState,
    observer: &mut O,
) {
    let res: Result<(), IpcError> = match cmd {
        GuiCommand::ReturnHome => writer.go_home(),
        GuiCommand::GoPeer(target) => writer.go_peer(target),
        GuiCommand::AcceptPairing => writer.accept_pairing(PAIRING_ACCEPT_SECS).map(|_| ()),
        GuiCommand::StartPairing(target) => writer.start_pairing(target).map(|_| ()),
        GuiCommand::RespondPairing { pairing_id, accept } => {
            writer.respond_pairing(pairing_id, accept)
        }
        GuiCommand::RemovePeer(target) => writer.remove_peer(target),
        GuiCommand::MovePc(Move { fingerprint, x, y }) => {
            match writer.set_layout(fingerprint, Place::At(LayoutPoint { x, y })) {
                Ok(resp) => state.layout = resp.layout,
                Err(err) => {
                    gui_warn!("set_layout failed: {err}");
                    state.push_notice(format!("Cannot move the PC: {err}"));
                }
            }
            // Also on failure: puts the PC back where the daemon has it.
            observer.on_state_changed(state);
            return;
        }
        GuiCommand::SetModuleConfig {
            module_name,
            raw_cotomet,
        } => writer
            .set_module_config(module_name, raw_cotomet)
            .map(|_| ()),
        GuiCommand::SetRemapRules(rules) => {
            match writer.set_remap_rules(rules) {
                Ok(resp) => {
                    state.apply_set_remap_rules(resp);
                }
                Err(err) => {
                    gui_warn!("set_remap_rules failed: {err}");
                    state.remap.error_text = err.to_string();
                    state.remap.status_text.clear();
                }
            }
            observer.on_state_changed(state);
            return;
        }
        GuiCommand::SetRemapPaused(paused) => {
            match writer.set_remap_paused(paused) {
                Ok(resp) => {
                    state.apply_set_remap_paused(resp);
                }
                Err(err) => {
                    gui_warn!("set_remap_paused failed: {err}");
                    state.remap.error_text = err.to_string();
                    state.remap.status_text.clear();
                }
            }
            observer.on_state_changed(state);
            return;
        }
        GuiCommand::Refresh => {
            if refresh_full_state(writer, state) {
                observer.on_state_changed(state);
            }
            return;
        }
        GuiCommand::TogglePinnedHud(id) => {
            match crate::hud_control::toggle_pinned_hud(&id) {
                Ok(()) => {
                    if state.optimistic_toggle_pinned_hud(&id) {
                        observer.on_state_changed(state);
                    }
                }
                Err(err) => {
                    gui_warn!("toggle pinned HUD '{id}' failed: {err}");
                    let msg = format!("Failed to toggle HUD: {err}");
                    state.push_notice(msg.clone());
                    observer.on_state_changed(state);
                    observer.on_notification(GuiNotification {
                        title: "omniput: HUD Action Failed".to_string(),
                        body: msg,
                        urgent: false,
                    });
                }
            }
            return;
        }
        GuiCommand::SetAllPinnedHudsVisible(visible) => {
            match crate::hud_control::set_all_pinned_huds_visible(visible) {
                Ok(()) => {
                    if state.optimistic_set_all_pinned_huds_visible(visible) {
                        observer.on_state_changed(state);
                    }
                }
                Err(err) => {
                    gui_warn!("set all pinned HUDs visible={visible} failed: {err}");
                    let msg = format!("Failed to update HUDs: {err}");
                    state.push_notice(msg.clone());
                    observer.on_state_changed(state);
                    observer.on_notification(GuiNotification {
                        title: "omniput: HUD Action Failed".to_string(),
                        body: msg,
                        urgent: false,
                    });
                }
            }
            return;
        }
        GuiCommand::RefBoard(action) => {
            match crate::ref_control::dispatch_ref_action(action) {
                Ok(()) => {
                    if state.refresh_ref_board_from_state() {
                        observer.on_state_changed(state);
                    }
                }
                Err(err) => {
                    gui_warn!("Ref Board action {action:?} failed: {err}");
                    let msg = format!("Ref Board action failed: {err}");
                    state.push_notice(msg.clone());
                    observer.on_state_changed(state);
                    observer.on_notification(GuiNotification {
                        title: "omniput: Ref Board Failed".to_string(),
                        body: msg,
                        urgent: false,
                    });
                }
            }
            return;
        }
        GuiCommand::Drop(action) => {
            if let Err(err) = crate::drop_control::dispatch_drop_action(action) {
                gui_warn!("Drop action {action:?} failed: {err}");
                let msg = format!("Drop action failed: {err}");
                state.push_notice(msg.clone());
                observer.on_state_changed(state);
                observer.on_notification(GuiNotification {
                    title: "omniput: Drop Failed".to_string(),
                    body: msg,
                    urgent: false,
                });
            }
            return;
        }
        GuiCommand::StartDaemon
        | GuiCommand::StopDaemon
        | GuiCommand::ShowWindow
        | GuiCommand::OpenOverlaySettings(_)
        | GuiCommand::Quit => return,
    };

    if let Err(err) = res {
        gui_warn!("IPC command failed: {err}");
        state.push_notice(err.to_string());
        observer.on_state_changed(state);
        observer.on_notification(GuiNotification {
            title: "omniput: Action Failed".to_string(),
            body: err.to_string(),
            urgent: false,
        });
    } else if refresh_full_state(writer, state) {
        observer.on_state_changed(state);
    }
}

fn drain_offline_commands(cmd_rx: &Receiver<GuiCommand>) -> bool {
    while let Ok(cmd) = cmd_rx.try_recv() {
        match cmd {
            GuiCommand::Quit => return true,
            GuiCommand::RefBoard(action) => {
                if let Err(err) = crate::ref_control::dispatch_ref_action(action) {
                    gui_warn!("Ref Board action {action:?} failed while offline: {err}");
                }
            }
            _ => {}
        }
    }
    false
}

fn sleep_with_commands(cmd_rx: &Receiver<GuiCommand>, duration: Duration) -> bool {
    match cmd_rx.recv_timeout(duration) {
        Ok(GuiCommand::Quit) | Err(mpsc::RecvTimeoutError::Disconnected) => true,
        Ok(GuiCommand::RefBoard(action)) => {
            if let Err(err) = crate::ref_control::dispatch_ref_action(action) {
                gui_warn!("Ref Board action {action:?} failed while offline: {err}");
            }
            false
        }
        Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => false,
    }
}

pub type CommandSender = Sender<GuiCommand>;
