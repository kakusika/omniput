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

const MARKER_MAGIC: [u8; 16] = *b"OMNIPUT_BIN_V1\x00\x01";
const MARKER_KIND_DROP: u8 = b'D';

const fn build_binary_marker(kind: u8, version: &[u8]) -> [u8; 64] {
    let mut buf = [0u8; 64];
    let mut i = 0;
    while i < 16 {
        buf[i] = MARKER_MAGIC[i];
        i += 1;
    }
    buf[16] = kind;
    let ver_len = if version.len() > 42 {
        42
    } else {
        version.len()
    };
    buf[17] = ver_len as u8;
    let mut j = 0;
    while j < ver_len {
        buf[18 + j] = version[j];
        j += 1;
    }
    let mut hash: u32 = 0x811c_9dc5;
    let mut k = 0;
    while k < 60 {
        hash ^= buf[k] as u32;
        hash = hash.wrapping_mul(0x0100_0193);
        k += 1;
    }
    let hash_bytes = hash.to_be_bytes();
    buf[60] = hash_bytes[0];
    buf[61] = hash_bytes[1];
    buf[62] = hash_bytes[2];
    buf[63] = hash_bytes[3];
    buf
}

#[used]
static OMNIPUT_BINARY_MARKER: [u8; 64] =
    build_binary_marker(MARKER_KIND_DROP, env!("CARGO_PKG_VERSION").as_bytes());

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
