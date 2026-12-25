//! `omniput-ipc` and `omniput-module-sdk` integration for `omniput-tablet`.

use std::sync::mpsc::Sender;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use omniput_ipc::IpcEndpoint;
#[cfg(target_os = "linux")]
use omniput_ipc::{IpcClient, default_ipc_endpoint};
#[cfg(target_os = "linux")]
use omniput_module_sdk::control::{UnixControlServer, runtime_socket_path, send_unix_command};
use omniput_module_sdk::{
    ConnectionState, ModuleClient, ModuleError, ModuleEvent, ModuleHandle, ModuleOptions,
    ScreenOutputInfo,
};
#[cfg(target_os = "linux")]
use omniput_module_sdk::{LayoutPc, ModuleNoticeSeverity};
#[cfg(target_os = "linux")]
use omniput_proto::KeyCode;

#[cfg(target_os = "linux")]
use crate::config::TabletCommand;
use crate::config::{
    ResolvedTabletConfig, TABLET_MODULE_NAME, TABLET_PROTOCOL_VERSION, parse_and_validate_config,
};
#[cfg(target_os = "linux")]
use crate::mapping::PlacedDisplay;
use crate::mapping::{Display, Rect};
use crate::wire::Message;

/// How long a full queue is waited out before a message is given up. By then
/// the connection is as good as lost, and the other PC lifts the pen itself.
const GIVE_UP_AFTER: Duration = Duration::from_secs(1);
const RETRY_PAUSE: Duration = Duration::from_millis(2);

#[cfg(target_os = "linux")]
const CONTROL_TIMEOUT: Duration = Duration::from_millis(50);

#[cfg(target_os = "linux")]
const TABLET_SOCKET: &str = "omniput-tablet.sock";

/// Everything that reaches the device loop from other threads.
#[derive(Debug, Clone, PartialEq)]
pub enum TabletInput {
    Config(ResolvedTabletConfig),
    Displays {
        pc_name: String,
        displays: Vec<Display>,
    },
    #[cfg(target_os = "linux")]
    Layout(Vec<PlacedDisplay>),
    /// Whether another PC, given by fingerprint, exchanges pens with this one.
    Peer {
        pc: String,
        reachable: bool,
    },
    /// The connection to the daemon, and so to every PC, is lost.
    Disconnected,
    Message {
        from: String,
        message: Message,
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
    /// Sends `message` to `omniput-tablet` on another PC, waiting for room.
    pub fn send(&self, pc: &str, message: &Message) {
        let (Some(handle), Some(bytes)) = (self.0.get(), message.encode()) else {
            return;
        };
        let give_up = Instant::now() + GIVE_UP_AFTER;
        while let Err(ModuleError::QueueFull(_)) = handle.send_message(pc, &bytes) {
            if Instant::now() > give_up {
                return;
            }
            std::thread::sleep(RETRY_PAUSE);
        }
    }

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
/// with `omniput-daemon` and forwards validated configs, the displays of all
/// PCs and pens of other PCs over `tx`.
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
                    ModuleEvent::OutputsChanged(pc) if pc.is_local => TabletInput::Displays {
                        pc_name: pc.pc_name,
                        displays: pc.outputs.into_iter().map(display_from_output).collect(),
                    },
                    #[cfg(target_os = "linux")]
                    ModuleEvent::LayoutChanged(pcs) => {
                        TabletInput::Layout(pcs.into_iter().flat_map(placed_displays).collect())
                    }
                    ModuleEvent::PeerPresence { peer, .. } => TabletInput::Peer {
                        reachable: peer.connected
                            && peer.has_module(TABLET_MODULE_NAME) == Some(TABLET_PROTOCOL_VERSION),
                        pc: peer.fingerprint,
                    },
                    ModuleEvent::ConnectionState(ConnectionState::Disconnected { .. }) => {
                        TabletInput::Disconnected
                    }
                    ModuleEvent::MessageReceived {
                        peer_fingerprint,
                        payload,
                        ..
                    } => match Message::decode(&payload) {
                        Some(message) => TabletInput::Message {
                            from: peer_fingerprint,
                            message,
                        },
                        None => continue,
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
fn placed_displays(pc: LayoutPc) -> impl Iterator<Item = PlacedDisplay> {
    pc.displays.into_iter().map(move |d| PlacedDisplay {
        pc_name: pc.name.clone(),
        fingerprint: pc.fingerprint.clone(),
        is_local: pc.is_local,
        display: Display {
            name: d.name,
            rect: Rect {
                x: f64::from(d.x),
                y: f64::from(d.y),
                w: f64::from(d.width),
                h: f64::from(d.height),
            },
        },
    })
}

/// Starts the thread that moves keyboard and mouse to another PC, given by
/// fingerprint, or home. The device loop must not wait for that.
#[cfg(target_os = "linux")]
pub fn spawn_focus_mover(override_ep: Option<IpcEndpoint>) -> Sender<Option<String>> {
    let (tx, rx) = std::sync::mpsc::channel::<Option<String>>();
    std::thread::Builder::new()
        .name("tablet-focus-mover".into())
        .spawn(move || {
            while let Ok(target) = rx.recv() {
                let Some(mut client) = connect(override_ep.as_ref()) else {
                    continue;
                };
                let moved = match target {
                    Some(pc) => client.go_peer(pc),
                    None => client.go_home(),
                };
                if let Err(err) = moved {
                    eprintln!("omniput-tablet: cannot move the focus: {err}");
                }
            }
        })
        .expect("failed to spawn tablet focus mover");
    tx
}

#[cfg(target_os = "linux")]
fn connect(override_ep: Option<&IpcEndpoint>) -> Option<IpcClient> {
    match override_ep {
        Some(ep) => IpcClient::connect(ep).ok(),
        None => IpcClient::connect(&default_ipc_endpoint().ok()?).ok(),
    }
}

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
#[cfg(target_os = "linux")]
pub fn try_inject_key_chord(override_ep: Option<&IpcEndpoint>, keys: &[KeyCode]) -> bool {
    let names: Vec<String> = keys
        .iter()
        .filter_map(|k| k.name().map(str::to_string))
        .collect();
    if names.len() != keys.len() || names.is_empty() {
        return false;
    }
    let Some(mut client) = connect(override_ep) else {
        return false;
    };
    client.inject_key_chord(names).is_ok()
}
