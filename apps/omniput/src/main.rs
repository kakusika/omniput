//! `omniput`: command-line interface for omniput.
//!
//! Every subcommand except `daemon` and `config check` communicates with the
//! running `omniput` daemon over local IPC (`omniput.ipc.v1`), keeping the CLI
//! on equal footing with future GUIs and modules.

use std::fs;
use std::io::{self, BufRead, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::Duration;

use clap::{Args, Parser, Subcommand, ValueEnum};
use omniput_config::{UserConfig, default_user_config_path, parse_user_config};
use omniput_core::{DaemonConfig, start_platform_daemon};
use omniput_ipc::{IpcClient, IpcEndpoint, default_ipc_endpoint};
use omniput_proto::ipc_wire::ipc::{FocusKind, LayoutAxis, LayoutRelation, ipc_event};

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

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the omniput core daemon.
    Daemon(DaemonArgs),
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
        /// Subject PC name.
        pc: String,
        /// Placement relative to `<anchor>`.
        #[arg(value_enum)]
        relation: CliLayoutRelation,
        /// Anchor PC name.
        anchor: String,
    },
    /// Remove a PC from the trust store and layout.
    Remove {
        /// Peer name or fingerprint to remove.
        pc: String,
    },
    /// Configuration tools.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
}

#[derive(Debug, Args)]
struct DaemonArgs {
    /// Path to user-authored config.ctmt (read-only for the core).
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
enum ConfigCommand {
    /// Validate `.ctmt` configuration files without applying them.
    Check {
        /// Optional paths to `.ctmt` files (defaults to `config.ctmt` and its `rule_files`).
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

fn run_daemon(args: DaemonArgs, ipc_override: Option<PathBuf>) -> Result<(), String> {
    if args.max_grab == Some(0) {
        return Err("--max-grab must be at least 1 second".to_string());
    }
    let ipc_ep = ipc_override.map(IpcEndpoint::from_path);
    let mut cfg = DaemonConfig::load(
        args.config,
        args.state,
        args.trust_store,
        ipc_ep,
        args.name,
        args.listen,
    )
    .map_err(|e| e.to_string())?;
    cfg.enable_mdns = !args.no_mdns;
    cfg.max_grab = args.max_grab.map(Duration::from_secs);

    let name = cfg.device_name.clone();
    let max_grab = cfg.max_grab;
    let daemon = start_platform_daemon(cfg).map_err(|e| e.to_string())?;

    println!("omniput daemon `{name}` started");
    println!("  UDP listen : {}", daemon.local_addr());
    println!("  Fingerprint: {}", daemon.local_fingerprint());
    println!("  IPC        : {}", daemon.ipc_endpoint());
    if let Some(d) = max_grab {
        println!(
            "  Safety     : --max-grab {}s active (any grab releases automatically)",
            d.as_secs()
        );
    }

    // Block with zero CPU until terminated.
    let (_tx, rx) = mpsc::channel::<()>();
    let _ = rx.recv();
    drop(daemon);
    Ok(())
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
    Ok(())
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
                        "\nPairing request with `{}` ({}, fp={})\nVerification code: {}",
                        req.peer_name, req.addr, req.peer_fingerprint, req.code
                    );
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

fn check_single_file(path: &Path, out: &mut dyn Write, err_out: &mut dyn Write) -> bool {
    let src = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(io_err) => {
            let _ = writeln!(err_out, "{}: {io_err}", path.display());
            return false;
        }
    };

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
        return all_ok;
    }

