//! `omniput-ipc` and `omniput-module-sdk` helpers for `omniput-overlay`.
//!
//! Registers `"overlay"` as a daemon-managed module so `overlay:` config in
//! `config.ctmt` is validated and hot-reloaded, while also querying `status`
//! and dispatching `go_home`, `go_peer`, `set_remap_paused`, and
//! `inject_key_chord` on overlay item activation.

use omniput_ipc::{IpcClient, IpcEndpoint, default_ipc_endpoint};
use omniput_module_sdk::{ModuleClient, ModuleEvent, ModuleOptions};
use omniput_proto::ipc_wire::ipc::{FocusKind, PeerStatus, StatusResponse};

use crate::config::{
    DEFAULT_POPUP_ID, HotkeySpec, OVERLAY_MODULE_NAME, OVERLAY_PROTOCOL_VERSION, OverlayAction,
    OverlayConfig, OverlayEntryConfig, parse_and_validate_config, parse_overlay_action,
    resolve_item_icon,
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

/// Fetches a single [`StatusResponse`] snapshot from `omniput-daemon`, returning
/// `None` if the daemon is unreachable.
pub fn fetch_status(override_ep: Option<&IpcEndpoint>) -> Option<StatusResponse> {
    let mut client = connect_ipc(override_ep)?;
    client.status().ok()
}

/// Spawns a background `omniput-module-sdk` worker that registers `"overlay"`,
/// validates the `overlay:` config section, and invokes `on_config` on initial
/// connection and subsequent hot-reloads.
pub fn spawn_module_worker<F>(override_ep: Option<IpcEndpoint>, on_config: F)
where
    F: Fn(OverlayConfig, Vec<(String, HotkeySpec)>) + Send + Sync + 'static,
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
                    && let Ok((cfg, hotkeys)) = parse_and_validate_config(&config)
                {
                    on_config(cfg, hotkeys);
                }
            }
        })
        .expect("failed to spawn overlay module worker");
}

fn format_peer_subtitle(peer: &PeerStatus, is_focused: bool) -> String {
    if is_focused {
        "Focused".to_string()
    } else if peer.connected {
        if peer.has_rtt {
            format!("Online · {}ms", peer.rtt_ms)
        } else {
            "Online".to_string()
        }
    } else {
        "Offline".to_string()
    }
}

