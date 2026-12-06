//! `omniput-ipc` and `omniput-module-sdk` helpers for `omniput-overlay`.
//!
//! Registers `"overlay"` as a daemon-managed module so `overlay:` config in
//! `config.ctmt` is validated and hot-reloaded, while also querying `status`
//! and dispatching `go_home`, `go_peer`, `set_remap_paused`, and
//! `inject_key_chord` on overlay item activation.

use omniput_ipc::{IpcClient, IpcEndpoint, default_ipc_endpoint};
use omniput_module_sdk::{ModuleClient, ModuleEvent, ModuleOptions};
use omniput_proto::ipc_wire::ipc::FocusKind;

use crate::config::{
    HotkeySpec, OVERLAY_MODULE_NAME, OVERLAY_PROTOCOL_VERSION, OverlayAction, OverlayConfig,
    parse_and_validate_config, parse_overlay_action,
};
use crate::grid::{OverlayItem, OverlaySection};
use crate::radial::MenuItem;

/// Maximum number of items flattened into a circular radial wheel.
const MAX_RADIAL_ITEMS: usize = 8;

fn connect_ipc(override_ep: Option<&IpcEndpoint>) -> Option<IpcClient> {
    if let Some(ep) = override_ep {
        return IpcClient::connect(ep).ok();
    }
    let ep = default_ipc_endpoint().ok()?;
    IpcClient::connect(&ep).ok()
}

/// Spawns a background `omniput-module-sdk` worker that registers `"overlay"`,
/// validates the `overlay:` config section, and invokes `on_config` on initial
/// connection and subsequent hot-reloads.
pub fn spawn_module_worker<F>(override_ep: Option<IpcEndpoint>, on_config: F)
where
    F: Fn(OverlayConfig, HotkeySpec) + Send + Sync + 'static,
{
    std::thread::Builder::new()
        .name("overlay-module".into())
        .spawn(move || {
            let mut options = ModuleOptions::new(OVERLAY_MODULE_NAME, OVERLAY_PROTOCOL_VERSION)
                .with_validator(|sec| parse_and_validate_config(sec).err().unwrap_or_default());
            if let Some(ep) = override_ep {
                options = options.with_endpoint(ep);
            }
            let client = match ModuleClient::connect(options) {
                Ok(c) => c,
                Err(err) => {
                    eprintln!("omniput-overlay: module-sdk connect failed: {err}");
                    return;
                }
            };
            while let Ok(ev) = client.recv_event() {
                if let ModuleEvent::ConfigUpdated(config) = ev
                    && let Ok((cfg, spec)) = parse_and_validate_config(&config)
                {
                    on_config(cfg, spec);
                }
            }
        })
        .expect("failed to spawn overlay module worker");
}

/// Queries `omniput-daemon` for live PCs, focus, and remap state, then combines
/// them with custom `cfg.sections` into structured [`OverlaySection`]s.
///
/// Falls back to standalone demo sections when `omniput-daemon` is unreachable.
pub fn load_overlay_sections(
    override_ep: Option<&IpcEndpoint>,
    cfg: &OverlayConfig,
) -> Vec<OverlaySection> {
    let mut sections = Vec::new();

    if let Some(mut client) = connect_ipc(override_ep)
        && let Ok(status) = client.status()
    {
        let local_focused = status.focus.as_ref().is_none_or(|f| {
            f.kind == FocusKind::Local as i32 || f.kind == FocusKind::Unspecified as i32
        });
        let focused_peer = status
            .focus
            .as_ref()
            .filter(|f| f.kind == FocusKind::Remote as i32)
            .map(|f| f.peer_name.as_str());

        let mut pc_items = vec![OverlayItem {
            label: if status.local_name.is_empty() {
                "Home".to_string()
            } else {
                status.local_name
            },
            subtitle: if local_focused { "Focused" } else { "Local" }.to_string(),
            active: local_focused,
            action: OverlayAction::ReturnHome,
        }];

        for peer in status.peers {
            let is_focused = focused_peer == Some(peer.name.as_str());
            let subtitle = if is_focused {
                "Focused"
            } else if peer.connected {
                "Online"
            } else {
                "Offline"
            };
            pc_items.push(OverlayItem {
                label: peer.name.clone(),
                subtitle: subtitle.to_string(),
                active: is_focused,
                action: OverlayAction::GoToPeer(peer.name),
            });
        }

        sections.push(OverlaySection {
            title: "PCs".to_string(),
            items: pc_items,
        });

        sections.push(OverlaySection {
            title: "Controls".to_string(),
            items: vec![OverlayItem {
                label: "Remap".to_string(),
                subtitle: if status.remap_paused {
                    "Paused"
                } else {
                    "Active"
                }
                .to_string(),
                active: status.remap_paused,
                action: OverlayAction::ToggleRemapPaused,
            }],
        });
    } else {
        // Standalone fallback sections when daemon is unavailable.
        sections.push(OverlaySection {
            title: "PCs".to_string(),
            items: vec![
                OverlayItem {
                    label: "Home".into(),
                    subtitle: "Local".into(),
                    active: true,
                    action: OverlayAction::Demo("home".into()),
                },
                OverlayItem {
                    label: "Desktop".into(),
                    subtitle: "Demo".into(),
                    active: false,
                    action: OverlayAction::Demo("desktop".into()),
                },
                OverlayItem {
                    label: "Laptop".into(),
                    subtitle: "Demo".into(),
                    active: false,
                    action: OverlayAction::Demo("laptop".into()),
                },
                OverlayItem {
                    label: "Work".into(),
                    subtitle: "Demo".into(),
                    active: false,
                    action: OverlayAction::Demo("work".into()),
                },
            ],
        });
        sections.push(OverlaySection {
            title: "Controls".to_string(),
            items: vec![OverlayItem {
                label: "Remap".into(),
                subtitle: "Active".into(),
                active: false,
                action: OverlayAction::Demo("toggle_remap".into()),
            }],
        });
    }

    for custom_sec in &cfg.sections {
        let mut items = Vec::with_capacity(custom_sec.items.len());
        for item in &custom_sec.items {
            if let Ok(action) = parse_overlay_action(&item.action) {
                items.push(OverlayItem {
                    label: item.label.clone(),
                    subtitle: item.subtitle.clone().unwrap_or_default(),
                    active: false,
                    action,
                });
            }
        }
        if !items.is_empty() {
            sections.push(OverlaySection {
                title: custom_sec.title.clone(),
                items,
            });
        }
    }

    sections
}

