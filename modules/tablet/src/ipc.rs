//! `omniput-ipc` and `omniput-module-sdk` integration for `omniput-tablet`.

use std::sync::mpsc::Sender;
#[cfg(target_os = "linux")]
use std::time::Duration;

use omniput_ipc::{IpcClient, IpcEndpoint, default_ipc_endpoint};
use omniput_module_sdk::{ModuleClient, ModuleEvent, ModuleOptions};
#[cfg(target_os = "linux")]
use omniput_module_sdk::control::{UnixControlServer, runtime_socket_path, send_unix_command};
use omniput_proto::KeyCode;

use crate::config::{
    ResolvedTabletConfig, TABLET_MODULE_NAME, TABLET_PROTOCOL_VERSION, parse_and_validate_config,
};

#[cfg(target_os = "linux")]
const OVERLAY_CONTROL_TIMEOUT: Duration = Duration::from_millis(50);

/// Control command sent to `omniput-tablet` over its local Unix socket.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabletControlCommand {
    TogglePointerMode,
}

#[cfg(target_os = "linux")]
pub fn spawn_control_listener(
    tx: Sender<TabletControlCommand>,
    wake: impl Fn() + Send + Sync + 'static,
) {
    let sock_path = runtime_socket_path("omniput-tablet.sock");
    let server = match UnixControlServer::bind(sock_path, "omniput-tablet") {
        Ok(s) => s,
        Err(err) => {
            eprintln!("omniput-tablet: failed to bind control socket: {err}");
            return;
        }
    };
    std::thread::Builder::new()
        .name("tablet-control".into())
        .spawn(move || {
            loop {
                let fd = server.as_fd();
                let mut fds = [rustix::event::PollFd::new(&fd, rustix::event::PollFlags::IN)];
                let _ = rustix::event::poll(&mut fds, None);
                for line in server.try_accept_lines() {
                    if line.eq_ignore_ascii_case("toggle_pointer_mode") {
                        let _ = tx.send(TabletControlCommand::TogglePointerMode);
                        wake();
                    }
                }
            }
        })
        .expect("failed to spawn tablet control listener");
}

/// Spawns a background `omniput-module-sdk` worker that registers `"tablet"`
/// with `omniput-daemon` and forwards validated configs over `tx`.
pub fn spawn_module_worker(
    override_ep: Option<IpcEndpoint>,
    tx: Sender<ResolvedTabletConfig>,
    wake: impl Fn() + Send + Sync + 'static,
) {
    std::thread::Builder::new()
        .name("tablet-module".into())
        .spawn(move || {
            let mut options = ModuleOptions::new(TABLET_MODULE_NAME, TABLET_PROTOCOL_VERSION)
                .with_validator(|sec| parse_and_validate_config(sec).err().unwrap_or_default());
            if let Some(ep) = override_ep {
                options = options.with_endpoint(ep);
            }
            let client = match ModuleClient::connect(options) {
                Ok(c) => c,
                Err(err) => {
                    eprintln!("omniput-tablet: module-sdk connect failed: {err}");
                    return;
                }
            };
            while let Ok(ev) = client.recv_event() {
                if let ModuleEvent::ConfigUpdated(config) = ev
                    && let Ok(resolved) = parse_and_validate_config(&config)
                {
                    let _ = tx.send(resolved);
                    wake();
                }
            }
        })
        .expect("failed to spawn tablet module worker");
}

/// Sends a control command (`toggle` / `press` / `release`) to `omniput-overlay`.
#[cfg(target_os = "linux")]
pub fn send_overlay_command(verb: &str, overlay_id: &str) {
    let sock_path = runtime_socket_path("omniput-overlay.sock");
    let cmd = format!("{verb} {overlay_id}");
    let _ = send_unix_command(&sock_path, &cmd, OVERLAY_CONTROL_TIMEOUT);
}

/// Sends a key chord via `omniput-daemon`'s `InjectKeyChord` IPC.
/// Returns `true` if the daemon accepted the chord.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn try_inject_key_chord(override_ep: Option<&IpcEndpoint>, keys: &[KeyCode]) -> bool {
    let names: Vec<String> = keys
        .iter()
        .filter_map(|k| k.name().map(str::to_string))
        .collect();
    if names.len() != keys.len() || names.is_empty() {
        return false;
    }
    let client = match override_ep {
        Some(ep) => IpcClient::connect(ep).ok(),
        None => default_ipc_endpoint()
            .ok()
            .and_then(|ep| IpcClient::connect(&ep).ok()),
    };
    let Some(mut client) = client else {
        return false;
    };
    client.inject_key_chord(names).is_ok()
}
