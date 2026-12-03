//! `omniput-daemon`: core omniput input-sharing daemon binary.
//!
//! # Platform Behavior
//!
//! - **Windows (`windows_subsystem = "windows"`):** runs without creating a
//!   console window. Logs are written with size-based rotation to
//!   `%LOCALAPPDATA%\omniput\logs\omniput-daemon.log` (keeping rotated backups)
//!   and are also echoed to `stderr` when one is attached (developer runs).
//! - **Linux (systemd `--user`):** logs to `stderr` (journald under systemd)
//!   and validates the Wayland environment (`WAYLAND_DISPLAY` and, for relative
//!   display names, `XDG_RUNTIME_DIR`) up front so missing session import
//!   fails immediately with an actionable message instead of hanging.
//! - **Stdio locking:** no thread ever holds `stdout`/`stderr` locks across
//!   the process lifetime.

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use omniput_core::{DaemonConfig, DaemonLogger, start_platform_daemon};
use omniput_ipc::IpcEndpoint;

mod logging;
#[cfg(any(unix, target_os = "windows"))]
#[allow(unsafe_code)]
mod sys;

const MARKER_MAGIC: [u8; 16] = *b"OMNIPUT_BIN_V1\x00\x01";
const MARKER_KIND_DAEMON: u8 = b'D';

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
    build_binary_marker(MARKER_KIND_DAEMON, env!("CARGO_PKG_VERSION").as_bytes());

#[derive(Debug, Parser)]
#[command(
    name = "omniput-daemon",
    version,
    about = "Core daemon for omniput keyboard, mouse, and input sharing"
)]
struct DaemonCli {
    /// Override local IPC socket (Unix) or named pipe (Windows).
    #[arg(long, value_name = "PATH")]
    ipc: Option<PathBuf>,
    /// Read-only base user config layer (repeatable; later layers override earlier ones).
    #[arg(long = "base-config", value_name = "PATH")]
    base_config: Vec<PathBuf>,
    /// Path to writable top-layer config.ctmt.
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Path to core-managed state.ctmt.
    #[arg(long, value_name = "PATH")]
    state: Option<PathBuf>,
    /// Path to trust.ctmt.
    #[arg(long, value_name = "PATH")]
    trust_store: Option<PathBuf>,
    /// Override this PC's advertised name.
    #[arg(long, value_name = "NAME")]
    name: Option<String>,
    /// Override UDP listen address (`ip:port`).
    #[arg(long, value_name = "ADDR")]
    listen: Option<SocketAddr>,
    /// Test-only safety option: release any exclusive grab automatically after N seconds.
    #[arg(long, value_name = "SECONDS")]
    max_grab: Option<u64>,
    /// Disable mDNS/DNS-SD LAN advertisement and browsing.
    #[arg(long)]
    no_mdns: bool,
}

/// Verifies that the Wayland session environment variables are present so the
/// daemon fails immediately with a clear message if launched before the
/// compositor exports them to `systemd --user`.
#[allow(dead_code)]
fn validate_wayland_env_with<F>(get_env: F) -> Result<(), String>
where
    F: Fn(&str) -> Option<OsString>,
{
    let wayland_display = get_env("WAYLAND_DISPLAY")
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            "WAYLAND_DISPLAY is not set; omniput-daemon requires an active Wayland session. \
             If running under systemd --user, import your compositor environment first (e.g. \
             `exec-once = dbus-update-activation-environment --systemd WAYLAND_DISPLAY XDG_CURRENT_DESKTOP HYPRLAND_INSTANCE_SIGNATURE` in hyprland.conf)."
                .to_string()
        })?;

    let display_str = wayland_display.to_string_lossy();
    if !display_str.starts_with('/') {
        let has_runtime = get_env("XDG_RUNTIME_DIR").is_some_and(|v| !v.is_empty());
        if !has_runtime {
            return Err(format!(
                "XDG_RUNTIME_DIR is not set (required to locate Wayland display socket `{display_str}`)"
            ));
        }
    }

    let is_hyprland = get_env("XDG_CURRENT_DESKTOP").is_some_and(|v| {
        v.to_string_lossy()
            .to_ascii_lowercase()
            .contains("hyprland")
    });
    if is_hyprland
        && get_env("HYPRLAND_INSTANCE_SIGNATURE")
            .filter(|v| !v.is_empty())
            .is_none()
    {
        return Err(
            "HYPRLAND_INSTANCE_SIGNATURE is not set while XDG_CURRENT_DESKTOP indicates Hyprland; \
             omniput-daemon requires Hyprland's instance signature for IPC and monitor/pointer tracking. \
             If running under systemd --user, import your compositor environment first (e.g. \
             `exec-once = dbus-update-activation-environment --systemd WAYLAND_DISPLAY XDG_CURRENT_DESKTOP HYPRLAND_INSTANCE_SIGNATURE` in hyprland.conf)."
                .to_string(),
        );
    }
    Ok(())
}

