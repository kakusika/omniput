//! Linux StatusNotifierItem system tray backed by `ksni`.

use std::sync::{Arc, Mutex};

use ksni::blocking::TrayMethods;
use ksni::{MenuItem, ToolTip, Tray};

use crate::gui_warn;
use crate::ipc::CommandSender;
use crate::state::{FocusTarget, GuiCommand, GuiState};

#[derive(Clone)]
pub struct LinuxTrayHandle {
    state: Arc<Mutex<GuiState>>,
    handle: Option<ksni::blocking::Handle<OmniputTray>>,
}

struct OmniputTray {
    state: Arc<Mutex<GuiState>>,
    cmd_tx: CommandSender,
    on_action: Arc<dyn Fn() + Send + Sync>,
}

impl OmniputTray {
    fn send(&self, cmd: GuiCommand) {
        let _ = self.cmd_tx.send(cmd);
        (self.on_action)();
    }
}

impl Tray for OmniputTray {
    fn id(&self) -> String {
        "omniput".to_string()
    }

    fn title(&self) -> String {
        "omniput".to_string()
    }

    fn icon_name(&self) -> String {
        "input-keyboard".to_string()
    }

    fn tool_tip(&self) -> ToolTip {
        let description = self
            .state
            .lock()
            .map(|s| s.tray_tooltip())
            .unwrap_or_else(|_| "omniput".to_string());
        ToolTip {
            title: "omniput".to_string(),
            description,
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.send(GuiCommand::ShowWindow);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        use ksni::menu::{StandardItem, SubMenu};

        let snapshot = self
            .state
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();

        let status_label = snapshot.summary_text();
        let is_remote = matches!(snapshot.focus, FocusTarget::Remote { .. });

        let mut peer_items: Vec<MenuItem<Self>> = snapshot
            .peers
            .iter()
            .filter(|p| p.trusted && p.connected)
            .map(|p| {
                let target = p.fingerprint.clone();
                let label = match p.rtt_ms {
                    Some(rtt) => format!("{} ({} ms)", p.name, rtt),
                    None => p.name.clone(),
                };
                MenuItem::Standard(StandardItem {
                    label,
                    activate: Box::new(move |tray: &mut Self| {
                        tray.send(GuiCommand::GoPeer(target.clone()));
                    }),
                    ..Default::default()
                })
            })
            .collect();

        if peer_items.is_empty() {
            peer_items.push(MenuItem::Standard(StandardItem {
                label: "(No online peers)".to_string(),
                enabled: false,
                ..Default::default()
            }));
        }

        let accept_label = if snapshot.pairing_window_open {
            format!("Accepting Pairing ({}s)", snapshot.pairing_window_remaining_secs)
        } else {
            "Accept Pairing (2m)".to_string()
        };

        vec![
            MenuItem::Standard(StandardItem {
                label: status_label,
                enabled: false,
                ..Default::default()
            }),
            MenuItem::Separator,
            MenuItem::Standard(StandardItem {
                label: "Return Home".to_string(),
                enabled: snapshot.connected && is_remote,
                activate: Box::new(|tray: &mut Self| {
                    tray.send(GuiCommand::ReturnHome);
                }),
                ..Default::default()
            }),
            MenuItem::SubMenu(SubMenu {
                label: "Go to".to_string(),
                enabled: snapshot.connected,
                submenu: peer_items,
                ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: accept_label,
                enabled: snapshot.connected && !snapshot.pairing_window_open,
                activate: Box::new(|tray: &mut Self| {
                    tray.send(GuiCommand::AcceptPairing);
                }),
                ..Default::default()
            }),
            MenuItem::Separator,
            MenuItem::Standard(StandardItem {
                label: "Show Window".to_string(),
                activate: Box::new(|tray: &mut Self| {
                    tray.send(GuiCommand::ShowWindow);
                }),
                ..Default::default()
            }),
            MenuItem::Separator,
            MenuItem::Standard(StandardItem {
                label: "Start Daemon".to_string(),
                enabled: !snapshot.connected,
                activate: Box::new(|tray: &mut Self| {
                    tray.send(GuiCommand::StartDaemon);
                }),
                ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: "Stop Daemon".to_string(),
                enabled: snapshot.connected,
                activate: Box::new(|tray: &mut Self| {
                    tray.send(GuiCommand::StopDaemon);
                }),
                ..Default::default()
            }),
            MenuItem::Separator,
            MenuItem::Standard(StandardItem {
                label: "Quit".to_string(),
                activate: Box::new(|tray: &mut Self| {
                    tray.send(GuiCommand::Quit);
                }),
                ..Default::default()
            }),
        ]
    }
}

pub fn spawn(cmd_tx: CommandSender, on_action: Box<dyn Fn() + Send + Sync>) -> LinuxTrayHandle {
    let state = Arc::new(Mutex::new(GuiState::default()));
    let tray = OmniputTray {
        state: Arc::clone(&state),
        cmd_tx,
        on_action: Arc::from(on_action),
    };

    let handle = match tray.spawn() {
        Ok(handle) => Some(handle),
        Err(err) => {
            gui_warn!("failed to start Linux tray service: {err}");
            None
        }
    };

    LinuxTrayHandle { state, handle }
}

impl LinuxTrayHandle {
    pub fn update(&self, new_state: &GuiState) {
        if let Ok(mut guard) = self.state.lock() {
            *guard = new_state.clone();
        }
        if let Some(handle) = &self.handle {
            handle.update(|_| {});
        }
    }

    pub fn shutdown(&self) {
        if let Some(handle) = &self.handle {
            handle.shutdown();
        }
    }
}
