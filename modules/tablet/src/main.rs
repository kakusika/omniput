//! `omniput-tablet` binary entry point.

mod config;
#[cfg(any(target_os = "linux", test))]
mod engine;
mod ipc;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(not(target_os = "linux"))]
mod windows;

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
}

fn main() {
    let cli = Cli::parse();
    let ipc_override = cli.ipc.map(IpcEndpoint::from_path);
    let (cfg_tx, cfg_rx) = mpsc::channel();

    #[cfg(target_os = "linux")]
    {
        let (wake_rx, wake_fn) = linux::create_wakeup_notifier();
        ipc::spawn_module_worker(ipc_override.clone(), cfg_tx, wake_fn);
        linux::run(wake_rx, cfg_rx, ipc_override);
    }

    #[cfg(not(target_os = "linux"))]
    {
        let wake_fn = windows::create_wakeup_notifier();
        ipc::spawn_module_worker(ipc_override.clone(), cfg_tx, wake_fn);
        windows::run(cfg_rx, ipc_override);
    }
}
