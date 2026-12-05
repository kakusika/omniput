//! `omniput-ipc` and `omniput-module-sdk` helpers for `omniput-overlay`.
//!
//! Registers `"overlay"` as a daemon-managed module so `overlay:` config in
//! `config.ctmt` is validated and hot-reloaded, while also querying `status`
//! and dispatching `go_home` / `go_peer` on radial confirmation.

use omniput_ipc::{IpcClient, IpcEndpoint, default_ipc_endpoint};
use omniput_module_sdk::{ModuleClient, ModuleEvent, ModuleOptions};

use crate::config::{
    HotkeySpec, OVERLAY_MODULE_NAME, OVERLAY_PROTOCOL_VERSION, OverlayConfig,
    parse_and_validate_config,
};
use crate::radial::{MenuItem, RadialAction};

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

/// Queries `omniput-daemon` for connected peers and builds radial menu items.
///
/// Falls back to demo items if the daemon is not running so the radial menu
/// can be exercised standalone during UI prototyping.
pub fn load_menu_items(override_ep: Option<&IpcEndpoint>) -> Vec<MenuItem> {
    if let Some(mut client) = connect_ipc(override_ep) {
        if let Ok(status) = client.status() {
            let mut items = vec![MenuItem {
                label: if status.local_name.is_empty() {
                    "Home".to_string()
                } else {
                    status.local_name
                },
                subtitle: "Local".to_string(),
                action: RadialAction::ReturnHome,
            }];
            for peer in status.peers {
                items.push(MenuItem {
                    label: peer.name.clone(),
                    subtitle: if peer.connected { "Online" } else { "Offline" }.to_string(),
                    action: RadialAction::GoToPeer(peer.name),
                });
            }
            if items.len() > 1 {
                return items;
            }
        }
    }

    // Standalone fallback items when daemon is unavailable.
    vec![
        MenuItem {
            label: "Home".into(),
            subtitle: "Local".into(),
            action: RadialAction::Demo("home".into()),
        },
        MenuItem {
            label: "Desktop".into(),
            subtitle: "Demo".into(),
            action: RadialAction::Demo("desktop".into()),
        },
        MenuItem {
            label: "Laptop".into(),
            subtitle: "Demo".into(),
            action: RadialAction::Demo("laptop".into()),
        },
        MenuItem {
            label: "Work".into(),
            subtitle: "Demo".into(),
            action: RadialAction::Demo("work".into()),
        },
    ]
}

/// Executes the confirmed [`RadialAction`] via `omniput-ipc` (or logs demo actions).
pub fn execute_action(override_ep: Option<IpcEndpoint>, action: RadialAction) {
    std::thread::spawn(move || match action {
        RadialAction::ReturnHome => {
            if let Some(mut client) = connect_ipc(override_ep.as_ref()) {
                if let Err(err) = client.go_home() {
                    eprintln!("omniput-overlay: go_home failed: {err}");
                }
            }
        }
        RadialAction::GoToPeer(peer) => {
            if let Some(mut client) = connect_ipc(override_ep.as_ref()) {
                if let Err(err) = client.go_peer(peer) {
                    eprintln!("omniput-overlay: go_peer failed: {err}");
                }
            }
        }
        RadialAction::Demo(name) => {
            eprintln!("omniput-overlay: confirmed demo item '{name}'");
        }
    });
}