/// Builds flat radial menu items from `"PCs"` plus custom user sections
/// (capped at [`MAX_RADIAL_ITEMS`] so the radial wheel remains readable).
pub fn load_menu_items(override_ep: Option<&IpcEndpoint>, cfg: &OverlayConfig) -> Vec<MenuItem> {
    let sections = load_overlay_sections(override_ep, cfg);
    let mut items = Vec::new();
    for sec in sections {
        if sec.title == "Controls" {
            continue;
        }
        for item in sec.items {
            if items.len() >= MAX_RADIAL_ITEMS {
                break;
            }
            items.push(MenuItem {
                label: item.label,
                subtitle: item.subtitle,
                action: item.action,
            });
        }
        if items.len() >= MAX_RADIAL_ITEMS {
            break;
        }
    }
    items
}

fn run_action_blocking(override_ep: Option<&IpcEndpoint>, action: OverlayAction) {
    match action {
        OverlayAction::ReturnHome => {
            if let Some(mut client) = connect_ipc(override_ep)
                && let Err(err) = client.go_home()
            {
                eprintln!("omniput-overlay: go_home failed: {err}");
            }
        }
        OverlayAction::GoToPeer(peer) => {
            if let Some(mut client) = connect_ipc(override_ep)
                && let Err(err) = client.go_peer(peer)
            {
                eprintln!("omniput-overlay: go_peer failed: {err}");
            }
        }
        OverlayAction::ToggleRemapPaused => {
            if let Some(mut client) = connect_ipc(override_ep) {
                match client.status() {
                    Ok(status) => {
                        if let Err(err) = client.set_remap_paused(!status.remap_paused) {
                            eprintln!("omniput-overlay: set_remap_paused failed: {err}");
                        }
                    }
                    Err(err) => {
                        eprintln!("omniput-overlay: status failed before toggle_remap: {err}");
                    }
                }
            }
        }
        OverlayAction::SendKeys(keys) => {
            // Safety: never log key names or chords.
            if let Some(mut client) = connect_ipc(override_ep)
                && let Err(err) = client.inject_key_chord(keys)
            {
                eprintln!("omniput-overlay: inject_key_chord failed: {err}");
            }
        }
        OverlayAction::Demo(name) => {
            eprintln!("omniput-overlay: confirmed demo item '{name}'");
        }
    }
}

/// Executes the confirmed [`OverlayAction`] asynchronously via `omniput-ipc`
/// and invokes `on_done` on completion so live overlays can refresh state.
pub fn execute_action_with_callback<F>(
    override_ep: Option<IpcEndpoint>,
    action: OverlayAction,
    on_done: F,
) where
    F: FnOnce() + Send + 'static,
{
    std::thread::spawn(move || {
        run_action_blocking(override_ep.as_ref(), action);
        on_done();
    });
}
