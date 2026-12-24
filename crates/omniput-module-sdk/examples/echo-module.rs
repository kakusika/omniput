//! Interactive and scriptable reference module built on [`omniput_module_sdk`].
//!
//! Used both to exercise generic module infrastructure during development and
//! for manual hardware testing across two paired PCs (sending small messages and
//! multi-MiB files in both directions, observing config sections, presence,
//! focus changes, cancellation, and reconnect across core restarts).
//!
//! # Running by hand on two PCs
//!
//! Assume PC A (`alice`) and PC B (`bob`) are already running paired
//! `omniput-daemon` daemons (`omniput status` shows both PCs connected).
//!
//! 1. **Optional: configure the `echo` section** in `config.ctmt` on either PC:
//!    ```ctmt
//!    echo: (
//!      max_bytes: 33554432
//!      tag: "lab"
//!    )
//!    ```
//!    Check live config validation via `omniput config check` and `omniput status`.
//!    (Before `echo-module` connects, `omniput status` shows a warning that no
//!    module named `echo` is connected; try `max_bytes: 0` to see a validation
//!    error reported by the module.)
//!
//! 2. **Start `echo-module` on PC B (`bob`)** receiving incoming blobs into `/tmp/echo-b`:
//!    ```sh
//!    mkdir -p /tmp/echo-b
//!    nix develop -c cargo run -p omniput-module-sdk --example echo-module -- \
//!      --recv-dir /tmp/echo-b --echo
//!    ```
//!
//! 3. **Start `echo-module` on PC A (`alice`)** receiving incoming blobs into `/tmp/echo-a`:
//!    ```sh
//!    mkdir -p /tmp/echo-a
//!    nix develop -c cargo run -p omniput-module-sdk --example echo-module -- \
//!      --recv-dir /tmp/echo-a --echo
//!    ```
//!
//! 4. **Verify presence on either PC** (`omniput status` lists `echo (v1)` under
//!    both the local PC and the peer).
//!
//! 5. **Send a file-sized blob from PC A to PC B** (inside PC A's `echo-module`
//!    stdin prompt, e.g. with a 10 MiB test file `dd if=/dev/urandom of=/tmp/10m.bin bs=1M count=10`):
//!    ```text
//!    peers
//!    send-file bob /tmp/10m.bin
//!    ```
//!    Progress percentages print on both sides, and `/tmp/echo-b/recv-<id>.bin`
//!    matches `/tmp/10m.bin` (`sha256sum /tmp/10m.bin /tmp/echo-b/recv-*.bin`).
//!
//! 6. **Send a file-sized blob back from PC B to PC A** (at PC B's prompt):
//!    ```text
//!    send-file alice /tmp/reply-8m.bin
//!    ```
//!    Notice that moving the pointer/keyboard across PCs keeps working smoothly
//!    even during the transfer because core prioritizes input over module traffic;
//!    focus transitions print live as `[focus] ... -> ...`.
//!
//! 7. **Test cancellation / core restart**:
//!    - Run `cancel <transfer_id>` while a large transfer is in flight to cancel it
//!      on either side.
//!    - Restart `omniput-daemon` on one PC while `echo-module` stays running: it emits
//!      `[conn] disconnected` and automatically reconnects and re-registers once
//!      `omniput-daemon` is back.

use std::io::{self, BufRead};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use omniput_module_sdk::{
    BlobOutcome, ConnectionState, IpcEndpoint, MAX_BLOB_BYTES, ModuleClient, ModuleConfigSection,
    ModuleEvent, ModuleHandle, ModuleOptions, ModuleValidationError,
};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EchoConfig {
    #[serde(default = "default_max_bytes")]
    max_bytes: u64,
    #[serde(default)]
    #[allow(dead_code)]
    tag: String,
    #[serde(default)]
    reject: bool,
}

const fn default_max_bytes() -> u64 {
    MAX_BLOB_BYTES as u64
}

fn validate_echo_config(sec: &ModuleConfigSection) -> Vec<ModuleValidationError> {
    if !sec.present {
        return Vec::new();
    }
    let file = sec.primary_source_file().unwrap_or("").to_string();
    let parsed: EchoConfig = match sec.deserialize() {
        Ok(Some(v)) => v,
        Ok(None) => return Vec::new(),
        Err(err) => {
            return vec![ModuleValidationError::new(file, "", err.to_string())];
        }
    };
    let mut errors = Vec::new();
    if parsed.max_bytes == 0 || parsed.max_bytes > MAX_BLOB_BYTES as u64 {
        errors.push(ModuleValidationError::new(
            file.clone(),
            "max_bytes",
            format!(
                "max_bytes must be between 1 and {} bytes (got {})",
                MAX_BLOB_BYTES, parsed.max_bytes
            ),
        ));
    }
    if parsed.reject {
        errors.push(ModuleValidationError::new(
            file,
            "reject",
            "rejected because `reject: true` is set".to_string(),
        ));
    }
    errors
}

