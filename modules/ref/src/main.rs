//! `omniput-ref`: standalone floating reference-image pinboard module for omniput.
//!
//! Displays independent, non-focus-stealing pinned images on Linux (Wayland /
//! Hyprland via `zwlr_layer_surface_v1` + `wl_subsurface`) and Windows (Win32
//! `WS_EX_LAYERED | WS_EX_NOACTIVATE` with `UpdateLayeredWindow`).

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod chrome;
mod control;
mod image_store;
mod picker;
mod render;
mod state;
#[cfg(target_os = "linux")]
mod wayland;
#[cfg(target_os = "windows")]
mod win32;

slint::include_modules!();

use std::path::PathBuf;

use clap::Parser;
use omniput_ipc::IpcEndpoint;
use omniput_module_sdk::{ModuleClient, ModuleOptions};

const REF_MODULE_NAME: &str = "ref";
const REF_PROTOCOL_VERSION: u32 = 1;

const MARKER_MAGIC: [u8; 16] = *b"OMNIPUT_BIN_V1\x00\x01";
const MARKER_KIND_REF: u8 = b'R';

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
    build_binary_marker(MARKER_KIND_REF, env!("CARGO_PKG_VERSION").as_bytes());

#[derive(Debug, Parser)]
#[command(
    name = "omniput-ref",
    version,
    about = "Floating reference image pinboard module for omniput"
)]
struct RefCli {
    /// Override local IPC socket (Unix) or named pipe (Windows).
    #[arg(long, value_name = "PATH")]
    ipc: Option<PathBuf>,
    /// Pin the current clipboard image on the running omniput-ref instance.
    #[arg(long)]
    pin_clipboard: bool,
    /// Pin one or more image files or folders on the running omniput-ref instance.
    #[arg(long = "pin", value_name = "PATH")]
    pin_paths: Vec<PathBuf>,
    /// Open a file picker to pin image files on the running omniput-ref instance.
    #[arg(long)]
    pick_files: bool,
    /// Open a folder picker to pin images from a folder on the running omniput-ref instance.
    #[arg(long)]
    pick_folder: bool,
    /// Toggle visibility of all pinned reference images.
    #[arg(long)]
    toggle_all: bool,
    /// Show all pinned reference images.
    #[arg(long)]
    show_all: bool,
    /// Hide all pinned reference images.
    #[arg(long)]
    hide_all: bool,
    /// Close and remove all pinned reference images.
    #[arg(long)]
    clear: bool,
    /// Ask the running omniput-ref instance to exit cleanly.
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
            "omniput-ref is only supported on Linux and Windows",
        ))
    }
}

fn spawn_module_registration(ipc_override: Option<IpcEndpoint>) {
    let _ = std::thread::Builder::new()
        .name("ref-module-sdk".into())
        .spawn(move || {
            let mut options = ModuleOptions::new(REF_MODULE_NAME, REF_PROTOCOL_VERSION);
            if let Some(ep) = ipc_override {
                options = options.with_endpoint(ep);
            }
            let Ok(client) = ModuleClient::connect(options) else {
                return;
            };
            while client.recv_event().is_ok() {}
        });
}

fn main() {
    let cli = RefCli::parse();

    let mut commands = Vec::new();
    if cli.pin_clipboard {
        commands.push("pin-clipboard".to_string());
    }
    for path in &cli.pin_paths {
        let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        commands.push(format!("pin-path {}", abs.display()));
    }
    if cli.pick_files {
        commands.push("pick-files".to_string());
    }
    if cli.pick_folder {
        commands.push("pick-folder".to_string());
    }
    if cli.toggle_all {
        commands.push("toggle-all".to_string());
    }
    if cli.show_all {
        commands.push("show-all".to_string());
    }
    if cli.hide_all {
        commands.push("hide-all".to_string());
    }
    if cli.clear {
        commands.push("clear".to_string());
    }
    if cli.quit {
        commands.push("quit".to_string());
    }

    if !commands.is_empty() {
        for cmd in &commands {
            if let Err(err) = send_command(cmd) {
                eprintln!("omniput-ref: failed to send '{cmd}' to running instance: {err}");
                std::process::exit(1);
            }
        }
        return;
    }

    let ipc_override = cli.ipc.map(IpcEndpoint::from_path);
    spawn_module_registration(ipc_override);

    #[cfg(target_os = "linux")]
    wayland::run();

    #[cfg(target_os = "windows")]
    win32::run();

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        eprintln!("omniput-ref: unsupported platform");
        std::process::exit(1);
    }
}
