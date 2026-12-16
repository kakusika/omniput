//! `omniput`: command-line interface for omniput.
//!
//! Runtime control subcommands communicate with the running `omniput-daemon`
//! over local IPC (`omniput.ipc.v1`), keeping the CLI on equal footing with
//! future GUIs and modules. `service` and `update` manage installation,
//! autostart, and binary replacement, and `config check` validates `.ctmt`
//! files offline.

use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::Duration;

use clap::{Args, Parser, Subcommand, ValueEnum};
use omniput_config::{
    ValueOrigin, default_user_config_path, format_pointer_speed_snippet, load_layered_user_config,
    parse_user_config, render_module_section_value, validate_pointer_speed_factor,
};
use omniput_ipc::{IpcClient, IpcEndpoint, IpcError, default_ipc_endpoint};
use omniput_proto::ipc_wire::ipc::{
    AccelVerdict, ConfigLoadState, ConfigValueSource, DuplicateNameWarning, FocusKind, LayoutAxis,
    LayoutRelation, ModuleConfigLayer, ModuleConfigSection, PointerSettingsInfo, ScreenOutputInfo,
    ipc_event,
};

mod service;
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod sys;
mod update;

use service::{DaemonInstallOptions, ServiceCommand, absolutize_cli_path};

const MARKER_MAGIC: [u8; 16] = *b"OMNIPUT_BIN_V1\x00\x01";
const MARKER_KIND_CLI: u8 = b'C';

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
    build_binary_marker(MARKER_KIND_CLI, env!("CARGO_PKG_VERSION").as_bytes());

#[derive(Debug, Parser)]
#[command(
    name = "omniput",
    version,
    about = "Share keyboard, mouse, and sound across PCs"
)]
struct Cli {
    /// Override local IPC socket (Unix) or named pipe (Windows).
    #[arg(long, global = true, value_name = "PATH")]
    ipc: Option<PathBuf>,

    /// Internal relay path for stdout when relaunched elevated on Windows.
    #[arg(long, hide = true, global = true, value_name = "PATH")]
    elevated_stdout: Option<PathBuf>,

    /// Internal relay path for stderr when relaunched elevated on Windows.
    #[arg(long, hide = true, global = true, value_name = "PATH")]
    elevated_stderr: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Install, uninstall, control, or inspect the omniput-daemon autostart service.
    Service {
        #[command(subcommand)]
        command: ServiceCommand,
    },
    /// Update installed omniput binaries (Windows) or show upgrade steps (Linux).
    Update {
        /// Directory containing `omniput.exe`, `omniput-daemon.exe`, and
        /// `omniput-clipboard.exe` (plus `omniput-gui.exe` with `--gui`), or
        /// explicit binary paths (Windows).
        #[arg(value_name = "DIR|FILE")]
        files: Vec<PathBuf>,
        /// Update only `omniput.exe` and `omniput-daemon.exe` (for `--no-clipboard` installs).
        #[arg(long)]
        no_clipboard: bool,
        /// Also include `omniput-gui.exe` in the update (for `--gui` installs).
        #[arg(long)]
        gui: bool,
    },
    /// Show online peers, layout, and where input focus currently is.
    Status,
    /// List trusted peers and peers discovered on the network.
    Peers,
    /// Pair with another PC (`omniput pair accept` or `omniput pair <name|address>`).
    #[command(args_conflicts_with_subcommands = true)]
    Pair(PairArgs),
    /// Switch keyboard and mouse focus to `<pc>`.
    Go {
        /// Target peer PC name or fingerprint.
        pc: String,
    },
    /// Return keyboard and mouse focus to this PC.
    Home,
    /// Arrange screens (`omniput layout <pc> <left-of|right-of|above|below> <anchor>`).
    Layout {
        /// Subject PC name or fingerprint.
        pc: String,
        /// Placement relative to `<anchor>`.
        #[arg(value_enum)]
        relation: CliLayoutRelation,
        /// Anchor PC name or fingerprint.
        anchor: String,
    },
    /// Remove a PC from the trust store and layout.
    Remove {
        /// Peer name or fingerprint to remove.
        pc: String,
    },
    /// Pointer diagnostic commands.
    Pointer {
        #[command(subcommand)]
        command: PointerCommand,
    },
    /// Configuration tools.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
}

#[derive(Debug, Args)]
struct PairArgs {
    #[command(subcommand)]
    subcommand: Option<PairSubcommand>,
    /// Peer name (from mDNS) or `ip:port` address to initiate pairing with.
    #[arg(value_name = "NAME|ADDRESS")]
    target: Option<String>,
}