/// Resolves an [`OverlayEntryConfig`]'s configured sections in exact order
/// against an optional daemon [`StatusResponse`].
///
/// Dynamic actions (`"home"`, `"peers"`, `"toggle_remap"`, `"go:<pc>"`) are
/// hydrated with live focus, connection, RTT, and remap state when `status` is
/// `Some`, or fall back to standalone demo values when `status` is `None`.
pub fn build_overlay_sections(
    entry: &OverlayEntryConfig,
    status: Option<&StatusResponse>,
) -> Vec<OverlaySection> {
    let network_capable = status.is_none_or(|st| st.network_capable);
    let local_focused = status.is_none_or(|st| {
        st.focus.as_ref().is_none_or(|f| {
            f.kind == FocusKind::Local as i32 || f.kind == FocusKind::Unspecified as i32
        })
    });
    let focused_peer = status.and_then(|st| {
        st.focus
            .as_ref()
            .filter(|f| f.kind == FocusKind::Remote as i32)
            .map(|f| f.peer_name.as_str())
    });

    let mut sections = Vec::with_capacity(entry.sections.len());

    for cfg_sec in &entry.sections {
        let mut items = Vec::with_capacity(cfg_sec.items.len());
        for cfg_item in &cfg_sec.items {
            let Ok(action) = parse_overlay_action(&cfg_item.action) else {
                continue;
            };
            let icon = resolve_item_icon(cfg_item.icon.as_deref(), &action);
            match action {
                OverlayAction::OnlinePeers => {
                    if !network_capable {
                        continue;
                    }
                    if let Some(st) = status {
                        for peer in &st.peers {
                            let is_focused = focused_peer == Some(peer.name.as_str());
                            let peer_action = OverlayAction::GoToPeer(peer.name.clone());
                            let peer_icon =
                                resolve_item_icon(cfg_item.icon.as_deref(), &peer_action);
                            items.push(OverlayItem {
                                label: peer.name.clone(),
                                subtitle: format_peer_subtitle(peer, is_focused),
                                icon: peer_icon,
                                active: is_focused,
                                action: peer_action,
                            });
                        }
                    } else {
                        for (label, id) in [
                            ("Desktop", "desktop"),
                            ("Laptop", "laptop"),
                            ("Work", "work"),
                        ] {
                            let peer_action = OverlayAction::Demo(id.to_string());
                            let peer_icon = resolve_item_icon(
                                cfg_item.icon.as_deref(),
                                &OverlayAction::GoToPeer(id.to_string()),
                            );
                            items.push(OverlayItem {
                                label: label.to_string(),
                                subtitle: "Demo".to_string(),
                                icon: peer_icon,
                                active: false,
                                action: peer_action,
                            });
                        }
                    }
                }
                OverlayAction::ReturnHome => {
                    if !network_capable {
                        continue;
                    }
                    if let Some(st) = status {
                        let use_local_name = cfg_item.label.trim().is_empty()
                            || cfg_item.label.eq_ignore_ascii_case("home");
                        let label = if use_local_name && !st.local_name.is_empty() {
                            st.local_name.clone()
                        } else if cfg_item.label.trim().is_empty() {
                            "Home".to_string()
                        } else {
                            cfg_item.label.clone()
                        };
                        let subtitle = cfg_item.subtitle.clone().unwrap_or_else(|| {
                            if local_focused { "Focused" } else { "Local" }.to_string()
                        });
                        items.push(OverlayItem {
                            label,
                            subtitle,
                            icon,
                            active: local_focused,
                            action: OverlayAction::ReturnHome,
                        });
                    } else {
                        items.push(OverlayItem {
                            label: if cfg_item.label.trim().is_empty() {
                                "Home".to_string()
                            } else {
                                cfg_item.label.clone()
                            },
                            subtitle: cfg_item
                                .subtitle
                                .clone()
                                .unwrap_or_else(|| "Local".to_string()),
                            icon,
                            active: true,
                            action: OverlayAction::Demo("home".to_string()),
                        });
                    }
                }
                OverlayAction::ToggleRemapPaused => {
                    if let Some(st) = status {
                        let subtitle = cfg_item.subtitle.clone().unwrap_or_else(|| {
                            if st.remap_paused { "Paused" } else { "Active" }.to_string()
                        });
                        items.push(OverlayItem {
                            label: cfg_item.label.clone(),
                            subtitle,
                            icon,
                            active: st.remap_paused,
                            action: OverlayAction::ToggleRemapPaused,
                        });
                    } else {
                        items.push(OverlayItem {
                            label: cfg_item.label.clone(),
                            subtitle: cfg_item
                                .subtitle
                                .clone()
                                .unwrap_or_else(|| "Active".to_string()),
                            icon,
                            active: false,
                            action: OverlayAction::Demo("toggle_remap".to_string()),
                        });
                    }
                }
                OverlayAction::ToggleOverlay(target_id) => {
                    items.push(OverlayItem {
                        label: cfg_item.label.clone(),
                        subtitle: cfg_item.subtitle.clone().unwrap_or_default(),
                        icon,
                        active: false,
                        action: OverlayAction::ToggleOverlay(target_id),
                    });
                }
                OverlayAction::Tablet(command) => {
                    items.push(OverlayItem {
                        label: cfg_item.label.clone(),
                        subtitle: cfg_item.subtitle.clone().unwrap_or_default(),
                        icon,
                        active: false,
                        action: OverlayAction::Tablet(command),
                    });
                }
                OverlayAction::GoToPeer(peer_name) => {
                    if !network_capable {
                        continue;
                    }
                    if let Some(st) = status {
                        let is_focused = focused_peer == Some(peer_name.as_str());
                        let matched = st.peers.iter().find(|p| p.name == peer_name);
                        let subtitle = cfg_item.subtitle.clone().unwrap_or_else(|| {
                            if let Some(peer) = matched {
                                format_peer_subtitle(peer, is_focused)
                            } else if is_focused {
                                "Focused".to_string()
                            } else {
                                "Offline".to_string()
                            }
                        });
                        items.push(OverlayItem {
                            label: cfg_item.label.clone(),
                            subtitle,
                            icon,
                            active: is_focused,
                            action: OverlayAction::GoToPeer(peer_name),
                        });
                    } else {
                        items.push(OverlayItem {
                            label: cfg_item.label.clone(),
                            subtitle: cfg_item.subtitle.clone().unwrap_or_default(),
                            icon,
                            active: false,
                            action: OverlayAction::GoToPeer(peer_name),
                        });
                    }
                }
                OverlayAction::SendKeys(keys) => {
                    items.push(OverlayItem {
                        label: cfg_item.label.clone(),
                        subtitle: cfg_item.subtitle.clone().unwrap_or_default(),
                        icon,
                        active: false,
                        action: OverlayAction::SendKeys(keys),
                    });
                }
                OverlayAction::Demo(name) => {
                    items.push(OverlayItem {
                        label: cfg_item.label.clone(),
                        subtitle: cfg_item.subtitle.clone().unwrap_or_default(),
                        icon,
                        active: false,
                        action: OverlayAction::Demo(name),
                    });
                }
            }
        }
        if !items.is_empty() {
            sections.push(OverlaySection {
                title: cfg_sec.title.clone(),
                items,
            });
        }
    }

    sections
}

