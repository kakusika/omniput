//! `omniput-tablet` binary entry point.

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod config;
#[cfg(any(target_os = "linux", test))]
mod engine;
#[cfg(target_os = "linux")]
mod hyprland;
mod ipc;
#[cfg(target_os = "linux")]
mod linux;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod mapping;
#[cfg(target_os = "linux")]
mod outline;
#[cfg(target_os = "linux")]
mod remote_pen;
#[cfg(target_os = "linux")]
mod sender;
#[cfg(target_os = "windows")]
mod vpen;
#[cfg(any(target_os = "windows", test))]
mod vpen_report;
#[cfg(target_os = "windows")]
mod windows;
mod wire;

use std::path::PathBuf;
use std::sync::mpsc;

use clap::Parser;
use omniput_ipc::IpcEndpoint;

#[derive(Parser, Debug)]
#[command(
    name = "omniput-tablet",
    about = "Tablet button/ring remapper and overlay bridge for omniput"
)]
struct Cli {
    /// Override the daemon IPC socket/pipe path.
    #[arg(long)]
    ipc: Option<PathBuf>,
    /// Run an action on the running omniput-tablet instance: next_display,
    /// prev_display, toggle_all_displays, display:<TARGET> or toggle_pointer_mode.
    #[cfg(target_os = "linux")]
    #[arg(long, value_name = "ACTION", value_parser = parse_action)]
    action: Option<String>,
    /// Install the virtual pen driver from this folder and exit. Needs
    /// administrator rights.
    #[cfg(target_os = "windows")]
    #[arg(long, value_name = "DIR", conflicts_with = "remove_pen_driver")]
    install_pen_driver: Option<PathBuf>,
    /// Remove the virtual pen driver and its certificate and exit. Needs
    /// administrator rights.
    #[cfg(target_os = "windows")]
    #[arg(long)]
    remove_pen_driver: bool,
}

#[cfg(target_os = "linux")]
fn parse_action(spec: &str) -> Result<String, String> {
    config::TabletCommand::parse(spec).map(|_| spec.to_string())
}

fn main() {
    let cli = Cli::parse();
    #[cfg(target_os = "linux")]
    if let Some(action) = &cli.action {
        if let Err(err) = ipc::send_tablet_command(action) {
            eprintln!("omniput-tablet: failed to reach the running instance: {err}");
            std::process::exit(1);
        }
        return;
    }

    #[cfg(target_os = "windows")]
    if let Some(dir) = &cli.install_pen_driver {
        if let Err(err) = vpen::install(dir) {
            eprintln!("omniput-tablet: {err}");
            std::process::exit(1);
        }
        return;
    } else if cli.remove_pen_driver {
        vpen::remove();
        return;
    }

    let ipc_override = cli.ipc.map(IpcEndpoint::from_path);
    let (tx, rx) = mpsc::channel();
    let notifier = ipc::Notifier::default();

    #[cfg(target_os = "linux")]
    {
        let (wake_rx, wake_fn) = linux::create_wakeup_notifier();
        let wake_arc: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::from(wake_fn);
        let wake_ctrl = std::sync::Arc::clone(&wake_arc);
        let wake_focus = std::sync::Arc::clone(&wake_arc);
        ipc::spawn_control_listener(tx.clone(), move || wake_ctrl());
        hyprland::spawn_focus_listener(tx.clone(), move || wake_focus());
        ipc::spawn_module_worker(ipc_override.clone(), tx, notifier.clone(), move || {
            wake_arc();
        });
        linux::run(wake_rx, rx, notifier, ipc_override);
    }

    #[cfg(target_os = "windows")]
    {
        ipc::spawn_module_worker(ipc_override, tx, notifier.clone(), || {});
        windows::run(rx, notifier);
    }
}