fn parse_args() -> Result<(String, Option<IpcEndpoint>, Option<PathBuf>, bool), String> {
    let mut name = "echo".to_string();
    let mut endpoint = None;
    let mut recv_dir = None;
    let mut echo_reply = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--name" => {
                name = args.next().ok_or("--name requires a value")?;
            }
            "--endpoint" => {
                let p = args.next().ok_or("--endpoint requires a value")?;
                endpoint = Some(IpcEndpoint::from_path(PathBuf::from(p)));
            }
            "--recv-dir" => {
                let p = args.next().ok_or("--recv-dir requires a value")?;
                recv_dir = Some(PathBuf::from(p));
            }
            "--echo" => echo_reply = true,
            "--help" | "-h" => {
                return Err(
                    "usage: echo-module [--name <name>] [--endpoint <path>] [--recv-dir <dir>] [--echo]"
                        .to_string(),
                );
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    Ok((name, endpoint, recv_dir, echo_reply))
}

fn resolve_peer_fp(client: &ModuleHandle, target: &str) -> Result<String, String> {
    let peers = client.peers();
    if let Some(p) = peers
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(target) || p.fingerprint.starts_with(target))
    {
        return Ok(p.fingerprint.clone());
    }
    Err(format!(
        "unknown peer `{target}`; run `peers` to list connected peers"
    ))
}

