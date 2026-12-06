//! `omniput-inputd`: Linux local keyboard remap host (`evdev` → `omniput-remap-engine` → `uinput`).
//!
//! Runs as a separate process from `omniput-daemon` so local keyboard
//! remapping works under Wayland without requiring root privileges in the core
//! daemon:
//!
//! - Grabs physical keyboard `/dev/input/event*` devices with RAII drop guards.
//! - Evaluates a pre-stage raw emergency escape guard (`Esc` x3 within 600 ms)
//!   before any remap stage runs, immediately releasing held output keys and
//!   pausing remapping if tripped.
//! - Runs `omniput-remap-engine` (`KeymapStage` + `SwapStage` + `ChordMapStage`
//!   with `on_tick` timer driving) and emits transformed events via `uinput`.
//! - Stays live-synced with `omniput-daemon` over `omniput-ipc`
//!   (`GetRemapRules` + `RemapRulesChangedEvent`).

#[cfg(target_os = "linux")]
mod evdev_host;
mod hotkey;
mod ipc;
mod pipeline;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

#[derive(Debug, Parser)]
#[command(
    name = "omniput-inputd",
    version,
    about = "Linux local keyboard remap host (evdev -> omniput-remap-engine -> uinput)"
)]
struct InputdCli {
    /// Override local IPC socket path for connecting to omniput-daemon.
    #[arg(long, value_name = "PATH")]
    ipc: Option<PathBuf>,

    /// Override this PC's local name for rule filtering.
    #[arg(long, value_name = "NAME")]
    name: Option<String>,

    /// Optional standalone .ctmt rules file loaded at startup when running
    /// without omniput-daemon (overridden once daemon IPC connects).
    #[arg(long, value_name = "PATH")]
    rules: Option<PathBuf>,
}

fn main() -> ExitCode {
    let cli = InputdCli::parse();

    #[cfg(target_os = "linux")]
    {
        let standalone_rules = match cli.rules {
            Some(path) => match std::fs::read_to_string(&path) {
                Ok(src) => match omniput_config::check_str(Some(&path), &src) {
                    Ok(ruleset) => {
                        let local_name = cli.name.clone().unwrap_or_else(|| "local".to_string());
                        Some((local_name, ruleset))
                    }
                    Err(err) => {
                        eprintln!(
                            "omniput-inputd: failed to parse --rules `{}`: {err}",
                            path.display()
                        );
                        return ExitCode::FAILURE;
                    }
                },
                Err(err) => {
                    eprintln!(
                        "omniput-inputd: failed to read --rules `{}`: {err}",
                        path.display()
                    );
                    return ExitCode::FAILURE;
                }
            },
            None => None,
        };

        let options = evdev_host::HostOptions {
            ipc_endpoint: cli.ipc.map(omniput_ipc::IpcEndpoint::from_path),
            local_name: cli.name,
            standalone_rules,
        };

        match evdev_host::run(options) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("omniput-inputd: {msg}");
                ExitCode::FAILURE
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = cli;
        eprintln!("omniput-inputd is only supported on Linux (evdev/uinput)");
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_all_flags() {
        let cli = InputdCli::try_parse_from([
            "omniput-inputd",
            "--ipc",
            "/run/user/1000/omniput/omniput.sock",
            "--name",
            "linux-desktop",
            "--rules",
            "/tmp/rules.ctmt",
        ])
        .unwrap();
        assert_eq!(
            cli.ipc,
            Some(PathBuf::from("/run/user/1000/omniput/omniput.sock"))
        );
        assert_eq!(cli.name.as_deref(), Some("linux-desktop"));
        assert_eq!(cli.rules, Some(PathBuf::from("/tmp/rules.ctmt")));
    }
}
