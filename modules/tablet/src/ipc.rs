//! `omniput-ipc` and `omniput-module-sdk` integration for `omniput-tablet`.

use std::sync::mpsc::Sender;
use std::sync::{Arc, OnceLock};
#[cfg(target_os = "linux")]
use std::time::Duration;

use omniput_ipc::{IpcClient, IpcEndpoint, default_ipc_endpoint};
#[cfg(target_os = "linux")]
use omniput_module_sdk::control::{UnixControlServer, runtime_socket_path, send_unix_command};
use omniput_module_sdk::{ModuleClient, ModuleEvent, ModuleHandle, ModuleOptions};
#[cfg(target_os = "linux")]
use omniput_module_sdk::{ModuleNoticeSeverity, ScreenOutputInfo};
use omniput_proto::KeyCode;

#[cfg(target_os = "linux")]
use crate::config::TabletCommand;
use crate::config::{
    ResolvedTabletConfig, TABLET_MODULE_NAME, TABLET_PROTOCOL_VERSION, parse_and_validate_config,
};
#[cfg(target_os = "linux")]
use crate::mapping::{Display, Rect};

#[cfg(target_os = "linux")]
const CONTROL_TIMEOUT: Duration = Duration::from_millis(50);

#[cfg(target_os = "linux")]
const TABLET_SOCKET: &str = "omniput-tablet.sock";

/// Everything that reaches the device loop from other threads.
#[derive(Debug, Clone, PartialEq)]
pub enum TabletInput {
    Config(ResolvedTabletConfig),
    #[cfg(target_os = "linux")]
    Displays {
        pc_name: String,
        displays: Vec<Display>,
    },
    #[cfg(target_os = "linux")]
    FocusedDisplay(String),
    #[cfg(target_os = "linux")]
    Command(TabletCommand),
}

/// Reports problems to the user through the daemon, once it is connected.
#[derive(Clone, Default)]
pub struct Notifier(Arc<OnceLock<ModuleHandle>>);

impl Notifier {
    #[cfg(target_os = "linux")]
    pub fn warn(&self, message: &str) {
        eprintln!("omniput-tablet: {message}");
        if let Some(handle) = self.0.get() {
            let _ =
                handle.emit_notice("display_target", ModuleNoticeSeverity::Warning, "", message);
        }
    }
}

/// Sends a command to the running `omniput-tablet`.
#[cfg(target_os = "linux")]
pub fn send_tablet_command(command: &str) -> std::io::Result<()> {
    send_unix_command(
        &runtime_socket_path(TABLET_SOCKET),
        command,
        CONTROL_TIMEOUT,
    )
}

#[cfg(target_os = "linux")]
pub fn spawn_control_listener(tx: Sender<TabletInput>, wake: impl Fn() + Send + Sync + 'static) {
    let sock_path = runtime_socket_path(TABLET_SOCKET);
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
                let mut fds = [rustix::event::PollFd::new(
                    &fd,
                    rustix::event::PollFlags::IN,
                )];
                let _ = rustix::event::poll(&mut fds, None);
                for line in server.try_accept_lines() {
                    match TabletCommand::parse(&line) {
                        Ok(command) => {
                            let _ = tx.send(TabletInput::Command(command));
                            wake();
                        }
                        Err(err) => eprintln!("omniput-tablet: {err}"),
                    }
                }
            }
        })
        .expect("failed to spawn tablet control listener");
}

/// Spawns a background `omniput-module-sdk` worker that registers `"tablet"`
/// with `omniput-daemon` and forwards validated configs and the displays of
/// this PC over `tx`.
pub fn spawn_module_worker(
    override_ep: Option<IpcEndpoint>,
    tx: Sender<TabletInput>,
    notifier: Notifier,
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
            let _ = notifier.0.set(client.handle());
            while let Ok(ev) = client.recv_event() {
                let input = match ev {
                    ModuleEvent::ConfigUpdated(config) => {
                        let Ok(resolved) = parse_and_validate_config(&config) else {
                            continue;
                        };
                        TabletInput::Config(resolved)
                    }
                    #[cfg(target_os = "linux")]
                    ModuleEvent::OutputsChanged(pc) if pc.is_local => TabletInput::Displays {
                        pc_name: pc.pc_name,
                        displays: pc.outputs.into_iter().map(display_from_output).collect(),
                    },
                    _ => continue,
                };
                let _ = tx.send(input);
                wake();
            }
        })
        .expect("failed to spawn tablet module worker");
}

#[cfg(target_os = "linux")]
fn display_from_output(output: ScreenOutputInfo) -> Display {
    Display {
        name: output.name,
        rect: Rect {
            x: f64::from(output.x),
            y: f64::from(output.y),
            w: f64::from(output.width),
            h: f64::from(output.height),
        },
    }
}

/// Sends a control command (`toggle` / `press` / `release`) to `omniput-overlay`.
#[cfg(target_os = "linux")]
pub fn send_overlay_command(verb: &str, overlay_id: &str) {
    let sock_path = runtime_socket_path("omniput-overlay.sock");
    let cmd = format!("{verb} {overlay_id}");
    let _ = send_unix_command(&sock_path, &cmd, CONTROL_TIMEOUT);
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
