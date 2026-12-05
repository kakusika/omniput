//! Lightweight `omniput-ipc` helpers for fetching radial items and dispatching
//! focus switches to `omniput-daemon`.

use omniput_ipc::{IpcClient, default_ipc_endpoint};

use crate::radial::{MenuItem, RadialAction};

fn connect_default() -> Option<IpcClient> {
    let endpoint = default_ipc_endpoint().ok()?;
    IpcClient::connect(&endpoint).ok()
}

/// Queries `omniput-daemon` for connected peers and builds radial menu items.
///
/// Falls back to demo items if the daemon is not running so the radial menu
/// can be exercised standalone during UI prototyping.
pub fn load_menu_items() -> Vec<MenuItem> {
    if let Some(mut client) = connect_default() {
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
pub fn execute_action(action: RadialAction) {
    std::thread::spawn(move || match action {
        RadialAction::ReturnHome => {
            if let Some(mut client) = connect_default() {
                if let Err(err) = client.go_home() {
                    eprintln!("omniput-overlay: go_home failed: {err}");
                }
            }
        }
        RadialAction::GoToPeer(peer) => {
            if let Some(mut client) = connect_default() {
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