fn run_daemon(
    cli: DaemonCli,
    logger: DaemonLogger,
    log_dir: Option<PathBuf>,
) -> Result<(), String> {
    if cli.max_grab == Some(0) {
        return Err("--max-grab must be at least 1 second".to_string());
    }

    #[cfg(target_os = "linux")]
    validate_wayland_env_with(|k| std::env::var_os(k))?;

    let ipc_ep = cli.ipc.map(IpcEndpoint::from_path);
    let mut cfg = DaemonConfig::load(
        cli.base_config,
        cli.config,
        cli.state,
        cli.trust_store,
        ipc_ep,
        cli.name,
        cli.listen,
    )
    .map_err(|e| e.to_string())?;
    cfg.enable_mdns = !cli.no_mdns;
    cfg.max_grab = cli.max_grab.map(Duration::from_secs);
    cfg.logger = logger.clone();

    #[cfg(any(unix, target_os = "windows"))]
    let waiter = sys::ShutdownWaiter::install().map_err(|e| format!("signal setup failed: {e}"))?;
    #[cfg(any(unix, target_os = "windows"))]
    {
        let waker: sys::ShutdownWaker = waiter.waker();
        let shut_waker = waker.clone();
        let fatal_logger = logger.clone();
        cfg.on_fatal = Some(Arc::new(move |msg| {
            fatal_logger.log(&format!("omniput-daemon fatal worker failure: {msg}"));
            fatal_logger.flush();
            waker.wake();
        }));
        cfg.on_shutdown = Some(Arc::new(move || {
            shut_waker.wake();
        }));
    }

    let name = cfg.device_name.clone();
    let max_grab = cfg.max_grab;
    let daemon = start_platform_daemon(cfg).map_err(|e| e.to_string())?;

    logger.log(&format!("omniput-daemon `{name}` started"));
    logger.log(&format!("  UDP listen : {}", daemon.local_addr()));
    logger.log(&format!("  Fingerprint: {}", daemon.local_fingerprint()));
    logger.log(&format!("  IPC        : {}", daemon.ipc_endpoint()));
    if let Some(dir) = log_dir {
        logger.log(&format!("  Logs       : {}", dir.display()));
    }
    if let Some(d) = max_grab {
        logger.log(&format!(
            "  Safety     : --max-grab {}s active (any grab releases automatically)",
            d.as_secs()
        ));
    }

    let fatal_err = Arc::new(std::sync::Mutex::new(None));
    let shutdown_daemon = Arc::new(std::sync::Mutex::new(Some(daemon)));

    // Block with zero CPU until terminated, signaled, WM_ENDSESSION, or woken by a fatal worker error.
    #[cfg(any(unix, target_os = "windows"))]
    {
        let daemon_slot = Arc::clone(&shutdown_daemon);
        let err_slot = Arc::clone(&fatal_err);
        let shut_logger = logger.clone();
        waiter.wait_with_shutdown(move || {
            shut_logger.log("omniput-daemon shutting down");
            shut_logger.flush();
            if let Some(mut d) = daemon_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                d.shutdown();
                if let Some(err) = d.fatal_error() {
                    *err_slot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(err);
                }
            }
            shut_logger.flush();
        });
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        let (_tx, rx) = std::sync::mpsc::channel::<()>();
        let _ = rx.recv();
        logger.log("omniput-daemon shutting down");
        logger.flush();
        if let Some(mut d) = shutdown_daemon
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            d.shutdown();
            if let Some(err) = d.fatal_error() {
                *fatal_err
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(err);
            }
        }
        logger.flush();
    }

    if let Some(err) = fatal_err
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    {
        return Err(err);
    }
    Ok(())
}