fn main() {
    let (name, endpoint, recv_dir, echo_reply) = match parse_args() {
        Ok(v) => v,
        Err(msg) => {
            eprintln!("{msg}");
            std::process::exit(2);
        }
    };
    if let Some(dir) = &recv_dir
        && let Err(err) = std::fs::create_dir_all(dir)
    {
        eprintln!("failed to create recv-dir {}: {err}", dir.display());
        std::process::exit(1);
    }

    let mut opts = ModuleOptions::new(name, 1).with_validator(validate_echo_config);
    if let Some(ep) = endpoint {
        opts = opts.with_endpoint(ep);
    }

    eprintln!("[echo-module] connecting to omniput-core IPC...");
    let client = match ModuleClient::connect(opts) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("[echo-module] failed to connect/register: {err}");
            std::process::exit(1);
        }
    };

    let stop = Arc::new(AtomicBool::new(false));
    let stdin_client = client.handle();
    let stdin_stop = Arc::clone(&stop);
    let stdin_thread = thread::spawn(move || {
        let stdin = io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else {
                break;
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let parts: Vec<&str> = trimmed.splitn(3, ' ').collect();
            match parts[0] {
                "quit" | "exit" => {
                    stdin_stop.store(true, Ordering::Release);
                    break;
                }
                "peers" => {
                    for p in stdin_client.peers() {
                        let mods: Vec<String> = p
                            .modules
                            .iter()
                            .map(|m| format!("{}(v{})", m.name, m.protocol_version))
                            .collect();
                        println!(
                            "peer={} fp={} connected={} modules=[{}]",
                            p.name,
                            p.fingerprint,
                            p.connected,
                            mods.join(", ")
                        );
                    }
                }
                "msg" if parts.len() == 3 => match resolve_peer_fp(&stdin_client, parts[1]) {
                    Ok(fp) => {
                        if let Err(err) = stdin_client.send_message(&fp, parts[2].as_bytes()) {
                            eprintln!("[err] send_message: {err}");
                        } else {
                            println!("[sent msg] peer={} bytes={}", parts[1], parts[2].len());
                        }
                    }
                    Err(e) => eprintln!("[err] {e}"),
                },
                "send-file" if parts.len() == 3 => match resolve_peer_fp(&stdin_client, parts[1]) {
                    Ok(fp) => match std::fs::read(parts[2]) {
                        Ok(data) => match stdin_client.send_blob(&fp, &data) {
                            Ok(id) => println!(
                                "[blob started] id={id} peer={} bytes={}",
                                parts[1],
                                data.len()
                            ),
                            Err(err) => eprintln!("[err] send_blob: {err}"),
                        },
                        Err(err) => eprintln!("[err] read {}: {err}", parts[2]),
                    },
                    Err(e) => eprintln!("[err] {e}"),
                },
                "cancel" if parts.len() >= 2 => {
                    if let Ok(id) = parts[1].parse::<u64>() {
                        let reason = if parts.len() == 3 {
                            parts[2]
                        } else {
                            "cancelled"
                        };
                        if let Err(err) = stdin_client.cancel_blob(id, reason) {
                            eprintln!("[err] cancel_blob: {err}");
                        }
                    } else {
                        eprintln!("[err] usage: cancel <transfer_id>");
                    }
                }
                _ => {
                    eprintln!(
                        "commands: peers | msg <peer> <text> | send-file <peer> <path> | cancel <id> | quit"
                    );
                }
            }
        }
        stdin_stop.store(true, Ordering::Release);
    });

    while !stop.load(Ordering::Acquire) {
        match client.recv_event_timeout(std::time::Duration::from_millis(100)) {
            Ok(ev) => match ev {
                ModuleEvent::ConnectionState(ConnectionState::Connected {
                    local_name,
                    local_fingerprint,
                }) => {
                    println!("[conn] connected as `{local_name}` ({local_fingerprint})");
                }
                ModuleEvent::ConnectionState(ConnectionState::Disconnected { reason }) => {
                    println!("[conn] disconnected: {reason}; waiting to reconnect...");
                }
                ModuleEvent::ConfigUpdated(cfg) => {
                    let errs = validate_echo_config(&cfg);
                    println!(
                        "[config] gen={} present={} layers={} errors={}",
                        cfg.generation,
                        cfg.present,
                        cfg.layers.len(),
                        errs.len()
                    );
                }
                ModuleEvent::PeerPresence {
                    peer,
                    same_module_present,
                } => {
                    println!(
                        "[presence] {} connected={} same_module={}",
                        peer.name, peer.connected, same_module_present
                    );
                }
                ModuleEvent::FocusChanged {
                    from,
                    to,
                    reason,
                    detail,
                } => {
                    println!(
                        "[focus] {} -> {} reason={reason:?} ({detail})",
                        from.name, to.name
                    );
                }
                ModuleEvent::OutputsChanged(pc) => {
                    println!("[outputs] {}: {} display(s)", pc.pc_name, pc.outputs.len());
                }
                ModuleEvent::LayoutChanged(pcs) => {
                    println!("[layout] {} PC(s)", pcs.len());
                }
                ModuleEvent::MessageReceived {
                    peer_name,
                    peer_fingerprint,
                    payload,
                } => {
                    println!("[msg] from={} bytes={}", peer_name, payload.len());
                    if echo_reply && !payload.starts_with(b"echo:") {
                        let mut reply = b"echo:".to_vec();
                        reply.extend_from_slice(&payload);
                        let _ = client.send_message(&peer_fingerprint, &reply);
                    }
                }
                ModuleEvent::BlobIncoming {
                    transfer_id,
                    peer_name,
                    total_bytes,
                    ..
                } => {
                    println!("[blob in] id={transfer_id} from={peer_name} bytes={total_bytes}");
                }
                ModuleEvent::BlobProgress {
                    transfer_id,
                    is_outbound,
                    bytes_transferred,
                    total_bytes,
                    ..
                } => {
                    let dir = if is_outbound { "out" } else { "in" };
                    println!("[blob {dir}] id={transfer_id} {bytes_transferred}/{total_bytes}");
                }
                ModuleEvent::BlobReceived {
                    transfer_id,
                    peer_name,
                    data,
                    ..
                } => {
                    if let Some(dir) = &recv_dir {
                        let out_path = dir.join(format!("recv-{transfer_id}.bin"));
                        match std::fs::write(&out_path, &data) {
                            Ok(()) => println!(
                                "[blob saved] id={transfer_id} from={peer_name} bytes={} -> {}",
                                data.len(),
                                out_path.display()
                            ),
                            Err(err) => eprintln!(
                                "[blob save err] id={transfer_id} {}: {err}",
                                out_path.display()
                            ),
                        }
                    } else {
                        println!(
                            "[blob received] id={transfer_id} from={peer_name} bytes={}",
                            data.len()
                        );
                    }
                }
                ModuleEvent::BlobFinished {
                    transfer_id,
                    peer_name,
                    is_outbound,
                    outcome,
                    reason,
                    ..
                } => {
                    let dir = if is_outbound { "out" } else { "in" };
                    if outcome == BlobOutcome::Completed {
                        println!("[blob done {dir}] id={transfer_id} peer={peer_name}");
                    } else {
                        println!(
                            "[blob ended {dir}] id={transfer_id} peer={peer_name} outcome={outcome:?} reason={reason}"
                        );
                    }
                }
                ModuleEvent::ValidateConfig { .. } | ModuleEvent::DaemonStopping => {}
            },
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    let _ = stdin_thread;
}