/// Queries `omniput-daemon` once and builds [`OverlaySection`]s for `entry`.
pub fn load_overlay_sections_for(
    override_ep: Option<&IpcEndpoint>,
    entry: &OverlayEntryConfig,
) -> Vec<OverlaySection> {
    let status = fetch_status(override_ep);
    build_overlay_sections(entry, status.as_ref())
}

/// Builds flat radial menu items for `entry` (capped at [`MAX_RADIAL_ITEMS`]
/// so the radial wheel remains readable).
pub fn load_menu_items_for(
    override_ep: Option<&IpcEndpoint>,
    entry: &OverlayEntryConfig,
) -> Vec<MenuItem> {
    let sections = load_overlay_sections_for(override_ep, entry);
    let skip_default_controls = entry.id == DEFAULT_POPUP_ID;
    let mut items = Vec::new();
    for sec in sections {
        if skip_default_controls && sec.title == "Controls" {
            continue;
        }
        for item in sec.items {
            if items.len() >= MAX_RADIAL_ITEMS {
                break;
            }
            items.push(MenuItem {
                label: item.label,
                subtitle: item.subtitle,
                icon: item.icon,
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
        OverlayAction::Tablet(command) => {
            #[cfg(not(target_os = "linux"))]
            let _ = command;
            #[cfg(target_os = "linux")]
            {
                let sock = omniput_module_sdk::control::runtime_socket_path("omniput-tablet.sock");
                let _ = omniput_module_sdk::control::send_unix_command(
                    &sock,
                    &command,
                    std::time::Duration::from_millis(50),
                );
            }
        }
        OverlayAction::OnlinePeers | OverlayAction::ToggleOverlay(_) => {}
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        OverlayItemConfig, OverlayMode, OverlaySectionConfig, OverlayStyle, PieOverlayConfig,
        PinnedAnchor, RadialOverlayConfig,
    };
    use omniput_proto::ipc_wire::ipc::FocusState;

    fn sample_entry() -> OverlayEntryConfig {
        OverlayEntryConfig {
            id: "custom".to_string(),
            name: "Custom".to_string(),
            enabled: true,
            mode: OverlayMode::Popup,
            style: OverlayStyle::SectionedGrid,
            hotkey: "ctrl+alt+1".to_string(),
            columns: 2,
            anchor: PinnedAnchor::BottomRight,
            margin: 16,
            radial: RadialOverlayConfig::default(),
            pie: PieOverlayConfig::default(),
            grid: crate::config::GridOverlayConfig::default(),
            sections: vec![
                OverlaySectionConfig {
                    title: "Macros".to_string(),
                    items: vec![OverlayItemConfig {
                        label: "Copy".to_string(),
                        subtitle: Some("Ctrl+C".to_string()),
                        icon: None,
                        action: "keys:LeftCtrl+C".to_string(),
                    }],
                },
                OverlaySectionConfig {
                    title: "Targets".to_string(),
                    items: vec![
                        OverlayItemConfig {
                            label: "Home".to_string(),
                            subtitle: None,
                            icon: None,
                            action: "home".to_string(),
                        },
                        OverlayItemConfig {
                            label: String::new(),
                            subtitle: None,
                            icon: None,
                            action: "peers".to_string(),
                        },
                        OverlayItemConfig {
                            label: "Remap".to_string(),
                            subtitle: None,
                            icon: None,
                            action: "toggle_remap".to_string(),
                        },
                    ],
                },
            ],
        }
    }

    #[test]
    fn build_overlay_sections_expands_peers_and_preserves_order_with_live_status() {
        let entry = sample_entry();
        let status = StatusResponse {
            local_name: "linux-box".to_string(),
            remap_paused: true,
            network_capable: true,
            focus: Some(FocusState {
                kind: FocusKind::Remote as i32,
                peer_name: "win-pc".to_string(),
                ..Default::default()
            }),
            peers: vec![
                PeerStatus {
                    name: "win-pc".to_string(),
                    connected: true,
                    has_rtt: true,
                    rtt_ms: 4,
                    ..Default::default()
                },
                PeerStatus {
                    name: "mac-mini".to_string(),
                    connected: true,
                    has_rtt: true,
                    rtt_ms: 12,
                    ..Default::default()
                },
                PeerStatus {
                    name: "offline-box".to_string(),
                    connected: false,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let sections = build_overlay_sections(&entry, Some(&status));
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].title, "Macros");
        assert_eq!(sections[0].items.len(), 1);
        assert_eq!(sections[0].items[0].label, "Copy");
        assert_eq!(sections[0].items[0].subtitle, "Ctrl+C");

        assert_eq!(sections[1].title, "Targets");
        // Home + 3 expanded peers + Remap = 5 items in exact order.
        assert_eq!(sections[1].items.len(), 5);
        assert_eq!(sections[1].items[0].label, "linux-box");
        assert_eq!(sections[1].items[0].subtitle, "Local");
        assert!(!sections[1].items[0].active);

        assert_eq!(sections[1].items[1].label, "win-pc");
        assert_eq!(sections[1].items[1].subtitle, "Focused");
        assert!(sections[1].items[1].active);

        assert_eq!(sections[1].items[2].label, "mac-mini");
        assert_eq!(sections[1].items[2].subtitle, "Online · 12ms");
        assert!(!sections[1].items[2].active);

        assert_eq!(sections[1].items[3].label, "offline-box");
        assert_eq!(sections[1].items[3].subtitle, "Offline");

        assert_eq!(sections[1].items[4].label, "Remap");
        assert_eq!(sections[1].items[4].subtitle, "Paused");
        assert!(sections[1].items[4].active);
    }

    #[test]
    fn build_overlay_sections_omits_network_actions_when_daemon_is_local_only() {
        let entry = sample_entry();
        let status = StatusResponse {
            local_name: "local-box".to_string(),
            remap_paused: false,
            network_capable: false,
            ..Default::default()
        };

        let sections = build_overlay_sections(&entry, Some(&status));
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].title, "Macros");
        assert_eq!(sections[0].items.len(), 1);
        assert_eq!(sections[1].title, "Targets");
        // Home and OnlinePeers are omitted; only Remap remains.
        assert_eq!(sections[1].items.len(), 1);
        assert_eq!(sections[1].items[0].label, "Remap");
    }

    #[test]
    fn build_overlay_sections_falls_back_to_demo_when_offline() {
        let entry = sample_entry();
        let sections = build_overlay_sections(&entry, None);
        assert_eq!(sections.len(), 2);
        // Home + 3 demo peers + Remap = 5 items.
        assert_eq!(sections[1].items.len(), 5);
        assert_eq!(sections[1].items[1].label, "Desktop");
        assert_eq!(sections[1].items[1].subtitle, "Demo");
    }
}