fn format_panic_info(info: &std::panic::PanicHookInfo<'_>) -> String {
    let current = std::thread::current();
    let thread_name = current.name().unwrap_or("<unnamed>");
    let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
        *s
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.as_str()
    } else {
        "<non-string panic payload>"
    };
    match info.location() {
        Some(loc) => format!(
            "omniput-daemon: panic in thread `{thread_name}` at {}:{}: {payload}",
            loc.file(),
            loc.line()
        ),
        None => format!("omniput-daemon: panic in thread `{thread_name}`: {payload}"),
    }
}

fn install_panic_logger(logger: DaemonLogger) {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        logger.log(&format_panic_info(info));
        logger.flush();
        prev(info);
    }));
}

fn main() -> ExitCode {
    std::hint::black_box(&OMNIPUT_BINARY_MARKER);
    let (logger, log_dir) = logging::init_platform_logger();
    install_panic_logger(logger.clone());

    let cli = match DaemonCli::try_parse() {
        Ok(c) => c,
        Err(err) => {
            use clap::error::ErrorKind;
            let is_info = matches!(
                err.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            );
            if is_info {
                let _ = err.print();
                return ExitCode::SUCCESS;
            }
            logger.log(&format!("error: {err}"));
            logger.flush();
            return ExitCode::FAILURE;
        }
    };

    match run_daemon(cli, logger.clone(), log_dir) {
        Ok(()) => {
            logger.flush();
            ExitCode::SUCCESS
        }
        Err(msg) => {
            logger.log(&format!("error: {msg}"));
            logger.flush();
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_cli_parses_all_daemon_flags() {
        let cli = DaemonCli::try_parse_from([
            "omniput-daemon",
            "--name",
            "desktop",
            "--ipc",
            "/tmp/omniput.sock",
            "--base-config",
            "/nix/store/aaa-base.ctmt",
            "--base-config",
            "/nix/store/bbb-base.ctmt",
            "--config",
            "/tmp/config.ctmt",
            "--state",
            "/tmp/state.ctmt",
            "--trust-store",
            "/tmp/trust.ctmt",
            "--listen",
            "0.0.0.0:24950",
            "--max-grab",
            "15",
            "--no-mdns",
        ])
        .unwrap();
        assert_eq!(cli.name.as_deref(), Some("desktop"));
        assert_eq!(cli.ipc, Some(PathBuf::from("/tmp/omniput.sock")));
        assert_eq!(
            cli.base_config,
            vec![
                PathBuf::from("/nix/store/aaa-base.ctmt"),
                PathBuf::from("/nix/store/bbb-base.ctmt"),
            ]
        );
        assert_eq!(cli.config, Some(PathBuf::from("/tmp/config.ctmt")));
        assert_eq!(cli.state, Some(PathBuf::from("/tmp/state.ctmt")));
        assert_eq!(cli.trust_store, Some(PathBuf::from("/tmp/trust.ctmt")));
        assert_eq!(cli.listen, Some("0.0.0.0:24950".parse().unwrap()));
        assert_eq!(cli.max_grab, Some(15));
        assert!(cli.no_mdns);
    }

    #[test]
    fn validate_wayland_env_reports_missing_display_and_runtime_dir() {
        let err = validate_wayland_env_with(|_| None).unwrap_err();
        assert!(err.contains("WAYLAND_DISPLAY"));
        assert!(err.contains("dbus-update-activation-environment"));

        let err_empty = validate_wayland_env_with(|k| match k {
            "WAYLAND_DISPLAY" => Some(OsString::from("")),
            _ => None,
        })
        .unwrap_err();
        assert!(err_empty.contains("WAYLAND_DISPLAY"));

        let err_runtime = validate_wayland_env_with(|k| match k {
            "WAYLAND_DISPLAY" => Some(OsString::from("wayland-1")),
            _ => None,
        })
        .unwrap_err();
        assert!(err_runtime.contains("XDG_RUNTIME_DIR"));

        assert!(
            validate_wayland_env_with(|k| match k {
                "WAYLAND_DISPLAY" => Some(OsString::from("wayland-1")),
                "XDG_RUNTIME_DIR" => Some(OsString::from("/run/user/1000")),
                _ => None,
            })
            .is_ok()
        );

        assert!(
            validate_wayland_env_with(|k| match k {
                "WAYLAND_DISPLAY" => Some(OsString::from("/run/user/1000/wayland-1")),
                _ => None,
            })
            .is_ok()
        );

        // Hyprland sessions require HYPRLAND_INSTANCE_SIGNATURE as well as WAYLAND_DISPLAY.
        let err_hypr_missing = validate_wayland_env_with(|k| match k {
            "WAYLAND_DISPLAY" => Some(OsString::from("wayland-1")),
            "XDG_RUNTIME_DIR" => Some(OsString::from("/run/user/1000")),
            "XDG_CURRENT_DESKTOP" => Some(OsString::from("Hyprland:wlroots")),
            _ => None,
        })
        .unwrap_err();
        assert!(err_hypr_missing.contains("HYPRLAND_INSTANCE_SIGNATURE"));

        let err_hypr_empty = validate_wayland_env_with(|k| match k {
            "WAYLAND_DISPLAY" => Some(OsString::from("wayland-1")),
            "XDG_RUNTIME_DIR" => Some(OsString::from("/run/user/1000")),
            "XDG_CURRENT_DESKTOP" => Some(OsString::from("hyprland")),
            "HYPRLAND_INSTANCE_SIGNATURE" => Some(OsString::from("")),
            _ => None,
        })
        .unwrap_err();
        assert!(err_hypr_empty.contains("HYPRLAND_INSTANCE_SIGNATURE"));

        assert!(
            validate_wayland_env_with(|k| match k {
                "WAYLAND_DISPLAY" => Some(OsString::from("wayland-1")),
                "XDG_RUNTIME_DIR" => Some(OsString::from("/run/user/1000")),
                "XDG_CURRENT_DESKTOP" => Some(OsString::from("Hyprland")),
                "HYPRLAND_INSTANCE_SIGNATURE" => Some(OsString::from("sig123")),
                _ => None,
            })
            .is_ok()
        );

        // Non-Hyprland compositors do not require HYPRLAND_INSTANCE_SIGNATURE.
        assert!(
            validate_wayland_env_with(|k| match k {
                "WAYLAND_DISPLAY" => Some(OsString::from("wayland-1")),
                "XDG_RUNTIME_DIR" => Some(OsString::from("/run/user/1000")),
                "XDG_CURRENT_DESKTOP" => Some(OsString::from("sway")),
                _ => None,
            })
            .is_ok()
        );
    }

    #[test]
    fn daemon_binary_marker_has_valid_magic_kind_and_checksum() {
        assert_eq!(&OMNIPUT_BINARY_MARKER[..16], &MARKER_MAGIC);
        assert_eq!(OMNIPUT_BINARY_MARKER[16], MARKER_KIND_DAEMON);
        let ver_len = OMNIPUT_BINARY_MARKER[17] as usize;
        assert_eq!(
            &OMNIPUT_BINARY_MARKER[18..18 + ver_len],
            env!("CARGO_PKG_VERSION").as_bytes()
        );
        let mut hash: u32 = 0x811c_9dc5;
        for &b in &OMNIPUT_BINARY_MARKER[..60] {
            hash ^= b as u32;
            hash = hash.wrapping_mul(0x0100_0193);
        }
        assert_eq!(&OMNIPUT_BINARY_MARKER[60..64], &hash.to_be_bytes());
    }
}
