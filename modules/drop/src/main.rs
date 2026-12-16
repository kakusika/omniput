//! `omniput-drop`: overlay-based peer file drop module for omniput.
//!
//! Connects to `omniput-daemon` via `omniput-module-sdk` as module `"drop"`
//! (protocol v1), displays a temporary drop-zone overlay on demand, auto-sends
//! when a single peer is online (or opens a peer picker when multiple are), and
//! shows a non-focus-stealing receive card on the destination desktop.

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod config;
mod control;
mod engine;
mod picker;
mod protocol;
mod storage;
mod theme;
#[cfg(target_os = "linux")]
mod wayland;
#[cfg(target_os = "windows")]
mod win32;

use std::path::PathBuf;

use clap::Parser;
use omniput_ipc::IpcEndpoint;

slint::include_modules!();

#[derive(Debug, Parser)]
#[command(
    name = "omniput-drop",
    version,
    about = "Overlay-based peer file drop module for omniput"
)]
struct DropCli {
    /// Override local IPC socket (Unix) or named pipe (Windows).
    #[arg(long, value_name = "PATH")]
    ipc: Option<PathBuf>,
    /// Open the drop-zone overlay on the running omniput-drop instance.
    #[arg(long)]
    open: bool,
    /// Open the drop-zone overlay immediately at startup.
    #[arg(long)]
    open_now: bool,
    /// Close the drop-zone overlay on the running omniput-drop instance.
    #[arg(long)]
    close: bool,
    /// Send one or more files via the running omniput-drop instance.
    #[arg(long = "send", value_name = "PATH")]
    send_paths: Vec<PathBuf>,
    /// Open a native file picker on the running omniput-drop instance and send chosen files.
    #[arg(long)]
    pick_send: bool,
    /// Ask the running omniput-drop instance to exit cleanly.
    #[arg(long)]
    quit: bool,
}

fn send_command(cmd: &str) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        wayland::send_control_command(cmd)
    }
    #[cfg(target_os = "windows")]
    {
        win32::send_control_command(cmd)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = cmd;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "omniput-drop is only supported on Linux and Windows",
        ))
    }
}

fn main() {
    let cli = DropCli::parse();

    let mut commands = Vec::new();
    if cli.open {
        commands.push("open".to_string());
    }
    if cli.close {
        commands.push("close".to_string());
    }
    for path in &cli.send_paths {
        let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        commands.push(format!("send {}", abs.display()));
    }
    if cli.pick_send {
        commands.push("pick-send".to_string());
    }
    if cli.quit {
        commands.push("quit".to_string());
    }

    if !commands.is_empty() {
        for cmd in &commands {
            if let Err(err) = send_command(cmd) {
                eprintln!("omniput-drop: failed to send '{cmd}' to running instance: {err}");
                std::process::exit(1);
            }
        }
        return;
    }

    let ipc_override = cli.ipc.map(IpcEndpoint::from_path);

    #[cfg(target_os = "linux")]
    wayland::run(ipc_override, cli.open_now);

    #[cfg(target_os = "windows")]
    win32::run(ipc_override, cli.open_now);

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = ipc_override;
        eprintln!("omniput-drop: unsupported platform");
        std::process::exit(1);
    }
}