#[derive(Debug, Subcommand)]
enum PairSubcommand {
    /// Accept incoming pairing requests for 2 minutes (or `--secs`).
    Accept {
        /// Duration in seconds to keep the pairing window open (default 120).
        #[arg(long, default_value_t = 120, value_name = "SECONDS")]
        secs: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CliLayoutRelation {
    #[value(name = "left-of")]
    LeftOf,
    #[value(name = "right-of")]
    RightOf,
    #[value(name = "above")]
    Above,
    #[value(name = "below")]
    Below,
}

impl From<CliLayoutRelation> for LayoutRelation {
    fn from(value: CliLayoutRelation) -> Self {
        match value {
            CliLayoutRelation::LeftOf => Self::LeftOf,
            CliLayoutRelation::RightOf => Self::RightOf,
            CliLayoutRelation::Above => Self::Above,
            CliLayoutRelation::Below => Self::Below,
        }
    }
}

#[derive(Debug, Subcommand)]
enum PointerCommand {
    /// Measure cursor speed (px/count across speed buckets) on `<pc>` while driving it from this PC.
    Measure {
        /// Target peer PC name or fingerprint.
        pc: String,
        /// Measuring window duration in seconds (default 10).
        #[arg(long, default_value_t = 10, value_name = "N")]
        seconds: u32,
    },
    /// Set or reset the pointer speed multiplier for `<pc>` (runtime override, or `--save` to write `config.ctmt`).
    Speed {
        /// Target peer PC name or fingerprint.
        pc: String,
        /// Speed factor in `(0, 20]` (e.g. `1.4`) or `reset` to drop the runtime override.
        #[arg(value_name = "FACTOR|reset", allow_hyphen_values = true)]
        value: String,
        /// Write the change into the daemon's `config.ctmt` (creating it if missing).
        #[arg(long)]
        save: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Validate `.ctmt` configuration files without applying them.
    Check {
        /// Read-only base config layers (repeatable; later layers win).
        #[arg(long = "base-config", value_name = "PATH")]
        base_config: Vec<PathBuf>,
        /// Writable top-layer config.ctmt path (defaults to per-user config.ctmt).
        #[arg(long, value_name = "PATH")]
        config: Option<PathBuf>,
        /// Optional paths to individual `.ctmt` files to validate directly.
        #[arg(value_name = "FILE")]
        files: Vec<PathBuf>,
    },
}

/// Single stdin line-reader channel so prompts never race across multiple
/// `stdin().lock()` readers.
struct StdinLines {
    rx: mpsc::Receiver<String>,
    pending: std::sync::Mutex<std::collections::VecDeque<String>>,
}

impl StdinLines {
    fn spawn() -> Self {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("omniput-cli-stdin".to_string())
            .spawn(move || {
                let stdin = io::stdin();
                for line in stdin.lock().lines().map_while(Result::ok) {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            })
            .expect("spawn stdin reader");
        Self {
            rx,
            pending: std::sync::Mutex::new(std::collections::VecDeque::new()),
        }
    }

    #[cfg(test)]
    fn from_receiver(rx: mpsc::Receiver<String>) -> Self {
        Self {
            rx,
            pending: std::sync::Mutex::new(std::collections::VecDeque::new()),
        }
    }

    fn try_quit(&self) -> bool {
        let mut pending = self.pending.lock().unwrap();
        while let Ok(line) = self.rx.try_recv() {
            if line.trim().eq_ignore_ascii_case("q") {
                return true;
            }
            pending.push_back(line);
        }
        false
    }

    fn prompt_yes_no(&self, prompt: &str, out: &mut dyn Write) -> bool {
        let _ = write!(out, "{prompt} ");
        let _ = out.flush();
        let line = {
            let mut pending = self.pending.lock().unwrap();
            pending.pop_front()
        };
        let line = match line {
            Some(l) => Ok(l),
            None => self.rx.recv(),
        };
        line.is_ok_and(|l| matches!(l.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
    }
}

fn resolve_ipc_endpoint(override_path: Option<PathBuf>) -> Result<IpcEndpoint, String> {
    match override_path {
        Some(p) => Ok(IpcEndpoint::from_path(p)),
        None => default_ipc_endpoint().map_err(|e| e.to_string()),
    }
}

#[allow(dead_code)]
fn needs_windows_elevation(command: &Command) -> bool {
    match command {
        Command::Service { command } => matches!(
            command,
            ServiceCommand::Install(_) | ServiceCommand::Uninstall
        ),
        Command::Update { .. } => true,
        _ => false,
    }
}

#[allow(dead_code)]
fn build_elevated_child_args(
    ipc: Option<&Path>,
    command: &Command,
    stdout_relay: &Path,
    stderr_relay: &Path,
    cwd: Option<&Path>,
) -> Result<Vec<String>, String> {
    let mut args = vec![
        "--elevated-stdout".to_string(),
        stdout_relay.to_string_lossy().into_owned(),
        "--elevated-stderr".to_string(),
        stderr_relay.to_string_lossy().into_owned(),
    ];
    if let Some(ipc_path) = ipc {
        args.push("--ipc".to_string());
        args.push(
            absolutize_cli_path(ipc_path, cwd, true)
                .to_string_lossy()
                .into_owned(),
        );
    }
    match command {
        Command::Service {
            command: ServiceCommand::Install(install_args),
        } => {
            let mut opts = DaemonInstallOptions::from_parts(None, install_args);
            opts.validate_and_absolutize(cwd)?;
            args.push("service".to_string());
            args.push("install".to_string());
            args.extend(opts.to_daemon_args());
            // Install-only flags are not daemon arguments; forward them too.
            if opts.no_clipboard {
                args.push("--no-clipboard".to_string());
            }
            if opts.gui {
                args.push("--gui".to_string());
            }
            if opts.overlay {
                args.push("--overlay".to_string());
            }
            if opts.ref_board {
                args.push("--ref".to_string());
            }
            if opts.drop_mod {
                args.push("--drop".to_string());
            }
        }
        Command::Service {
            command: ServiceCommand::Uninstall,
        } => {
            args.push("service".to_string());
            args.push("uninstall".to_string());
        }
        Command::Update {
            files,
            no_clipboard,
            gui,
        } => {
            args.push("update".to_string());
            if *no_clipboard {
                args.push("--no-clipboard".to_string());
            }
            if *gui {
                args.push("--gui".to_string());
            }
            for f in files {
                args.push(
                    absolutize_cli_path(f, cwd, false)
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
        _ => return Err("command does not support elevated relaunch".to_string()),
    }
    Ok(args)
}

fn run_status(endpoint: &IpcEndpoint, out: &mut dyn Write) -> Result<(), String> {
    let mut client = IpcClient::connect(endpoint).map_err(|e| e.to_string())?;
    let st = client.status().map_err(|e| e.to_string())?;

    let focus_str = match st.focus.as_ref() {
        Some(f) if f.kind == FocusKind::Remote as i32 => {
            format!("remote -> `{}` ({})", f.peer_name, f.peer_fingerprint)
        }
        _ => format!("local (`{}`)", st.local_name),
    };
    let _ = writeln!(
        out,
        "PC         : {} ({})",
        st.local_name, st.local_fingerprint
    );
    let _ = writeln!(out, "Listen     : {}", st.listen_addr);
    let _ = writeln!(out, "Focus      : {focus_str}");
    if !st.group_id.is_empty() {
        let _ = writeln!(out, "Group      : {} ({})", st.group_name, st.group_id);
    }
    if st.pairing_window_open {
        let _ = writeln!(
            out,
            "Pairing    : open ({}s remaining)",
            st.pairing_window_remaining_secs
        );
    } else {
        let _ = writeln!(out, "Pairing    : closed");
    }
    if let Some(cfg) = &st.config {
        match ConfigLoadState::try_from(cfg.state) {
            Ok(ConfigLoadState::Error) => {
                let err_detail = match &cfg.error {
                    Some(err) if err.has_location => {
                        format!(
                            "{}:{}:{}: {}",
                            err.file_path, err.line, err.column, err.message
                        )
                    }
                    Some(err) if !err.file_path.is_empty() => {
                        format!("{}: {}", err.file_path, err.message)
                    }
                    Some(err) => err.message.clone(),
                    None => "invalid configuration".to_string(),
                };
                let _ = writeln!(
                    out,
                    "Config     : error ({err_detail}; keeping previous configuration)"
                );
            }
            _ => {
                if cfg.base_layers.is_empty() {
                    if cfg.file_exists {
                        let _ = writeln!(out, "Config     : loaded ({})", cfg.file_path);
                    } else if !cfg.file_path.is_empty() {
                        let _ = writeln!(
                            out,
                            "Config     : loaded (defaults; {} not present)",
                            cfg.file_path
                        );
                    } else {
                        let _ = writeln!(out, "Config     : loaded (defaults)");
                    }
                } else {
                    let top_desc = if cfg.file_exists {
                        cfg.file_path.clone()
                    } else if !cfg.file_path.is_empty() {
                        format!("{} [not present]", cfg.file_path)
                    } else {
                        "none".to_string()
                    };
                    let base_desc = cfg
                        .base_layers
                        .iter()
                        .map(|b| {
                            if b.file_exists {
                                b.file_path.clone()
                            } else {
                                format!("{} [missing]", b.file_path)
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    let _ = writeln!(
                        out,
                        "Config     : loaded (top: {top_desc}; base: {base_desc})"
                    );
                }
            }
        }
        for entry in &cfg.effective_values {
            let tag =
                format_value_source_tag(entry.source, &entry.source_file, &entry.source_files);
            let _ = writeln!(out, "  {:<21}: {} ({tag})", entry.key, entry.value);
        }
        if !cfg.restart_required.is_empty() {
            let _ = writeln!(out, "Restart req: {}", cfg.restart_required.join(", "));
        }
        for unclaimed in &cfg.unclaimed_modules {
            let _ = writeln!(
                out,
                "Config warn: no module named `{unclaimed}` is connected"
            );
        }
    }
    if let Some(ps) = &st.local_pointer_settings {
        write_pointer_settings_lines("Pointer    :", "  ", ps, out);
    }
    if !st.local_modules.is_empty() {
        let _ = writeln!(out, "Modules ({}):", st.local_modules.len());
        for m in &st.local_modules {
            let _ = writeln!(out, "  - {} (v{})", m.name, m.protocol_version);
            for err in &m.config_errors {
                match (err.file_path.is_empty(), err.key_path.is_empty()) {
                    (true, true) => {
                        let _ = writeln!(out, "    config err: {}", err.message);
                    }
                    (false, true) => {
                        let _ =
                            writeln!(out, "    config err ({}): {}", err.file_path, err.message);
                    }
                    (true, false) => {
                        let _ = writeln!(out, "    config err ({}): {}", err.key_path, err.message);
                    }
                    (false, false) => {
                        let _ = writeln!(
                            out,
                            "    config err ({}: {}): {}",
                            err.file_path, err.key_path, err.message
                        );
                    }
                }
            }
        }
    }

    let _ = writeln!(out, "Peers ({}):", st.peers.len());
    for p in &st.peers {
        let state = if p.connected { "online" } else { "offline" };
        let rtt = if p.has_rtt {
            format!(" rtt={}ms", p.rtt_ms)
        } else {
            String::new()
        };
        let scope = if p.trust_scope == "group" && !p.introduced_by_name.is_empty() {
            format!(" via={}", p.introduced_by_name)
        } else if !p.trust_scope.is_empty() {
            format!(" trust={}", p.trust_scope)
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            "  - {} [{}] addr={} fp={}{}{}",
            p.name, state, p.last_addr, p.fingerprint, scope, rtt
        );
        let factor = if p.pointer_speed_factor > 0.0 {
            p.pointer_speed_factor
        } else {
            1.0
        };
        let source_label =
            factor_source_label(p.pointer_speed_source, &p.pointer_speed_source_file);
        let _ = writeln!(out, "    speed  : {factor:.2}x ({source_label})");
        if p.connected
            && let Some(ps) = &p.pointer_settings
        {
            write_pointer_settings_lines("    pointer:", "      ", ps, out);
        }
        if p.connected && !p.modules.is_empty() {
            let mod_list: Vec<String> = p
                .modules
                .iter()
                .map(|m| format!("{} (v{})", m.name, m.protocol_version))
                .collect();
            let _ = writeln!(out, "    modules: {}", mod_list.join(", "));
        }
    }

    let _ = writeln!(out, "Layout ({}):", st.adjacencies.len());
    for adj in &st.adjacencies {
        let rel = if adj.axis == LayoutAxis::Vertical as i32 {
            "above"
        } else {
            "left-of"
        };
        let _ = writeln!(out, "  - {} {rel} {}", adj.first, adj.second);
    }
    if !st.notices.is_empty() {
        let _ = writeln!(out, "Notices ({}):", st.notices.len());
        for n in &st.notices {
            let _ = writeln!(out, "  - {}", n.message);
        }
    }
    write_duplicate_warnings(&st.duplicate_warnings, out);
    Ok(())
}

fn write_duplicate_warnings(warnings: &[DuplicateNameWarning], out: &mut dyn Write) {
    for w in warnings {
        let _ = writeln!(
            out,
            "WARNING: duplicate PC name `{}` ({} members):",
            w.name,
            w.members.len()
        );
        let mut offline_remote = Vec::new();
        let mut all_remote = Vec::new();
        for m in &w.members {
            let state = match (m.online, m.is_local) {
                (true, true) => "online, this PC",
                (true, false) => "online",
                (false, _) => "offline",
            };
            let addr = if m.last_addr.is_empty() {
                String::new()
            } else {
                format!(" addr={}", m.last_addr)
            };
            let _ = writeln!(
                out,
                "  - {} [{}] fp={}{}",
                m.name, state, m.fingerprint, addr
            );
            if !m.is_local {
                all_remote.push(m.fingerprint.as_str());
                if !m.online {
                    offline_remote.push(m.fingerprint.as_str());
                }
            }
        }
        if !offline_remote.is_empty() {
            let _ = writeln!(out, "  Remove the stale entry with:");
            for fp in offline_remote {
                let _ = writeln!(out, "    omniput remove {fp}");
            }
        } else if !all_remote.is_empty() {
            let _ = writeln!(
                out,
                "  Rename one PC in its config.ctmt, or remove one with:"
            );
            for fp in all_remote {
                let _ = writeln!(out, "    omniput remove {fp}");
            }
        }
    }
}

fn run_peers(endpoint: &IpcEndpoint, out: &mut dyn Write) -> Result<(), String> {
    let mut client = IpcClient::connect(endpoint).map_err(|e| e.to_string())?;
    let resp = client.list_peers().map_err(|e| e.to_string())?;

    let _ = writeln!(out, "Trusted peers ({}):", resp.trusted.len());
    for p in &resp.trusted {
        let state = if p.connected { "connected" } else { "offline" };
        let _ = writeln!(
            out,
            "  - {} ({state}, addr={}, fp={})",
            p.name, p.last_addr, p.fingerprint
        );
    }

    let _ = writeln!(out, "Discovered LAN peers ({}):", resp.discovered.len());
    for d in &resp.discovered {
        let tag = if d.trusted { "trusted" } else { "unpaired" };
        let _ = writeln!(
            out,
            "  - {} [{tag}] addr={} fp={}",
            d.name, d.addr, d.fingerprint
        );
    }
    write_duplicate_warnings(&resp.duplicate_warnings, out);
    Ok(())
}

enum PairingMode {
    Accept { secs: u32 },
    Initiate { target: String },
}

fn run_pairing_session(
    endpoint: &IpcEndpoint,
    mode: PairingMode,
    stdin_lines: &StdinLines,
    out: &mut dyn Write,
) -> Result<(), String> {
    let sub = IpcClient::connect(endpoint)
        .map_err(|e| e.to_string())?
        .subscribe()
        .map_err(|e| e.to_string())?;

    let mut expected_pairing_id: Option<u64> = None;

    match mode {
        PairingMode::Accept { secs } => {
            sub.accept_pairing(secs).map_err(|e| e.to_string())?;
            let _ = writeln!(
                out,
                "Pairing window open for {secs}s. Waiting for peer (type `q` + Enter to stop)..."
            );
        }
        PairingMode::Initiate { target } => {
            let sp = sub.start_pairing(target).map_err(|e| e.to_string())?;
            expected_pairing_id = Some(sp.pairing_id);
            let _ = writeln!(out, "Initiating pairing with {}...", sp.target_addr);
        }
    }

    loop {
        if stdin_lines.try_quit() {
            let _ = writeln!(out, "Pairing cancelled.");
            return Ok(());
        }
        match sub.recv_event_timeout(Duration::from_millis(50)) {
            Ok(Some(ev)) => match ev.kind {
                Some(ipc_event::Kind::PairingRequested(req)) => {
                    if let Some(exp) = expected_pairing_id
                        && req.pairing_id != exp
                    {
                        continue;
                    }
                    expected_pairing_id = Some(req.pairing_id);
                    let _ = writeln!(
                        out,
                        "\nPairing request with `{}` ({}, fp={})",
                        req.peer_name, req.addr, req.peer_fingerprint
                    );
                    for r in &req.replaces {
                        let state = if r.online { "online" } else { "offline" };
                        let _ = writeln!(
                            out,
                            "WARNING: Confirming will replace existing member `{}` ({}, {state}) across the group.",
                            r.name, r.fingerprint
                        );
                    }
                    let _ = writeln!(out, "Verification code: {}", req.code);
                    let accept = stdin_lines
                        .prompt_yes_no("Does the code match on the other screen? [y/N]:", out);
                    sub.respond_pairing(req.pairing_id, accept)
                        .map_err(|e| e.to_string())?;
                    if !accept {
                        let _ = writeln!(out, "Pairing rejected.");
                        return Err("pairing rejected locally".to_string());
                    }
                }
                Some(ipc_event::Kind::PairingSucceeded(ok)) => {
                    if let Some(exp) = expected_pairing_id
                        && ok.pairing_id != exp
                    {
                        continue;
                    }
                    let _ = writeln!(
                        out,
                        "Paired with `{}` ({}, fp={}).",
                        ok.peer_name, ok.addr, ok.peer_fingerprint
                    );
                    return Ok(());
                }
                Some(ipc_event::Kind::PairingFailed(fail)) => {
                    if let Some(exp) = expected_pairing_id
                        && fail.has_pairing_id
                        && fail.pairing_id != exp
                    {
                        continue;
                    }
                    return Err(format!("pairing failed ({}): {}", fail.addr, fail.reason));
                }
                Some(ipc_event::Kind::DaemonStopping(_)) => {
                    return Err("daemon stopped during pairing".to_string());
                }
                _ => {}
            },
            Ok(None) => {}
            Err(err) => return Err(err.to_string()),
        }
    }
}

fn run_go(endpoint: &IpcEndpoint, pc: String, out: &mut dyn Write) -> Result<(), String> {
    let mut client = IpcClient::connect(endpoint).map_err(|e| e.to_string())?;
    client.go_peer(&pc).map_err(|e| e.to_string())?;
    let _ = writeln!(out, "Focus switched to `{pc}`.");
    Ok(())
}

fn run_home(endpoint: &IpcEndpoint, out: &mut dyn Write) -> Result<(), String> {
    let mut client = IpcClient::connect(endpoint).map_err(|e| e.to_string())?;
    client.go_home().map_err(|e| e.to_string())?;
    let _ = writeln!(out, "Focus returned home.");
    Ok(())
}

fn run_layout(
    endpoint: &IpcEndpoint,
    pc: String,
    relation: CliLayoutRelation,
    anchor: String,
    out: &mut dyn Write,
) -> Result<(), String> {
    let mut client = IpcClient::connect(endpoint).map_err(|e| e.to_string())?;
    let rel: LayoutRelation = relation.into();
    let resp = client
        .set_layout(pc, rel, anchor)
        .map_err(|e| e.to_string())?;
    let _ = writeln!(out, "Layout updated ({} link(s)):", resp.adjacencies.len());
    for adj in &resp.adjacencies {
        let rel_s = if adj.axis == LayoutAxis::Vertical as i32 {
            "above"
        } else {
            "left-of"
        };
        let _ = writeln!(out, "  - {} {rel_s} {}", adj.first, adj.second);
    }
    Ok(())
}

fn run_remove(endpoint: &IpcEndpoint, pc: String, out: &mut dyn Write) -> Result<(), String> {
    let mut client = IpcClient::connect(endpoint).map_err(|e| e.to_string())?;
    client.remove_peer(&pc).map_err(|e| e.to_string())?;
    let _ = writeln!(out, "Removed `{pc}`.");
    Ok(())
}

fn format_pointer_summary(ps: &PointerSettingsInfo) -> String {
    if let Some(win) = &ps.windows {
        return format!(
            "windows speed={}/20 enhance_pointer_precision={} (thresholds={}/{})",
            win.speed,
            if win.enhance_pointer_precision {
                "on"
            } else {
                "off"
            },
            win.threshold1,
            win.threshold2
        );
    }
    if let Some(hypr) = &ps.hyprland {
        let sens = if hypr.sensitivity_set {
            format!("{:.3}", hypr.sensitivity)
        } else {
            "unset".to_string()
        };
        let prof = if hypr.accel_profile_set && !hypr.accel_profile.is_empty() {
            hypr.accel_profile.clone()
        } else {
            "default".to_string()
        };
        return format!("hyprland input:sensitivity={sens} input:accel_profile={prof}");
    }
    if ps.os.is_empty() {
        "unknown".to_string()
    } else {
        ps.os.clone()
    }
}

fn format_outputs_inline(outputs: &[ScreenOutputInfo]) -> String {
    outputs
        .iter()
        .map(|o| {
            let pri = if o.primary { "*" } else { "" };
            format!(
                "{}{} {}x{}@({},{}) scale={:.2} dpi={}",
                o.name, pri, o.width, o.height, o.x, o.y, o.scale, o.dpi
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn write_pointer_settings_lines(
    label: &str,
    indent: &str,
    ps: &PointerSettingsInfo,
    out: &mut dyn Write,
) {
    let summary = format_pointer_summary(ps);
    let _ = writeln!(out, "{label} {summary}");
    if let Some(hypr) = &ps.hyprland {
        for dev in &hypr.devices {
            let mut parts = Vec::new();
            if dev.has_default_speed {
                parts.push(format!("defaultSpeed={:.3}", dev.default_speed));
            }
            if dev.sensitivity_set {
                parts.push(format!("sensitivity={:.3}", dev.sensitivity));
            }
            if dev.accel_profile_set && !dev.accel_profile.is_empty() {
                parts.push(format!("accel_profile={}", dev.accel_profile));
            }
            if !parts.is_empty() {
                let _ = writeln!(out, "{indent}device `{}`: {}", dev.name, parts.join(" "));
            }
        }
    }
    if !ps.outputs.is_empty() {
        let _ = writeln!(
            out,
            "{indent}outputs: {}",
            format_outputs_inline(&ps.outputs)
        );
    }
}

fn factor_source_label(raw: i32, source_file: &str) -> String {
    match ConfigValueSource::try_from(raw) {
        Ok(ConfigValueSource::Config) => "config".to_string(),
        Ok(ConfigValueSource::Runtime) => "runtime".to_string(),
        Ok(ConfigValueSource::Base) => {
            if source_file.is_empty() {
                "base".to_string()
            } else {
                format!("base: {source_file}")
            }
        }
        _ => "default".to_string(),
    }
}

fn format_value_source_tag(raw: i32, source_file: &str, source_files: &[String]) -> String {
    match ConfigValueSource::try_from(raw) {
        Ok(ConfigValueSource::Runtime) => "runtime".to_string(),
        Ok(ConfigValueSource::Config) => {
            if source_files.len() > 1 {
                format!("config + base: {}", source_files.join(", "))
            } else {
                "config".to_string()
            }
        }
        Ok(ConfigValueSource::Base) => {
            if source_files.len() > 1 {
                format!("base: {}", source_files.join(", "))
            } else if !source_file.is_empty() {
                format!("base: {source_file}")
            } else {
                "base".to_string()
            }
        }
        _ => "default".to_string(),
    }
}

fn run_pointer_speed(
    endpoint: &IpcEndpoint,
    pc: String,
    value: String,
    save: bool,
    out: &mut dyn Write,
) -> Result<(), String> {
    let trimmed = value.trim();
    let requested_factor = if trimmed.eq_ignore_ascii_case("reset") {
        None
    } else {
        let factor = trimmed.parse::<f64>().map_err(|_| {
            format!("invalid factor `{trimmed}` (expected a positive number or `reset`)")
        })?;
        validate_pointer_speed_factor(factor)?;
        Some(factor)
    };

    let mut client = IpcClient::connect(endpoint).map_err(|e| e.to_string())?;
    let resp = client
        .set_pointer_speed(&pc, requested_factor, save)
        .map_err(|e| e.to_string())?;

    let source = factor_source_label(resp.source, &resp.source_file);
    if requested_factor.is_some() {
        if resp.saved {
            let _ = writeln!(
                out,
                "Pointer speed factor for `{}` set to {:.2}x and saved to `{}` (source: {source}).",
                resp.peer_name, resp.effective_factor, resp.saved_path
            );
        } else {
            let _ = writeln!(
                out,
                "Runtime pointer speed factor for `{}` set to {:.2}x (in memory only; lost on restart).",
                resp.peer_name, resp.effective_factor
            );
            let _ = writeln!(
                out,
                "Pass `--save` to write it to config.ctmt, or add this snippet manually:\n"
            );
            let snippet = format_pointer_speed_snippet(&resp.peer_name, resp.effective_factor);
            let _ = writeln!(out, "{snippet}");
        }
    } else if resp.saved {
        let _ = writeln!(
            out,
            "Removed pointer speed entry for `{}` from `{}` (now {:.2}x from {source}).",
            resp.peer_name, resp.saved_path, resp.effective_factor
        );
    } else {
        let _ = writeln!(
            out,
            "Cleared runtime pointer speed override for `{}` (now {:.2}x from {source}; pass `--save` to remove any entry from config.ctmt).",
            resp.peer_name, resp.effective_factor
        );
    }
    Ok(())
}

fn run_pointer_measure(
    endpoint: &IpcEndpoint,
    pc: String,
    seconds: u32,
    out: &mut dyn Write,
) -> Result<(), String> {
    if seconds == 0 {
        return Err("--seconds must be at least 1".to_string());
    }
    let mut client = IpcClient::connect(endpoint).map_err(|e| e.to_string())?;
    let _ = writeln!(
        out,
        "Measuring pointer on `{pc}` for {seconds}s — drive `{pc}` from this PC at both slow and fast speeds..."
    );
    let _ = out.flush();

    let resp = client
        .measure_pointer(&pc, seconds)
        .map_err(|e| e.to_string())?;

    let _ = writeln!(
        out,
        "Peer       : {} ({})",
        resp.peer_name, resp.peer_fingerprint
    );
    let _ = writeln!(out, "Duration   : {} ms", resp.duration_ms);
    let _ = writeln!(
        out,
        "Samples    : {} valid ({} edge-clamped excluded)",
        resp.total_samples, resp.excluded_clamped_samples
    );
    if let Some(ps) = &resp.pointer_settings {
        write_pointer_settings_lines("OS Settings:", "  ", ps, out);
    }
    let _ = writeln!(out, "Outputs ({}):", resp.outputs.len());
    for o in &resp.outputs {
        let pri = if o.primary { " [primary]" } else { "" };
        let _ = writeln!(
            out,
            "  - {}: {}x{} at ({}, {}) scale={:.2} dpi={}{}",
            o.name, o.width, o.height, o.x, o.y, o.scale, o.dpi, pri
        );
    }
    let _ = writeln!(out, "Speed buckets (counts/ms):");
    for b in &resp.buckets {
        let x_str = if b.has_x_ratio {
            format!("{:.3}", b.x_px_per_count)
        } else {
            "-".to_string()
        };
        let y_str = if b.has_y_ratio {
            format!("{:.3}", b.y_px_per_count)
        } else {
            "-".to_string()
        };
        let all_str = if b.has_overall_ratio {
            format!("{:.3}", b.overall_px_per_count)
        } else {
            "-".to_string()
        };
        let _ = writeln!(
            out,
            "  - {:<18} samples={:<4} (x={}, y={})  x={:<7} y={:<7} overall={} px/count",
            b.label, b.sample_count, b.x_samples, b.y_samples, x_str, y_str, all_str
        );
    }

    let tol_pct = (resp.tolerance_ratio * 100.0).round();
    let slow_s = if resp.has_slow_ratio {
        format!("{:.3}", resp.slow_px_per_count)
    } else {
        "n/a".to_string()
    };
    let fast_s = if resp.has_fast_ratio {
        format!("{:.3}", resp.fast_px_per_count)
    } else {
        "n/a".to_string()
    };

    match AccelVerdict::try_from(resp.verdict) {
        Ok(AccelVerdict::NoAcceleration) => {
            let _ = writeln!(
                out,
                "Verdict    : no acceleration (flat within +/-{tol_pct:.0}% across speed buckets; slow={slow_s}, fast={fast_s} px/count)"
            );
        }
        Ok(AccelVerdict::AccelerationApplied) => {
            let _ = writeln!(
                out,
                "Verdict    : acceleration applied (slow={slow_s} px/count, fast={fast_s} px/count; tolerance +/-{tol_pct:.0}%)"
            );
        }
        _ => {
            let _ = writeln!(
                out,
                "Verdict    : insufficient data (move the cursor at both slow and fast speeds across at least two speed buckets)"
            );
        }
    }
    Ok(())
}

fn check_single_file(
    path: &Path,
    out: &mut dyn Write,
    err_out: &mut dyn Write,
) -> (bool, Vec<ModuleConfigSection>) {
    let src = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(io_err) => {
            let _ = writeln!(err_out, "{}: {io_err}", path.display());
            return (false, Vec::new());
        }
    };

    // Disambiguate rule files before parsing as user config: a rule definition
    // (e.g. `caps: (when: ..., do: ...)`) has a top-level identifier valid as
    // a module name too.
    if let Ok(ruleset) = omniput_config::check_str(Some(path), &src)
        && !ruleset.rules.is_empty()
    {
        let _ = writeln!(
            out,
            "{}: ok ({} rule(s))",
            path.display(),
            ruleset.rules.len()
        );
        return (true, Vec::new());
    }

    if let Ok(cfg) = parse_user_config(Some(path), &src) {
        let _ = writeln!(
            out,
            "{}: ok (user config, device_name={})",
            path.display(),
            cfg.effective_device_name()
        );
        let mut all_ok = true;
        for rule_path in cfg.resolved_rule_files(path) {
            if !check_rule_file(&rule_path, out, err_out) {
                all_ok = false;
            }
        }
        let sections = cfg
            .modules
            .iter()
            .map(|(name, val)| {
                let ctmt = render_module_section_value(name, val);
                ModuleConfigSection {
                    module_name: name.clone(),
                    present: true,
                    merged_ctmt: ctmt.clone(),
                    layers: vec![ModuleConfigLayer {
                        source: ConfigValueSource::Config as i32,
                        file_path: path.display().to_string(),
                        ctmt,
                    }],
                }
            })
            .collect();
        return (all_ok, sections);
    }

    (check_rule_file(path, out, err_out), Vec::new())
}

fn check_rule_file(path: &Path, out: &mut dyn Write, err_out: &mut dyn Write) -> bool {
    match fs::read_to_string(path) {
        Ok(src) => match omniput_config::check_str(Some(path), &src) {
            Ok(ruleset) => {
                let _ = writeln!(
                    out,
                    "{}: ok ({} rule(s))",
                    path.display(),
                    ruleset.rules.len()
                );
                true
            }
            Err(err) => {
                let _ = writeln!(err_out, "{err}");
                false
            }
        },
        Err(io_err) => {
            let _ = writeln!(err_out, "{}: {io_err}", path.display());
            false
        }
    }
}

fn validate_module_sections_with_daemon(
    sections: Vec<ModuleConfigSection>,
    endpoint: Option<&IpcEndpoint>,
    out: &mut dyn Write,
    err_out: &mut dyn Write,
) -> bool {
    if sections.is_empty() {
        return true;
    }
    let Some(ep) = endpoint else {
        return true;
    };
    let mut client = match IpcClient::connect(ep) {
        Ok(c) => c,
        Err(IpcError::Io(_)) | Err(IpcError::Disconnected) => {
            for s in &sections {
                let _ = writeln!(
                    out,
                    "warning: daemon is not running; skipped module validation for `{}` (no module named `{}` is connected)",
                    s.module_name, s.module_name
                );
            }
            return true;
        }
        Err(err) => {
            let _ = writeln!(err_out, "error validating module configs: {err}");
            return false;
        }
    };

    let resp = match client.check_module_configs(sections) {
        Ok(r) => r,
        Err(err) => {
            let _ = writeln!(err_out, "error validating module configs: {err}");
            return false;
        }
    };

    for unclaimed in &resp.unclaimed_sections {
        let _ = writeln!(
            out,
            "warning: module section `{unclaimed}`: no module named `{unclaimed}` is connected"
        );
    }

    let mut all_ok = true;
    for report in &resp.reports {
        if report.errors.is_empty() {
            let _ = writeln!(out, "module `{}`: ok", report.module_name);
        } else {
            all_ok = false;
            for err in &report.errors {
                match (err.file_path.is_empty(), err.key_path.is_empty()) {
                    (true, true) => {
                        let _ =
                            writeln!(err_out, "module `{}`: {}", report.module_name, err.message);
                    }
                    (false, true) => {
                        let _ = writeln!(
                            err_out,
                            "{}: module `{}`: {}",
                            err.file_path, report.module_name, err.message
                        );
                    }
                    (true, false) => {
                        let _ = writeln!(
                            err_out,
                            "module `{}` ({}): {}",
                            report.module_name, err.key_path, err.message
                        );
                    }
                    (false, false) => {
                        let _ = writeln!(
                            err_out,
                            "{}: {} ({}): {}",
                            err.file_path, report.module_name, err.key_path, err.message
                        );
                    }
                }
            }
        }
    }
    all_ok
}

#[allow(dead_code)]
fn check_files(
    base_configs: &[PathBuf],
    top_config: Option<&Path>,
    files: &[PathBuf],
    out: &mut dyn Write,
    err_out: &mut dyn Write,
) -> bool {
    check_files_with_endpoint(base_configs, top_config, files, None, out, err_out)
}

fn check_files_with_endpoint(
    base_configs: &[PathBuf],
    top_config: Option<&Path>,
    files: &[PathBuf],
    endpoint: Option<&IpcEndpoint>,
    out: &mut dyn Write,
    err_out: &mut dyn Write,
) -> bool {
    if files.is_empty() {
        let resolved_top = match top_config {
            Some(p) => p.to_path_buf(),
            None => match default_user_config_path() {
                Ok(p) => p,
                Err(err) => {
                    let _ = writeln!(err_out, "{err}");
                    return false;
                }
            },
        };
        if base_configs.is_empty() && !resolved_top.exists() {
            let _ = writeln!(
                out,
                "{}: not present (using built-in defaults)",
                resolved_top.display()
            );
            return true;
        }
        match load_layered_user_config(base_configs, Some(&resolved_top)) {
            Ok(merged) => {
                for base in base_configs {
                    let _ = writeln!(out, "{}: ok (base layer)", base.display());
                }
                if resolved_top.exists() {
                    let _ = writeln!(out, "{}: ok (top config)", resolved_top.display());
                } else {
                    let _ = writeln!(
                        out,
                        "{}: not present (top layer empty)",
                        resolved_top.display()
                    );
                }
                let _ = writeln!(
                    out,
                    "merged: ok (device_name={})",
                    merged.config.effective_device_name()
                );
                let mut all_ok = true;
                for rule_path in &merged.config.rule_files {
                    if !check_rule_file(rule_path, out, err_out) {
                        all_ok = false;
                    }
                }
                let sections: Vec<ModuleConfigSection> = merged
                    .config
                    .modules
                    .iter()
                    .map(|(name, val)| {
                        let layers = merged
                            .provenance
                            .modules
                            .get(name)
                            .map(|ls| {
                                ls.iter()
                                    .map(|l| {
                                        let (source, file_path) = match &l.origin {
                                            ValueOrigin::Default => {
                                                (ConfigValueSource::Default, String::new())
                                            }
                                            ValueOrigin::Base(p) => {
                                                (ConfigValueSource::Base, p.display().to_string())
                                            }
                                            ValueOrigin::Top(Some(p)) => {
                                                (ConfigValueSource::Config, p.display().to_string())
                                            }
                                            ValueOrigin::Top(None) => (
                                                ConfigValueSource::Config,
                                                resolved_top.display().to_string(),
                                            ),
                                        };
                                        ModuleConfigLayer {
                                            source: source as i32,
                                            file_path,
                                            ctmt: render_module_section_value(name, &l.value),
                                        }
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        ModuleConfigSection {
                            module_name: name.clone(),
                            present: true,
                            merged_ctmt: render_module_section_value(name, val),
                            layers,
                        }
                    })
                    .collect();
                if !validate_module_sections_with_daemon(sections, endpoint, out, err_out) {
                    all_ok = false;
                }
                return all_ok;
            }
            Err(err) => {
                let _ = writeln!(err_out, "{err}");
                return false;
            }
        }
    }

    let mut all_ok = true;
    let mut sections = Vec::new();
    for path in files {
        let (ok, mut file_secs) = check_single_file(path, out, err_out);
        if !ok {
            all_ok = false;
        }
        sections.append(&mut file_secs);
    }
    if !validate_module_sections_with_daemon(sections, endpoint, out, err_out) {
        all_ok = false;
    }
    all_ok
}

#[cfg(target_os = "windows")]
fn maybe_run_elevated_windows(
    cli: &Cli,
    out: &mut dyn Write,
    err_out: &mut dyn Write,
) -> Option<ExitCode> {
    if !needs_windows_elevation(&cli.command) {
        return None;
    }

    // Validate local inputs before triggering a UAC prompt so obvious mistakes
    // fail fast without elevating.
    match &cli.command {
        Command::Update {
            files,
            no_clipboard,
            gui,
        } => {
            if let Err(msg) = update::resolve_update_bundle(files, *no_clipboard, *gui) {
                let _ = writeln!(err_out, "error: {msg}");
                return Some(ExitCode::FAILURE);
            }
        }
        Command::Service {
            command: ServiceCommand::Install(install_args),
        } => {
            let mut opts = DaemonInstallOptions::from_parts(cli.ipc.clone(), install_args);
            if let Err(msg) = opts.validate_and_absolutize(None) {
                let _ = writeln!(err_out, "error: {msg}");
                return Some(ExitCode::FAILURE);
            }
        }
        _ => {}
    }

    let is_elevated = match sys::is_process_elevated() {
        Ok(v) => v,
        Err(err) => {
            let _ = writeln!(err_out, "error: failed to query elevation state: {err}");
            return Some(ExitCode::FAILURE);
        }
    };
    if is_elevated {
        return None;
    }
    if cli.elevated_stdout.is_some() || cli.elevated_stderr.is_some() {
        let _ = writeln!(
            err_out,
            "error: process is not elevated inside elevated relay invocation"
        );
        return Some(ExitCode::FAILURE);
    }

    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(err) => {
            let _ = writeln!(err_out, "error: cannot locate current executable: {err}");
            return Some(ExitCode::FAILURE);
        }
    };
    let cwd = std::env::current_dir().ok();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let tmp_dir = std::env::temp_dir();
    let out_relay = tmp_dir.join(format!("omniput-uac-{pid}-{nanos}.out"));
    let err_relay = tmp_dir.join(format!("omniput-uac-{pid}-{nanos}.err"));

    let child_args = match build_elevated_child_args(
        cli.ipc.as_deref(),
        &cli.command,
        &out_relay,
        &err_relay,
        cwd.as_deref(),
    ) {
        Ok(a) => a,
        Err(msg) => {
            let _ = writeln!(err_out, "error: {msg}");
            return Some(ExitCode::FAILURE);
        }
    };
    let params = service::format_windows_command_line(&child_args);

    let res = sys::run_elevated_and_wait(&exe, &params, cwd.as_deref());
    if let Ok(bytes) = fs::read(&out_relay) {
        let _ = out.write_all(&bytes);
        let _ = out.flush();
    }
    if let Ok(bytes) = fs::read(&err_relay) {
        let _ = err_out.write_all(&bytes);
        let _ = err_out.flush();
    }
    let _ = fs::remove_file(&out_relay);
    let _ = fs::remove_file(&err_relay);

    match res {
        Ok(0) => Some(ExitCode::SUCCESS),
        Ok(code) => {
            let byte = (code & 0xff) as u8;
            Some(ExitCode::from(if byte == 0 { 1 } else { byte }))
        }
        Err(err) => {
            let _ = writeln!(err_out, "error: {err}");
            Some(ExitCode::FAILURE)
        }
    }
}

fn dispatch_cli(cli: Cli, out: &mut dyn Write, err_out: &mut dyn Write) -> ExitCode {
    #[cfg(target_os = "windows")]
    if let Some(code) = maybe_run_elevated_windows(&cli, out, err_out) {
        return code;
    }

    let res: Result<(), String> = match cli.command {
        Command::Config {
            command:
                ConfigCommand::Check {
                    base_config,
                    config,
                    files,
                },
        } => {
            let ep = resolve_ipc_endpoint(cli.ipc.clone()).ok();
            return if check_files_with_endpoint(
                &base_config,
                config.as_deref(),
                &files,
                ep.as_ref(),
                out,
                err_out,
            ) {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        other => match resolve_ipc_endpoint(cli.ipc.clone()) {
            Err(e) => Err(e),
            Ok(ep) => match other {
                Command::Service { command } => {
                    service::run_service_command(command, cli.ipc, &ep, out)
                }
                Command::Update {
                    files,
                    no_clipboard,
                    gui,
                } => update::run_update_command(files, no_clipboard, gui, &ep, out),
                Command::Status => run_status(&ep, out),
                Command::Peers => run_peers(&ep, out),
                Command::Pair(pair) => {
                    let stdin_lines = StdinLines::spawn();
                    match (pair.subcommand, pair.target) {
                        (Some(PairSubcommand::Accept { secs }), None) => run_pairing_session(
                            &ep,
                            PairingMode::Accept { secs },
                            &stdin_lines,
                            out,
                        ),
                        (None, Some(target)) => run_pairing_session(
                            &ep,
                            PairingMode::Initiate { target },
                            &stdin_lines,
                            out,
                        ),
                        _ => Err(
                            "specify either `omniput pair accept` or `omniput pair <name|address>`"
                                .to_string(),
                        ),
                    }
                }
                Command::Go { pc } => run_go(&ep, pc, out),
                Command::Home => run_home(&ep, out),
                Command::Layout {
                    pc,
                    relation,
                    anchor,
                } => run_layout(&ep, pc, relation, anchor, out),
                Command::Remove { pc } => run_remove(&ep, pc, out),
                Command::Pointer {
                    command: PointerCommand::Measure { pc, seconds },
                } => run_pointer_measure(&ep, pc, seconds, out),
                Command::Pointer {
                    command: PointerCommand::Speed { pc, value, save },
                } => run_pointer_speed(&ep, pc, value, save, out),
                Command::Config { .. } => unreachable!(),
            },
        },
    };

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            let _ = writeln!(err_out, "error: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    std::hint::black_box(&OMNIPUT_BINARY_MARKER);
    let cli = Cli::parse();

    if cli.elevated_stdout.is_some() || cli.elevated_stderr.is_some() {
        let out_path = cli.elevated_stdout.clone();
        let err_path = cli.elevated_stderr.clone();
        let mut out_buf = Vec::new();
        let mut err_buf = Vec::new();
        let code = dispatch_cli(cli, &mut out_buf, &mut err_buf);
        if let Some(p) = out_path {
            let _ = fs::write(p, &out_buf);
        }
        if let Some(p) = err_path {
            let _ = fs::write(p, &err_buf);
        }
        return code;
    }

    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    dispatch_cli(cli, &mut stdout, &mut stderr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::ops::ControlFlow;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use omniput_backend::{
        CaptureBackend, CaptureSession, Edge, EdgeHit, EdgeMonitor, EmitBackend, GrabGuard,
        GrabRelease,
    };
    use omniput_core::{CoreDaemon, DaemonConfig};
    use omniput_net::{NetConfig, TimingConfig};
    use omniput_proto::Event;

    fn unique_temp_path(suffix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("omniput-test-{nanos}-{suffix}.ctmt"))
    }

    #[test]
    fn cli_parses_all_architecture_subcommands() {
        // `omniput daemon` was removed (now a separate `omniput-daemon` binary).
        assert!(Cli::try_parse_from(["omniput", "daemon"]).is_err());

        assert!(matches!(
            Cli::try_parse_from(["omniput", "service", "install", "--name", "desktop", "--no-mdns"])
                .unwrap()
                .command,
            Command::Service {
                command: ServiceCommand::Install(ref args)
            } if args.name.as_deref() == Some("desktop") && args.no_mdns
        ));
        assert!(matches!(
            Cli::try_parse_from(["omniput", "service", "uninstall"])
                .unwrap()
                .command,
            Command::Service {
                command: ServiceCommand::Uninstall
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["omniput", "service", "start"])
                .unwrap()
                .command,
            Command::Service {
                command: ServiceCommand::Start
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["omniput", "service", "stop"])
                .unwrap()
                .command,
            Command::Service {
                command: ServiceCommand::Stop
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["omniput", "service", "restart"])
                .unwrap()
                .command,
            Command::Service {
                command: ServiceCommand::Restart
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["omniput", "service", "status"])
                .unwrap()
                .command,
            Command::Service {
                command: ServiceCommand::Status
            }
        ));
        assert!(matches!(
            Cli::try_parse_from([
                "omniput",
                "update",
                "omniput.exe",
                "omniput-daemon.exe",
                "omniput-clipboard.exe",
            ])
            .unwrap()
            .command,
            Command::Update {
                ref files,
                no_clipboard: false,
                gui: false,
            } if files.len() == 3
        ));
        assert!(matches!(
            Cli::try_parse_from(["omniput", "update", "C:\\dist"])
                .unwrap()
                .command,
            Command::Update {
                ref files,
                no_clipboard: false,
                gui: false,
            } if files.len() == 1
        ));
        assert!(matches!(
            Cli::try_parse_from([
                "omniput",
                "update",
                "--no-clipboard",
                "omniput.exe",
                "omniput-daemon.exe",
            ])
            .unwrap()
            .command,
            Command::Update {
                ref files,
                no_clipboard: true,
                gui: false,
            } if files.len() == 2
        ));
        assert!(matches!(
            Cli::try_parse_from(["omniput", "update", "--gui", "C:\\dist"])
                .unwrap()
                .command,
            Command::Update {
                ref files,
                no_clipboard: false,
                gui: true,
            } if files.len() == 1
        ));
        assert!(matches!(
            Cli::try_parse_from(["omniput", "status"]).unwrap().command,
            Command::Status
        ));
        assert!(matches!(
            Cli::try_parse_from(["omniput", "peers"]).unwrap().command,
            Command::Peers
        ));
        let pair_acc = Cli::try_parse_from(["omniput", "pair", "accept"]).unwrap();
        assert!(matches!(
            pair_acc.command,
            Command::Pair(PairArgs {
                subcommand: Some(PairSubcommand::Accept { secs: 120 }),
                target: None
            })
        ));
        let pair_target = Cli::try_parse_from(["omniput", "pair", "192.168.1.5:24950"]).unwrap();
        assert!(matches!(
            pair_target.command,
            Command::Pair(PairArgs {
                subcommand: None,
                target: Some(ref t)
            }) if t == "192.168.1.5:24950"
        ));
        assert!(matches!(
            Cli::try_parse_from(["omniput", "go", "desktop"])
                .unwrap()
                .command,
            Command::Go { ref pc } if pc == "desktop"
        ));
        assert!(matches!(
            Cli::try_parse_from(["omniput", "home"]).unwrap().command,
            Command::Home
        ));
        assert!(matches!(
            Cli::try_parse_from(["omniput", "layout", "laptop", "left-of", "desktop"])
                .unwrap()
                .command,
            Command::Layout {
                ref pc,
                relation: CliLayoutRelation::LeftOf,
                ref anchor
            } if pc == "laptop" && anchor == "desktop"
        ));
        assert!(matches!(
            Cli::try_parse_from(["omniput", "remove", "desktop"])
                .unwrap()
                .command,
            Command::Remove { ref pc } if pc == "desktop"
        ));
        assert!(matches!(
            Cli::try_parse_from(["omniput", "config", "check"])
                .unwrap()
                .command,
            Command::Config {
                command: ConfigCommand::Check {
                    ref base_config,
                    ref config,
                    ref files,
                }
            } if base_config.is_empty() && config.is_none() && files.is_empty()
        ));
        assert!(matches!(
            Cli::try_parse_from(["omniput", "pointer", "measure", "desktop"])
                .unwrap()
                .command,
            Command::Pointer {
                command: PointerCommand::Measure { ref pc, seconds: 10 }
            } if pc == "desktop"
        ));
        assert!(matches!(
            Cli::try_parse_from(["omniput", "pointer", "measure", "desktop", "--seconds", "5"])
                .unwrap()
                .command,
            Command::Pointer {
                command: PointerCommand::Measure { ref pc, seconds: 5 }
            } if pc == "desktop"
        ));
        assert!(matches!(
            Cli::try_parse_from(["omniput", "pointer", "speed", "windows", "1.4"])
                .unwrap()
                .command,
            Command::Pointer {
                command: PointerCommand::Speed {
                    ref pc,
                    ref value,
                    save: false,
                }
            } if pc == "windows" && value == "1.4"
        ));
        assert!(matches!(
            Cli::try_parse_from(["omniput", "pointer", "speed", "windows", "1.4", "--save"])
                .unwrap()
                .command,
            Command::Pointer {
                command: PointerCommand::Speed {
                    ref pc,
                    ref value,
                    save: true,
                }
            } if pc == "windows" && value == "1.4"
        ));
        assert!(matches!(
            Cli::try_parse_from(["omniput", "pointer", "speed", "windows", "reset"])
                .unwrap()
                .command,
            Command::Pointer {
                command: PointerCommand::Speed {
                    ref pc,
                    ref value,
                    save: false,
                }
            } if pc == "windows" && value == "reset"
        ));
        assert!(matches!(
            Cli::try_parse_from(["omniput", "pointer", "speed", "windows", "reset", "--save"])
                .unwrap()
                .command,
            Command::Pointer {
                command: PointerCommand::Speed {
                    ref pc,
                    ref value,
                    save: true,
                }
            } if pc == "windows" && value == "reset"
        ));
    }

    #[test]
    fn cli_parses_config_check_files() {
        let cli = Cli::try_parse_from(["omniput", "config", "check", "a.ctmt", "b.ctmt"]).unwrap();
        let Command::Config {
            command:
                ConfigCommand::Check {
                    base_config,
                    config,
                    files,
                },
        } = cli.command
        else {
            panic!("expected Config Check");
        };
        assert!(base_config.is_empty());
        assert!(config.is_none());
        assert_eq!(
            files,
            vec![PathBuf::from("a.ctmt"), PathBuf::from("b.ctmt")]
        );

        let layered = Cli::try_parse_from([
            "omniput",
            "config",
            "check",
            "--base-config",
            "base1.ctmt",
            "--base-config",
            "base2.ctmt",
            "--config",
            "top.ctmt",
        ])
        .unwrap();
        let Command::Config {
            command:
                ConfigCommand::Check {
                    base_config,
                    config,
                    files,
                },
        } = layered.command
        else {
            panic!("expected Config Check");
        };
        assert_eq!(
            base_config,
            vec![PathBuf::from("base1.ctmt"), PathBuf::from("base2.ctmt")]
        );
        assert_eq!(config, Some(PathBuf::from("top.ctmt")));
        assert!(files.is_empty());
    }

    #[test]
    fn check_files_validates_valid_and_invalid_files_with_locations() {
        let valid_path = unique_temp_path("valid");
        let bad_syntax_path = unique_temp_path("bad-syntax");

        fs::write(
            &valid_path,
            "caps:\n  (when: (app: \"*\"), do: (remap: (CapsLock, Esc)))\n",
        )
        .unwrap();
        fs::write(&bad_syntax_path, "caps: (\n  when: \"unterminated\n)\n").unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();

        assert!(check_files(
            &[],
            None,
            std::slice::from_ref(&valid_path),
            &mut out,
            &mut err
        ));
        assert!(String::from_utf8(out).unwrap().contains("ok (1 rule(s))"));
        assert!(err.is_empty());

        let mut out = Vec::new();
        let mut err = Vec::new();
        assert!(!check_files(
            &[],
            None,
            std::slice::from_ref(&bad_syntax_path),
            &mut out,
            &mut err
        ));
        let err_str = String::from_utf8(err).unwrap();
        assert!(
            err_str.contains(&format!("{}:2:", bad_syntax_path.display())),
            "expected file:line location in `{err_str}`"
        );

        let _ = fs::remove_file(&valid_path);
        let _ = fs::remove_file(&bad_syntax_path);
    }

    #[test]
    fn check_files_validates_layered_base_and_top_configs() {
        let dir =
            std::env::temp_dir().join(format!("omniput-cli-check-layers-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let base_path = dir.join("base.ctmt");
        let top_path = dir.join("config.ctmt");
        let missing_base = dir.join("missing.ctmt");

        fs::write(&base_path, "pointer: (speed: (windows: 1.4))\n").unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert!(check_files(
            std::slice::from_ref(&base_path),
            Some(&top_path),
            &[],
            &mut out,
            &mut err
        ));
        let out_str = String::from_utf8(out).unwrap();
        assert!(out_str.contains("ok (base layer)"));
        assert!(out_str.contains("merged: ok"));
        assert!(err.is_empty());

        let mut out2 = Vec::new();
        let mut err2 = Vec::new();
        assert!(!check_files(
            std::slice::from_ref(&missing_base),
            Some(&top_path),
            &[],
            &mut out2,
            &mut err2
        ));
        assert!(String::from_utf8(err2).unwrap().contains("missing.ctmt"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[derive(Debug)]
    struct DummyErr;
    impl std::fmt::Display for DummyErr {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("dummy")
        }
    }
    impl std::error::Error for DummyErr {}
    impl omniput_backend::BackendError for DummyErr {
        fn classify(&self) -> omniput_backend::ErrorClass {
            omniput_backend::ErrorClass::Transient
        }
    }

    struct IdleCap(std::marker::PhantomData<Cell<()>>);
    struct IdleSess;
    impl GrabRelease for IdleSess {
        fn release(&mut self) {}
    }
    impl CaptureSession for IdleSess {
        type Error = DummyErr;
        fn dispatch_raw(
            &mut self,
            timeout: Option<Duration>,
            _on_raw: &mut dyn FnMut(Event) -> ControlFlow<()>,
        ) -> Result<ControlFlow<()>, Self::Error> {
            if let Some(d) = timeout {
                std::thread::sleep(d);
            }
            Ok(ControlFlow::Continue(()))
        }
        fn set_release_cursor_hint(&mut self, _hint: omniput_backend::ReleaseCursorHint) {}
    }
    impl CaptureBackend for IdleCap {
        type Error = DummyErr;
        type Session<'a> = IdleSess;
        fn grab(&mut self) -> Result<GrabGuard<Self::Session<'_>>, Self::Error> {
            Ok(GrabGuard::new(IdleSess))
        }
    }
    impl EdgeMonitor for IdleCap {
        type Error = DummyErr;
        fn set_monitored_edges(&mut self, _edges: &[Edge]) -> Result<(), Self::Error> {
            Ok(())
        }
        fn set_controlled_mode(
            &mut self,
            _state: omniput_backend::ControlledState,
        ) -> Result<(), Self::Error> {
            Ok(())
        }
        fn dispatch_edges(
            &mut self,
            timeout: Option<Duration>,
            _on_hit: &mut dyn FnMut(EdgeHit) -> ControlFlow<()>,
        ) -> Result<ControlFlow<()>, Self::Error> {
            if let Some(d) = timeout {
                std::thread::sleep(d);
            }
            Ok(ControlFlow::Continue(()))
        }
    }

    struct IdleEmit(std::marker::PhantomData<Cell<()>>);
    impl EmitBackend for IdleEmit {
        type Error = DummyErr;
        fn place_cursor(&mut self, _edge: Edge, _position: f64) -> Result<(), Self::Error> {
            Ok(())
        }
        fn emit(&mut self, _event: Event) -> Result<(), Self::Error> {
            Ok(())
        }
        fn release_all(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    #[test]
    fn cli_pairing_flow_over_ipc_with_delayed_asymmetric_confirmation() {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "omniput-cli-pair-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();

        let make_cfg = |name: &str| {
            let mut net = NetConfig::loopback(name);
            net.timing = TimingConfig {
                handshake_retransmit_interval: Duration::from_millis(25),
                handshake_total_timeout: Duration::from_millis(1200),
                pair_confirm_timeout: Duration::from_secs(5),
                reliable_retransmit_interval: Duration::from_millis(15),
                held_snapshot_interval: Duration::from_millis(80),
                keepalive_interval: Duration::from_millis(70),
                liveness_timeout: Duration::from_millis(320),
            };
            let ep = {
                #[cfg(unix)]
                {
                    IpcEndpoint::from_path(dir.join(format!("{name}.sock")))
                }
                #[cfg(target_os = "windows")]
                {
                    IpcEndpoint::from_path(format!(
                        r"\\.\pipe\omniput-cli-test-{name}-{}",
                        std::process::id()
                    ))
                }
            };
            DaemonConfig {
                device_name: name.to_string(),
                name_overridden: false,
                listen_overridden: false,
                net,
                user_config: omniput_config::UserConfig::default(),
                user_config_provenance: Default::default(),
                base_config_paths: Vec::new(),
                config_path: None,
                state_path: dir.join(format!("{name}.state.ctmt")),
                trust_path: dir.join(format!("{name}.trust.ctmt")),
                ipc_endpoint: ep,
                enable_mdns: false,
                max_grab: None,
                idle_dispatch_step: Duration::from_millis(15),
                grab_dispatch_step: Duration::from_millis(15),
                logger: Default::default(),
                clock: omniput_core::daemon::default_platform_clock(),
                network_watcher: Default::default(),
                on_fatal: None,
                on_shutdown: None,
            }
        };

        let mut daemon_a = CoreDaemon::start(
            make_cfg("laptop"),
            || Ok(IdleCap(std::marker::PhantomData)),
            || Ok(IdleEmit(std::marker::PhantomData)),
            || Ok(omniput_backend::StaticPointerEnvironmentReader::default()),
        )
        .unwrap();
        let mut daemon_b = CoreDaemon::start(
            make_cfg("desktop"),
            || Ok(IdleCap(std::marker::PhantomData)),
            || Ok(IdleEmit(std::marker::PhantomData)),
            || Ok(omniput_backend::StaticPointerEnvironmentReader::default()),
        )
        .unwrap();

        let ep_a = daemon_a.ipc_endpoint().clone();
        let ep_b = daemon_b.ipc_endpoint().clone();
        let addr_b = daemon_b.local_addr();

        let (tx_b_in, rx_b_in) = mpsc::channel::<String>();
        let (tx_a_in, rx_a_in) = mpsc::channel::<String>();

        let h_b = std::thread::spawn(move || {
            let stdin = StdinLines::from_receiver(rx_b_in);
            let mut out = Vec::new();
            run_pairing_session(&ep_b, PairingMode::Accept { secs: 30 }, &stdin, &mut out).unwrap();
            String::from_utf8(out).unwrap()
        });

        // Give responder a brief moment to open the pairing window before initiator starts.
        std::thread::sleep(Duration::from_millis(50));

        let ep_a_c = ep_a.clone();
        let h_a = std::thread::spawn(move || {
            let stdin = StdinLines::from_receiver(rx_a_in);
            let mut out = Vec::new();
            run_pairing_session(
                &ep_a_c,
                PairingMode::Initiate {
                    target: addr_b.to_string(),
                },
                &stdin,
                &mut out,
            )
            .unwrap();
            String::from_utf8(out).unwrap()
        });

        // Asymmetric delayed confirmation (> liveness_timeout 320ms): initiator confirms
        // first, responder confirms 500ms later.
        tx_a_in.send("y".to_string()).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        tx_b_in.send("yes".to_string()).unwrap();

        let out_a = h_a.join().unwrap();
        let out_b = h_b.join().unwrap();
        assert!(out_a.contains("Verification code:"));
        assert!(out_b.contains("Verification code:"));
        assert!(out_a.contains("Paired with `desktop`"));
        assert!(out_b.contains("Paired with `laptop`"));

        let mut status_out = Vec::new();
        run_status(&ep_a, &mut status_out).unwrap();
        let status_str = String::from_utf8(status_out).unwrap();
        assert!(status_str.contains("desktop [online]"));

        daemon_a.shutdown();
        daemon_b.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_formats_status_pointer_settings_and_pointer_measure_output() {
        use omniput_ipc::{IncomingRequest, IpcServer};
        use omniput_proto::ipc_wire::ipc::{
            FocusState, HyprlandDevicePointerInfo, HyprlandPointerSettingsInfo,
            MeasurePointerResponse, PeerStatus, PointerSpeedBucket, StatusResponse,
            WindowsPointerSettingsInfo, client_message, daemon_response,
        };

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "omniput-cli-p7a-fmt-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let ep = {
            #[cfg(unix)]
            {
                IpcEndpoint::from_path(dir.join("fmt.sock"))
            }
            #[cfg(target_os = "windows")]
            {
                IpcEndpoint::from_path(format!(r"\\.\pipe\omniput-cli-fmt-{}", std::process::id()))
            }
        };

        let (req_tx, req_rx) = mpsc::channel::<IncomingRequest>();
        let mut srv = IpcServer::bind(ep.clone(), req_tx).unwrap();
        let handler = std::thread::spawn(move || {
            while let Ok(req) = req_rx.recv() {
                let id = req.message.request_id;
                match req.message.kind {
                    Some(client_message::Kind::GetStatus(_)) => {
                        req.reply.send_result(
                            id,
                            daemon_response::Result::Status(StatusResponse {
                                local_name: "laptop".into(),
                                local_fingerprint: "11".repeat(16),
                                listen_addr: "127.0.0.1:24950".into(),
                                focus: Some(FocusState {
                                    kind: FocusKind::Local as i32,
                                    peer_name: String::new(),
                                    peer_fingerprint: String::new(),
                                }),
                                local_pointer_settings: Some(PointerSettingsInfo {
                                    os: "hyprland".into(),
                                    windows: None,
                                    hyprland: Some(HyprlandPointerSettingsInfo {
                                        sensitivity: -0.2,
                                        sensitivity_set: true,
                                        accel_profile: "flat".into(),
                                        accel_profile_set: true,
                                        devices: vec![HyprlandDevicePointerInfo {
                                            name: "mouse0".into(),
                                            default_speed: 0.0,
                                            has_default_speed: true,
                                            sensitivity: 0.0,
                                            sensitivity_set: false,
                                            accel_profile: String::new(),
                                            accel_profile_set: false,
                                        }],
                                    }),
                                    outputs: vec![ScreenOutputInfo {
                                        name: "eDP-1".into(),
                                        x: 0,
                                        y: 0,
                                        width: 1920,
                                        height: 1200,
                                        scale: 1.5,
                                        dpi: 144,
                                        primary: true,
                                    }],
                                }),
                                peers: vec![PeerStatus {
                                    name: "desktop".into(),
                                    fingerprint: "22".repeat(16),
                                    trusted: true,
                                    connected: true,
                                    last_addr: "127.0.0.1:24951".into(),
                                    discovered: true,
                                    rtt_ms: 2,
                                    has_rtt: true,
                                    trust_scope: "group".into(),
                                    introduced_by_name: String::new(),
                                    introduced_by_fingerprint: String::new(),
                                    pointer_settings: Some(PointerSettingsInfo {
                                        os: "windows".into(),
                                        windows: Some(WindowsPointerSettingsInfo {
                                            speed: 12,
                                            enhance_pointer_precision: true,
                                            threshold1: 6,
                                            threshold2: 10,
                                        }),
                                        hyprland: None,
                                        outputs: vec![ScreenOutputInfo {
                                            name: "DISPLAY1".into(),
                                            x: 0,
                                            y: 0,
                                            width: 2560,
                                            height: 1440,
                                            scale: 1.0,
                                            dpi: 96,
                                            primary: true,
                                        }],
                                    }),
                                    pointer_speed_factor: 1.4,
                                    pointer_speed_source: ConfigValueSource::Config as i32,
                                    pointer_speed_source_file: "/tmp/config.ctmt".into(),
                                    modules: Vec::new(),
                                }],
                                config: Some(omniput_proto::ipc_wire::ipc::ConfigStatusInfo {
                                    file_path: "/tmp/config.ctmt".into(),
                                    file_exists: true,
                                    state: ConfigLoadState::Loaded as i32,
                                    error: None,
                                    restart_required: vec!["device_name".into()],
                                    base_layers: Vec::new(),
                                    effective_values: vec![
                                        omniput_proto::ipc_wire::ipc::EffectiveConfigEntry {
                                            key: "pointer.speed.windows".into(),
                                            value: "1.40x".into(),
                                            source: ConfigValueSource::Base as i32,
                                            source_file: "/nix/store/aaa-base.ctmt".into(),
                                            source_files: Vec::new(),
                                        },
                                    ],
                                    unclaimed_modules: Vec::new(),
                                }),
                                ..Default::default()
                            }),
                        );
                    }
                    Some(client_message::Kind::SetPointerSpeed(msg)) => {
                        let resp = if msg.reset {
                            omniput_proto::ipc_wire::ipc::SetPointerSpeedResponse {
                                peer_name: "desktop".into(),
                                peer_fingerprint: "22".repeat(16),
                                effective_factor: if msg.save { 1.0 } else { 1.4 },
                                source: if msg.save {
                                    ConfigValueSource::Default as i32
                                } else {
                                    ConfigValueSource::Config as i32
                                },
                                config_factor: if msg.save { 1.0 } else { 1.4 },
                                has_config_factor: !msg.save,
                                saved: msg.save,
                                saved_path: if msg.save {
                                    "/tmp/config.ctmt".into()
                                } else {
                                    String::new()
                                },
                                source_file: if msg.save {
                                    String::new()
                                } else {
                                    "/tmp/config.ctmt".into()
                                },
                            }
                        } else {
                            omniput_proto::ipc_wire::ipc::SetPointerSpeedResponse {
                                peer_name: "desktop".into(),
                                peer_fingerprint: "22".repeat(16),
                                effective_factor: msg.factor,
                                source: if msg.save {
                                    ConfigValueSource::Config as i32
                                } else {
                                    ConfigValueSource::Runtime as i32
                                },
                                config_factor: if msg.save { msg.factor } else { 1.4 },
                                has_config_factor: true,
                                saved: msg.save,
                                saved_path: if msg.save {
                                    "/tmp/config.ctmt".into()
                                } else {
                                    String::new()
                                },
                                source_file: if msg.save {
                                    "/tmp/config.ctmt".into()
                                } else {
                                    String::new()
                                },
                            }
                        };
                        req.reply
                            .send_result(id, daemon_response::Result::SetPointerSpeed(resp));
                    }
                    Some(client_message::Kind::MeasurePointer(_)) => {
                        req.reply.send_result(
                            id,
                            daemon_response::Result::MeasurePointer(MeasurePointerResponse {
                                peer_name: "desktop".into(),
                                peer_fingerprint: "22".repeat(16),
                                duration_ms: 2000,
                                total_samples: 20,
                                excluded_clamped_samples: 2,
                                buckets: vec![
                                    PointerSpeedBucket {
                                        label: "slow (<0.5)".into(),
                                        min_cps: 0.0,
                                        max_cps: 0.5,
                                        has_max: true,
                                        sample_count: 10,
                                        x_samples: 10,
                                        y_samples: 0,
                                        x_px_per_count: 0.8,
                                        has_x_ratio: true,
                                        y_px_per_count: 0.0,
                                        has_y_ratio: false,
                                        overall_px_per_count: 0.8,
                                        has_overall_ratio: true,
                                    },
                                    PointerSpeedBucket {
                                        label: "fast (2.0-5.0)".into(),
                                        min_cps: 2.0,
                                        max_cps: 5.0,
                                        has_max: true,
                                        sample_count: 10,
                                        x_samples: 10,
                                        y_samples: 0,
                                        x_px_per_count: 2.4,
                                        has_x_ratio: true,
                                        y_px_per_count: 0.0,
                                        has_y_ratio: false,
                                        overall_px_per_count: 2.4,
                                        has_overall_ratio: true,
                                    },
                                ],
                                verdict: AccelVerdict::AccelerationApplied as i32,
                                slow_px_per_count: 0.8,
                                has_slow_ratio: true,
                                fast_px_per_count: 2.4,
                                has_fast_ratio: true,
                                tolerance_ratio: 0.15,
                                outputs: vec![ScreenOutputInfo {
                                    name: "DISPLAY1".into(),
                                    x: 0,
                                    y: 0,
                                    width: 2560,
                                    height: 1440,
                                    scale: 1.0,
                                    dpi: 96,
                                    primary: true,
                                }],
                                pointer_settings: None,
                            }),
                        );
                    }
                    _ => req.reply.send_ok(id),
                }
            }
        });

        let mut st_out = Vec::new();
        run_status(&ep, &mut st_out).unwrap();
        let st_str = String::from_utf8(st_out).unwrap();
        assert!(st_str.contains("Config     : loaded (/tmp/config.ctmt)"));
        assert!(st_str.contains("pointer.speed.windows: 1.40x (base: /nix/store/aaa-base.ctmt)"));
        assert!(st_str.contains("Restart req: device_name"));
        assert!(st_str.contains("speed  : 1.40x (config)"));
        assert!(st_str.contains("hyprland input:sensitivity=-0.200 input:accel_profile=flat"));
        assert!(st_str.contains("windows speed=12/20 enhance_pointer_precision=on"));

        let mut speed_out = Vec::new();
        run_pointer_speed(&ep, "desktop".into(), "1.75".into(), false, &mut speed_out).unwrap();
        let speed_str = String::from_utf8(speed_out).unwrap();
        assert!(speed_str.contains("Runtime pointer speed factor"));
        assert!(speed_str.contains("1.75x"));
        assert!(speed_str.contains("--save"));
        assert!(speed_str.contains("pointer:"));
        assert!(speed_str.contains("desktop: 1.75"));

        let mut save_out = Vec::new();
        run_pointer_speed(&ep, "desktop".into(), "1.75".into(), true, &mut save_out).unwrap();
        let save_str = String::from_utf8(save_out).unwrap();
        assert!(save_str.contains("1.75x"));
        assert!(save_str.contains("/tmp/config.ctmt"));
        assert!(save_str.contains("source: config"));

        let mut reset_out = Vec::new();
        run_pointer_speed(&ep, "desktop".into(), "reset".into(), false, &mut reset_out).unwrap();
        let reset_str = String::from_utf8(reset_out).unwrap();
        assert!(reset_str.contains("Cleared runtime pointer speed override"));
        assert!(reset_str.contains("1.40x from config"));
        assert!(reset_str.contains("--save"));

        let mut reset_save_out = Vec::new();
        run_pointer_speed(
            &ep,
            "desktop".into(),
            "reset".into(),
            true,
            &mut reset_save_out,
        )
        .unwrap();
        let reset_save_str = String::from_utf8(reset_save_out).unwrap();
        assert!(reset_save_str.contains("Removed pointer speed entry"));
        assert!(reset_save_str.contains("/tmp/config.ctmt"));
        assert!(reset_save_str.contains("1.00x from default"));

        assert!(
            run_pointer_speed(&ep, "desktop".into(), "-1".into(), false, &mut Vec::new()).is_err()
        );
        assert!(
            run_pointer_speed(&ep, "desktop".into(), "0".into(), false, &mut Vec::new()).is_err()
        );

        let mut m_out = Vec::new();
        run_pointer_measure(&ep, "desktop".into(), 2, &mut m_out).unwrap();
        let m_str = String::from_utf8(m_out).unwrap();
        assert!(m_str.contains("20 valid (2 edge-clamped excluded)"));
        assert!(m_str.contains("DISPLAY1: 2560x1440"));
        assert!(m_str.contains("acceleration applied (slow=0.800 px/count, fast=2.400 px/count"));

        srv.shutdown();
        let _ = handler.join();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_status_and_reset_save_format_base_layer_sources() {
        use omniput_ipc::{IncomingRequest, IpcServer};
        use omniput_proto::ipc_wire::ipc::{
            ConfigLayerInfo, EffectiveConfigEntry, FocusState, PeerStatus, SetPointerSpeedResponse,
            StatusResponse, client_message, daemon_response,
        };

        let dir = std::env::temp_dir().join(format!("omniput-cli-base-src-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ep = {
            #[cfg(unix)]
            {
                IpcEndpoint::from_path(dir.join("cli.sock"))
            }
            #[cfg(target_os = "windows")]
            {
                IpcEndpoint::from_path(format!(r"\\.\pipe\omniput-cli-base-{}", std::process::id()))
            }
        };

        let (tx, rx) = mpsc::channel::<IncomingRequest>();
        let mut srv = IpcServer::bind(ep.clone(), tx).unwrap();
        let handler = std::thread::spawn(move || {
            for req in rx {
                let id = req.message.request_id;
                match req.message.kind {
                    Some(client_message::Kind::GetStatus(_)) => {
                        req.reply.send_result(
                            id,
                            daemon_response::Result::Status(StatusResponse {
                                local_name: "hyprland".into(),
                                local_fingerprint: "11".repeat(16),
                                listen_addr: "0.0.0.0:24950".into(),
                                focus: Some(FocusState {
                                    kind: FocusKind::Local as i32,
                                    ..Default::default()
                                }),
                                peers: vec![PeerStatus {
                                    name: "windows".into(),
                                    fingerprint: "22".repeat(16),
                                    connected: true,
                                    pointer_speed_factor: 1.4,
                                    pointer_speed_source: ConfigValueSource::Base as i32,
                                    pointer_speed_source_file: "/nix/store/000-omniput-base.ctmt"
                                        .into(),
                                    ..Default::default()
                                }],
                                config: Some(omniput_proto::ipc_wire::ipc::ConfigStatusInfo {
                                    file_path: "/home/u/.config/omniput/config.ctmt".into(),
                                    file_exists: false,
                                    state: ConfigLoadState::Loaded as i32,
                                    error: None,
                                    restart_required: Vec::new(),
                                    base_layers: vec![ConfigLayerInfo {
                                        file_path: "/nix/store/000-omniput-base.ctmt".into(),
                                        file_exists: true,
                                    }],
                                    effective_values: vec![EffectiveConfigEntry {
                                        key: "pointer.speed.windows".into(),
                                        value: "1.40x".into(),
                                        source: ConfigValueSource::Base as i32,
                                        source_file: "/nix/store/000-omniput-base.ctmt".into(),
                                        source_files: Vec::new(),
                                    }],
                                    unclaimed_modules: Vec::new(),
                                }),
                                ..Default::default()
                            }),
                        );
                    }
                    Some(client_message::Kind::SetPointerSpeed(_)) => {
                        req.reply.send_result(
                            id,
                            daemon_response::Result::SetPointerSpeed(SetPointerSpeedResponse {
                                peer_name: "windows".into(),
                                peer_fingerprint: "22".repeat(16),
                                effective_factor: 1.4,
                                source: ConfigValueSource::Base as i32,
                                source_file: "/nix/store/000-omniput-base.ctmt".into(),
                                config_factor: 1.4,
                                has_config_factor: true,
                                saved: true,
                                saved_path: "/home/u/.config/omniput/config.ctmt".into(),
                            }),
                        );
                    }
                    _ => req.reply.send_ok(id),
                }
            }
        });

        let mut st_out = Vec::new();
        run_status(&ep, &mut st_out).unwrap();
        let st_str = String::from_utf8(st_out).unwrap();
        assert!(st_str.contains(
            "Config     : loaded (top: /home/u/.config/omniput/config.ctmt [not present]; base: /nix/store/000-omniput-base.ctmt)"
        ));
        assert!(
            st_str
                .contains("pointer.speed.windows: 1.40x (base: /nix/store/000-omniput-base.ctmt)")
        );
        assert!(st_str.contains("speed  : 1.40x (base: /nix/store/000-omniput-base.ctmt)"));

        let mut reset_out = Vec::new();
        run_pointer_speed(&ep, "windows".into(), "reset".into(), true, &mut reset_out).unwrap();
        let reset_str = String::from_utf8(reset_out).unwrap();
        assert!(
            reset_str.contains("1.40x from base: /nix/store/000-omniput-base.ctmt"),
            "{reset_str}"
        );

        srv.shutdown();
        let _ = handler.join();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_formats_duplicate_name_warnings_and_pairing_replacement_prompt() {
        use omniput_ipc::{IncomingRequest, IpcServer};
        use omniput_proto::ipc_wire::ipc::{
            DuplicateMemberCandidate, DuplicateNameWarning, FocusState, ListPeersResponse,
            PairingReplacement, PairingRequestedEvent, PairingSucceededEvent, PeerStatus,
            StartPairingResponse, StatusResponse, client_message, daemon_response,
        };

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "omniput-cli-dup-warn-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let ep = {
            #[cfg(unix)]
            {
                IpcEndpoint::from_path(dir.join("dup.sock"))
            }
            #[cfg(target_os = "windows")]
            {
                IpcEndpoint::from_path(format!(r"\\.\pipe\omniput-cli-dup-{}", std::process::id()))
            }
        };

        let fp_live = format!("5e9b{}", "0".repeat(28));
        let fp_stale = format!("badd{}", "0".repeat(28));
        let dup_warning = DuplicateNameWarning {
            name: "windows".into(),
            members: vec![
                DuplicateMemberCandidate {
                    name: "windows".into(),
                    fingerprint: fp_live.clone(),
                    online: true,
                    is_local: false,
                    last_addr: "192.168.1.20:24950".into(),
                },
                DuplicateMemberCandidate {
                    name: "windows".into(),
                    fingerprint: fp_stale.clone(),
                    online: false,
                    is_local: false,
                    last_addr: "192.168.1.20:24950".into(),
                },
            ],
        };

        let (req_tx, req_rx) = mpsc::channel::<IncomingRequest>();
        let mut srv = IpcServer::bind(ep.clone(), req_tx).unwrap();
        let fp_live_c = fp_live.clone();
        let fp_stale_c = fp_stale.clone();
        let dup_c = dup_warning.clone();
        let handler = std::thread::spawn(move || {
            let mut sub_client = None;
            while let Ok(req) = req_rx.recv() {
                let id = req.message.request_id;
                match req.message.kind {
                    Some(client_message::Kind::GetStatus(_)) => {
                        req.reply.send_result(
                            id,
                            daemon_response::Result::Status(StatusResponse {
                                local_name: "hyprland".into(),
                                local_fingerprint: "11".repeat(16),
                                listen_addr: "192.168.1.10:24950".into(),
                                focus: Some(FocusState {
                                    kind: FocusKind::Local as i32,
                                    peer_name: String::new(),
                                    peer_fingerprint: String::new(),
                                }),
                                peers: vec![
                                    PeerStatus {
                                        name: "windows".into(),
                                        fingerprint: fp_live_c.clone(),
                                        trusted: true,
                                        connected: true,
                                        last_addr: "192.168.1.20:24950".into(),
                                        discovered: true,
                                        trust_scope: "group".into(),
                                        ..Default::default()
                                    },
                                    PeerStatus {
                                        name: "windows".into(),
                                        fingerprint: fp_stale_c.clone(),
                                        trusted: true,
                                        connected: false,
                                        last_addr: "192.168.1.20:24950".into(),
                                        discovered: false,
                                        trust_scope: "group".into(),
                                        ..Default::default()
                                    },
                                ],
                                duplicate_warnings: vec![dup_c.clone()],
                                ..Default::default()
                            }),
                        );
                    }
                    Some(client_message::Kind::ListPeers(_)) => {
                        req.reply.send_result(
                            id,
                            daemon_response::Result::Peers(ListPeersResponse {
                                trusted: vec![
                                    PeerStatus {
                                        name: "windows".into(),
                                        fingerprint: fp_live_c.clone(),
                                        trusted: true,
                                        connected: true,
                                        last_addr: "192.168.1.20:24950".into(),
                                        ..Default::default()
                                    },
                                    PeerStatus {
                                        name: "windows".into(),
                                        fingerprint: fp_stale_c.clone(),
                                        trusted: true,
                                        connected: false,
                                        last_addr: "192.168.1.20:24950".into(),
                                        ..Default::default()
                                    },
                                ],
                                discovered: Vec::new(),
                                duplicate_warnings: vec![dup_c.clone()],
                            }),
                        );
                    }
                    Some(client_message::Kind::Subscribe(_)) => {
                        req.reply.send_result(
                            id,
                            daemon_response::Result::Subscribe(Default::default()),
                        );
                        sub_client = Some(req.reply);
                    }
                    Some(client_message::Kind::StartPairing(_)) => {
                        req.reply.send_result(
                            id,
                            daemon_response::Result::StartPairing(StartPairingResponse {
                                pairing_id: 9,
                                target_addr: "192.168.1.20:24950".into(),
                            }),
                        );
                        if let Some(sub) = &sub_client {
                            sub.send_event(&omniput_proto::ipc_wire::ipc::IpcEvent {
                                kind: Some(ipc_event::Kind::PairingRequested(
                                    PairingRequestedEvent {
                                        pairing_id: 9,
                                        peer_name: "windows".into(),
                                        peer_fingerprint: fp_live_c.clone(),
                                        addr: "192.168.1.20:24950".into(),
                                        code: "654321".into(),
                                        replaces: vec![PairingReplacement {
                                            name: "windows".into(),
                                            fingerprint: fp_stale_c.clone(),
                                            online: false,
                                        }],
                                    },
                                )),
                            });
                        }
                    }
                    Some(client_message::Kind::RespondPairing(_)) => {
                        req.reply.send_ok(id);
                        if let Some(sub) = &sub_client {
                            sub.send_event(&omniput_proto::ipc_wire::ipc::IpcEvent {
                                kind: Some(ipc_event::Kind::PairingSucceeded(
                                    PairingSucceededEvent {
                                        pairing_id: 9,
                                        peer_name: "windows".into(),
                                        peer_fingerprint: fp_live_c.clone(),
                                        addr: "192.168.1.20:24950".into(),
                                    },
                                )),
                            });
                        }
                    }
                    _ => req.reply.send_ok(id),
                }
            }
        });

        let mut st_out = Vec::new();
        run_status(&ep, &mut st_out).unwrap();
        let st_str = String::from_utf8(st_out).unwrap();
        assert!(st_str.contains("WARNING: duplicate PC name `windows` (2 members):"));
        assert!(st_str.contains(&format!("omniput remove {fp_stale}")));

        let mut peers_out = Vec::new();
        run_peers(&ep, &mut peers_out).unwrap();
        let peers_str = String::from_utf8(peers_out).unwrap();
        assert!(peers_str.contains("WARNING: duplicate PC name `windows` (2 members):"));
        assert!(peers_str.contains(&format!("omniput remove {fp_stale}")));

        let (tx_in, rx_in) = mpsc::channel();
        tx_in.send("y".to_string()).unwrap();
        let stdin = StdinLines::from_receiver(rx_in);
        let mut pair_out = Vec::new();
        run_pairing_session(
            &ep,
            PairingMode::Initiate {
                target: "192.168.1.20:24950".into(),
            },
            &stdin,
            &mut pair_out,
        )
        .unwrap();
        let pair_str = String::from_utf8(pair_out).unwrap();
        assert!(pair_str.contains(&format!(
            "WARNING: Confirming will replace existing member `windows` ({fp_stale}, offline) across the group."
        )));

        srv.shutdown();
        let _ = handler.join();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn elevation_policy_only_elevates_install_uninstall_and_update() {
        assert!(needs_windows_elevation(
            &Cli::try_parse_from(["omniput", "service", "install"])
                .unwrap()
                .command
        ));
        assert!(needs_windows_elevation(
            &Cli::try_parse_from(["omniput", "service", "uninstall"])
                .unwrap()
                .command
        ));
        assert!(needs_windows_elevation(
            &Cli::try_parse_from(["omniput", "update", "a.exe", "b.exe", "c.exe"])
                .unwrap()
                .command
        ));

        for non_elevated in [
            vec!["omniput", "service", "start"],
            vec!["omniput", "service", "stop"],
            vec!["omniput", "service", "restart"],
            vec!["omniput", "service", "status"],
            vec!["omniput", "status"],
            vec!["omniput", "config", "check"],
        ] {
            assert!(!needs_windows_elevation(
                &Cli::try_parse_from(non_elevated).unwrap().command
            ));
        }
    }

    #[test]
    fn elevated_child_args_absolutize_paths_and_preserve_options() {
        let cli = Cli::try_parse_from([
            "omniput",
            "--ipc",
            "local.sock",
            "service",
            "install",
            "--name",
            "desktop",
            "--config",
            "cfg/config.ctmt",
            "--no-mdns",
        ])
        .unwrap();
        let cwd = PathBuf::from(r"C:\work");
        let built = build_elevated_child_args(
            cli.ipc.as_deref(),
            &cli.command,
            Path::new(r"C:\Temp\out.txt"),
            Path::new(r"C:\Temp\err.txt"),
            Some(&cwd),
        )
        .unwrap();
        assert_eq!(built[0], "--elevated-stdout");
        assert_eq!(built[1], r"C:\Temp\out.txt");
        assert_eq!(built[2], "--elevated-stderr");
        assert_eq!(built[3], r"C:\Temp\err.txt");
        assert!(built.contains(&"--ipc".to_string()));
        assert!(built.contains(&"service".to_string()));
        assert!(built.contains(&"install".to_string()));
        assert!(built.contains(&"--name".to_string()));
        assert!(built.contains(&"desktop".to_string()));
        assert!(built.contains(&"--no-mdns".to_string()));
        assert!(
            built
                .iter()
                .any(|a| a.ends_with("config.ctmt") && a.contains("work"))
        );
    }

    #[test]
    fn elevated_child_args_keep_install_only_flags() {
        let cli = Cli::try_parse_from([
            "omniput",
            "service",
            "install",
            "--name",
            "windows",
            "--gui",
            "--no-clipboard",
        ])
        .unwrap();
        let built = build_elevated_child_args(
            None,
            &cli.command,
            Path::new(r"C:\Temp\out.txt"),
            Path::new(r"C:\Temp\err.txt"),
            None,
        )
        .unwrap();
        let child =
            Cli::try_parse_from(std::iter::once("omniput".to_string()).chain(built)).unwrap();
        let Command::Service {
            command: ServiceCommand::Install(args),
        } = child.command
        else {
            panic!("elevated child must run `service install`");
        };
        assert!(args.gui, "--gui must reach the elevated install");
        assert!(
            args.no_clipboard,
            "--no-clipboard must reach the elevated install"
        );
        assert_eq!(args.name.as_deref(), Some("windows"));
    }

    #[test]
    fn cli_binary_marker_has_valid_magic_kind_and_checksum() {
        assert_eq!(&OMNIPUT_BINARY_MARKER[..16], &MARKER_MAGIC);
        assert_eq!(OMNIPUT_BINARY_MARKER[16], MARKER_KIND_CLI);
        let ver_len = OMNIPUT_BINARY_MARKER[17] as usize;
        assert_eq!(
            &OMNIPUT_BINARY_MARKER[18..18 + ver_len],
            env!("CARGO_PKG_VERSION").as_bytes()
        );
    }

    #[test]
    fn status_displays_local_modules_errors_unclaimed_warnings_and_peer_modules() {
        use omniput_ipc::IpcServer;
        use omniput_proto::ipc_wire::ipc::{
            CheckModuleConfigsResponse, FocusState, ModuleConfigError, ModuleInfo,
            ModuleStatusInfo, ModuleValidationReport, PeerStatus, StatusResponse, client_message,
            daemon_response,
        };
        let dir = std::env::temp_dir().join(format!("omniput-cli-mod-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ep = IpcEndpoint::from_path(dir.join("mod-status.sock"));
        let (req_tx, req_rx) = mpsc::channel();
        let mut srv = IpcServer::bind(ep.clone(), req_tx).unwrap();

        let h = std::thread::spawn(move || {
            while let Ok(req) = req_rx.recv() {
                let id = req.message.request_id;
                match req.message.kind {
                    Some(client_message::Kind::GetStatus(_)) => {
                        req.reply.send_result(
                            id,
                            daemon_response::Result::Status(StatusResponse {
                                local_name: "alice".into(),
                                local_fingerprint: "11".repeat(16),
                                listen_addr: "127.0.0.1:24950".into(),
                                focus: Some(FocusState {
                                    kind: FocusKind::Local as i32,
                                    ..Default::default()
                                }),
                                local_modules: vec![ModuleStatusInfo {
                                    name: "clipboard".into(),
                                    protocol_version: 2,
                                    config_errors: vec![ModuleConfigError {
                                        file_path: "/tmp/config.ctmt".into(),
                                        key_path: "max_bytes".into(),
                                        message: "must be positive".into(),
                                    }],
                                    ..Default::default()
                                }],
                                peers: vec![PeerStatus {
                                    name: "bob".into(),
                                    fingerprint: "22".repeat(16),
                                    trusted: true,
                                    connected: true,
                                    last_addr: "127.0.0.1:24951".into(),
                                    modules: vec![ModuleInfo {
                                        name: "clipboard".into(),
                                        protocol_version: 2,
                                    }],
                                    ..Default::default()
                                }],
                                config: Some(omniput_proto::ipc_wire::ipc::ConfigStatusInfo {
                                    file_path: "/tmp/config.ctmt".into(),
                                    file_exists: true,
                                    state: ConfigLoadState::Loaded as i32,
                                    unclaimed_modules: vec!["clipbord".into()],
                                    ..Default::default()
                                }),
                                ..Default::default()
                            }),
                        );
                    }
                    Some(client_message::Kind::CheckModuleConfigs(_)) => {
                        req.reply.send_result(
                            id,
                            daemon_response::Result::CheckModuleConfigs(
                                CheckModuleConfigsResponse {
                                    reports: vec![ModuleValidationReport {
                                        module_name: "clipboard".into(),
                                        errors: vec![ModuleConfigError {
                                            file_path: "/tmp/config.ctmt".into(),
                                            key_path: "max_bytes".into(),
                                            message: "must be positive".into(),
                                        }],
                                    }],
                                    unclaimed_sections: vec!["clipbord".into()],
                                },
                            ),
                        );
                    }
                    _ => break,
                }
            }
        });

        let mut out = Vec::new();
        run_status(&ep, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("no module named `clipbord` is connected"),
            "{text}"
        );
        assert!(text.contains("clipboard (v2)"), "{text}");
        assert!(text.contains("max_bytes"), "{text}");
        assert!(text.contains("must be positive"), "{text}");
        assert!(text.contains("modules: clipboard (v2)"), "{text}");

        // Also test `config check` with unclaimed + module error + rule file disambiguation.
        let rule_file = dir.join("rules.ctmt");
        fs::write(
            &rule_file,
            "caps:\n  (when: (app: \"*\"), do: (remap: (CapsLock, Esc)))\n",
        )
        .unwrap();
        let cfg_file = dir.join("config.ctmt");
        fs::write(
            &cfg_file,
            "clipboard: (max_bytes: -1)\nclipbord: (enabled: true)\n",
        )
        .unwrap();

        let mut out_rule = Vec::new();
        let mut err_rule = Vec::new();
        assert!(check_files_with_endpoint(
            &[],
            None,
            &[rule_file],
            Some(&ep),
            &mut out_rule,
            &mut err_rule,
        ));
        assert!(String::from_utf8(out_rule).unwrap().contains("1 rule(s)"));

        let mut out_chk = Vec::new();
        let mut err_chk = Vec::new();
        assert!(!check_files_with_endpoint(
            &[],
            Some(&cfg_file),
            &[],
            Some(&ep),
            &mut out_chk,
            &mut err_chk,
        ));
        let chk_out = String::from_utf8(out_chk).unwrap();
        let chk_err = String::from_utf8(err_chk).unwrap();
        assert!(
            chk_out.contains("no module named `clipbord` is connected"),
            "{chk_out}"
        );
        assert!(chk_err.contains("must be positive"), "{chk_err}");

        srv.shutdown();
        let _ = h.join();
        let _ = fs::remove_dir_all(&dir);
    }
}