    check_rule_file(path, out, err_out)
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

fn check_files(files: &[PathBuf], out: &mut dyn Write, err_out: &mut dyn Write) -> bool {
    if files.is_empty() {
        let path = match default_user_config_path() {
            Ok(p) => p,
            Err(err) => {
                let _ = writeln!(err_out, "{err}");
                return false;
            }
        };
        match UserConfig::load_optional(&path) {
            Ok(None) => {
                let _ = writeln!(
                    out,
                    "{}: not present (using built-in defaults)",
                    path.display()
                );
                return true;
            }
            Ok(Some(cfg)) => {
                let _ = writeln!(
                    out,
                    "{}: ok (user config, device_name={})",
                    path.display(),
                    cfg.effective_device_name()
                );
                let mut all_ok = true;
                for rule_path in cfg.resolved_rule_files(&path) {
                    if !check_rule_file(&rule_path, out, err_out) {
                        all_ok = false;
                    }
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
    for path in files {
        if !check_single_file(path, out, err_out) {
            all_ok = false;
        }
    }
    all_ok
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();

    let res: Result<(), String> = match cli.command {
        Command::Daemon(args) => {
            drop(stdout);
            run_daemon(args, cli.ipc)
        }
        Command::Config {
            command: ConfigCommand::Check { files },
        } => {
            if check_files(&files, &mut stdout, &mut stderr) {
                return ExitCode::SUCCESS;
            }
            return ExitCode::FAILURE;
        }
        other => {
            match resolve_ipc_endpoint(cli.ipc) {
                Err(e) => Err(e),
                Ok(ep) => match other {
                    Command::Status => run_status(&ep, &mut stdout),
                    Command::Peers => run_peers(&ep, &mut stdout),
                    Command::Pair(pair) => {
                        let stdin_lines = StdinLines::spawn();
                        match (pair.subcommand, pair.target) {
                        (Some(PairSubcommand::Accept { secs }), None) => run_pairing_session(
                            &ep,
                            PairingMode::Accept { secs },
                            &stdin_lines,
                            &mut stdout,
                        ),
                        (None, Some(target)) => run_pairing_session(
                            &ep,
                            PairingMode::Initiate { target },
                            &stdin_lines,
                            &mut stdout,
                        ),
                        _ => Err("specify either `omniput pair accept` or `omniput pair <name|address>`".to_string()),
                    }
                    }
                    Command::Go { pc } => run_go(&ep, pc, &mut stdout),
                    Command::Home => run_home(&ep, &mut stdout),
                    Command::Layout {
                        pc,
                        relation,
                        anchor,
                    } => run_layout(&ep, pc, relation, anchor, &mut stdout),
                    Command::Remove { pc } => run_remove(&ep, pc, &mut stdout),
                    Command::Daemon(_) | Command::Config { .. } => unreachable!(),
                },
            }
        }
    };

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            let _ = writeln!(stderr, "error: {msg}");
            ExitCode::FAILURE
        }
    }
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
    use omniput_core::CoreDaemon;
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
        assert!(matches!(
            Cli::try_parse_from(["omniput", "daemon", "--max-grab", "10"])
                .unwrap()
                .command,
            Command::Daemon(DaemonArgs {
                max_grab: Some(10),
                ..
            })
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
                command: ConfigCommand::Check { ref files }
            } if files.is_empty()
        ));
    }

    #[test]
    fn cli_parses_config_check_files() {
        let cli = Cli::try_parse_from(["omniput", "config", "check", "a.ctmt", "b.ctmt"]).unwrap();
        let Command::Config {
            command: ConfigCommand::Check { files },
        } = cli.command
        else {
            panic!("expected Config Check");
        };
        assert_eq!(
            files,
            vec![PathBuf::from("a.ctmt"), PathBuf::from("b.ctmt")]
        );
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
            std::slice::from_ref(&valid_path),
            &mut out,
            &mut err
        ));
        assert!(String::from_utf8(out).unwrap().contains("ok (1 rule(s))"));
        assert!(err.is_empty());

        let mut out = Vec::new();
        let mut err = Vec::new();
        assert!(!check_files(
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

    #[derive(Debug)]
    struct DummyErr;
    impl std::fmt::Display for DummyErr {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("dummy")
        }
    }
    impl std::error::Error for DummyErr {}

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
        fn set_release_cursor_hint(&mut self, _edge: Edge, _position: f64) {}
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
                net,
                user_config: UserConfig::default(),
                config_path: None,
                state_path: dir.join(format!("{name}.state.ctmt")),
                trust_path: dir.join(format!("{name}.trust.ctmt")),
                ipc_endpoint: ep,
                enable_mdns: false,
                max_grab: None,
                idle_dispatch_step: Duration::from_millis(15),
                grab_dispatch_step: Duration::from_millis(15),
            }
        };

        let mut daemon_a = CoreDaemon::start(
            make_cfg("laptop"),
            || Ok(IdleCap(std::marker::PhantomData)),
            || Ok(IdleEmit(std::marker::PhantomData)),
        )
        .unwrap();
        let mut daemon_b = CoreDaemon::start(
            make_cfg("desktop"),
            || Ok(IdleCap(std::marker::PhantomData)),
            || Ok(IdleEmit(std::marker::PhantomData)),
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
}
