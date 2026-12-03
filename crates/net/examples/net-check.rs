//! Manual LAN verification tool for `omniput-net`.
//!
//! # What it does
//!
//! Runs a self-contained peer check between two machines (Linux and/or Windows)
//! without touching any real input devices (`/dev/input`, `/dev/uinput`,
//! Wayland, or Windows hooks):
//!
//! 1. Loads or creates a persistent cotomet trust store (`trust.ctmt` in the
//!    OS per-user state directory, or `--trust-store <path>`).
//! 2. Binds one UDP socket (default port `24950`, configurable via `--port`)
//!    and advertises `_omniput._udp.local.` via mDNS/DNS-SD (unless `--no-mdns`).
//! 3. Pairs with the remote machine using Noise XX and prints the 6-digit
//!    handshake-bound verification code on both screens, asking `y/N` before
//!    storing the peer key. If already paired, reconnects immediately using
//!    Noise KK.
//! 4. Exchanges synthetic input events (`PointerMotion` and `KeyCode::F13`
//!    press/release) echoed by the accepting side, then prints round-trip
//!    latency percentiles (`min`, `p50`, `p95`, `p99`, `max`) and packet loss.
//!
//! # How to run
//!
//! On machine B (accepting side):
//! ```text
//! cargo run -p omniput-net --example net-check -- --accept --name desktop
//! ```
//!
//! On machine A (initiating side, using mDNS discovery):
//! ```text
//! cargo run -p omniput-net --example net-check -- --name laptop
//! ```
//!
//! Or with manual IP:port (works without mDNS):
//! ```text
//! cargo run -p omniput-net --example net-check -- --name laptop --connect 192.168.1.10:24950 --no-mdns
//! ```
//!
//! # How it stops
//!
//! - The initiating side exits automatically once all synthetic probes are
//!   exchanged and the latency/loss report has been printed.
//! - The accepting side exits cleanly when the peer disconnects/times out,
//!   when `q` + Enter is typed, or on `Ctrl+C` (no input devices are ever grabbed).
//!
//! # Firewall ports to open
//!
//! - **UDP `24950`** (or the custom `--port` passed on the CLI): inbound and
//!   outbound traffic for Noise-encrypted handshakes, input events, and keepalives.
//! - **UDP `5353`** (multicast `224.0.0.251` / `ff02::fb`): required only if
//!   using automatic mDNS/DNS-SD discovery; omit if passing `--connect <ip:port> --no-mdns`.

use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use omniput_net::{
    DEFAULT_PORT, DiscoveredPeer, Fingerprint, MdnsDiscovery, NetConfig, NetEvent, NetNode,
    SendScratch, ServiceAdvertisement, TrustStore, default_trust_store_path,
    discovery::DiscoveryEvent,
};
use omniput_proto::{Event, KeyCode, KeyState};

struct CliArgs {
    accept: bool,
    device_name: String,
    port: u16,
    connect: Option<SocketAddr>,
    no_mdns: bool,
    count: usize,
    trust_store: Option<PathBuf>,
}

fn parse_args() -> Result<CliArgs, String> {
    let mut accept = false;
    let mut device_name = default_device_name();
    let mut port = DEFAULT_PORT;
    let mut connect = None;
    let mut no_mdns = false;
    let mut count = 200usize;
    let mut trust_store = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--accept" => accept = true,
            "--no-mdns" => no_mdns = true,
            "--name" => {
                device_name = args
                    .next()
                    .ok_or_else(|| "--name requires a value".to_string())?;
            }
            "--port" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--port requires a value".to_string())?;
                port = v.parse().map_err(|_| format!("invalid port `{v}`"))?;
            }
            "--connect" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--connect requires <ip:port>".to_string())?;
                connect = Some(
                    v.parse()
                        .map_err(|_| format!("invalid socket addr `{v}`"))?,
                );
            }
            "--count" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--count requires a number".to_string())?;
                count = v
                    .parse::<usize>()
                    .ok()
                    .filter(|&n| n > 0)
                    .ok_or_else(|| format!("invalid count `{v}`"))?;
            }
            "--trust-store" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--trust-store requires a path".to_string())?;
                trust_store = Some(PathBuf::from(v));
            }
            "--help" | "-h" => {
                println!(
                    "Usage: net-check [--accept] [--name NAME] [--port PORT] [--connect IP:PORT] [--no-mdns] [--count N] [--trust-store PATH]"
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }

    Ok(CliArgs {
        accept,
        device_name,
        port,
        connect,
        no_mdns,
        count,
        trust_store,
    })
}

fn default_device_name() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| format!("omniput-{}", std::process::id()))
}

fn prompt_confirm(prompt: &str) -> bool {
    print!("{prompt} ");
    let _ = io::stdout().flush();
    let mut line = String::new();
    if io::stdin().lock().read_line(&mut line).is_err() {
        return false;
    }
    is_yes(&line)
}

/// Like [`prompt_confirm`], but takes the answer from the responder's single
/// stdin reader. Two readers on one stdin race for each line, so the
/// responder must never call [`prompt_confirm`].
fn prompt_confirm_from(lines: &mpsc::Receiver<String>, prompt: &str) -> bool {
    print!("{prompt} ");
    let _ = io::stdout().flush();
    lines.recv().is_ok_and(|line| is_yes(&line))
}

fn is_yes(line: &str) -> bool {
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = match parse_args() {
        Ok(a) => a,
        Err(msg) => {
            eprintln!("Argument error: {msg}");
            std::process::exit(2);
        }
    };

    let trust_path = match args.trust_store {
        Some(p) => p,
        None => default_trust_store_path()?,
    };
    let trust = TrustStore::load_or_create(trust_path.clone(), &args.device_name)?;

    let mut cfg = NetConfig::new(args.device_name.clone());
    cfg.listen_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), args.port);

    let (mut node, events) = NetNode::bind(cfg, trust)?;
    let local_fp = node.local_fingerprint();
    println!(
        "Node `{}` listening on {}",
        args.device_name,
        node.local_addr()
    );
    println!("Local fingerprint: {local_fp}");
    println!("Trust store: {}", trust_path.display());

    let mut mdns = None;
    let mut adv_fullname = None;
    let mut browse_rx = None;

    if !args.no_mdns {
        let daemon = MdnsDiscovery::new()?;
        let adv = ServiceAdvertisement::new(
            args.device_name.clone(),
            node.local_addr().port(),
            local_fp,
            Vec::new(),
        )?;
        let fullname = daemon.advertise(&adv)?;
        println!("Advertising mDNS service `{fullname}`");
        if !args.accept && args.connect.is_none() {
            browse_rx = Some(daemon.browse()?);
        }
        adv_fullname = Some(fullname);
        mdns = Some(daemon);
    }

    if args.accept {
        run_responder(&node, &events)?;
    } else {
        run_initiator(&node, &events, args.connect, browse_rx.as_ref(), args.count)?;
    }

    if let (Some(daemon), Some(fullname)) = (mdns, adv_fullname) {
        let _ = daemon.unadvertise(&fullname);
        let _ = daemon.shutdown();
    }
    node.shutdown();
    Ok(())
}

fn run_responder(
    node: &NetNode,
    events: &mpsc::Receiver<NetEvent>,
) -> Result<(), Box<dyn std::error::Error>> {
    node.open_default_pairing_window();
    println!(
        "Pairing window open for 120s. Waiting for peer (type `q` + Enter or Ctrl+C to stop)..."
    );

    // The only reader of stdin: both `q` and the pairing answer come through
    // this channel.
    let (line_tx, line_rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let stdin = io::stdin();
        for line in stdin.lock().lines().map_while(Result::ok) {
            if line_tx.send(line).is_err() {
                break;
            }
        }
    });

    let mut scratch = SendScratch::new();
    let mut active_peer: Option<Fingerprint> = None;

    loop {
        if line_rx
            .try_iter()
            .any(|line| line.trim().eq_ignore_ascii_case("q"))
        {
            println!("Stopping responder.");
            break;
        }
        match events.recv_timeout(Duration::from_millis(50)) {
            Ok(NetEvent::PairingRequested {
                id,
                addr,
                peer_name,
                peer_fingerprint,
                code,
                ..
            }) => {
                println!(
                    "\nPairing request from `{peer_name}` ({addr}, fp={peer_fingerprint})\nVerification code: {code}"
                );
                let ok = prompt_confirm_from(
                    &line_rx,
                    "Does the code match on the other screen? [y/N]:",
                );
                node.respond_pairing(id, ok)?;
            }
            Ok(NetEvent::PairingSucceeded { peer, addr, .. }) => {
                println!("Paired with `{}` ({addr})", peer.name);
                active_peer = Some(peer.fingerprint);
            }
            Ok(NetEvent::PairingFailed { reason, .. }) => {
                println!("Pairing failed: {reason:?}");
            }
            Ok(NetEvent::PeerConnected { peer, addr }) => {
                println!("Peer connected: {peer} ({addr})");
                active_peer = Some(peer);
            }
            Ok(NetEvent::InputReceived { peer, event, .. }) => {
                // Echo synthetic input event back to the initiator to measure RTT.
                let _ = node.send_input(&peer, event, &mut scratch);
            }
            Ok(NetEvent::PeerLivenessLost { peer }) => {
                println!("Peer {peer} liveness lost (would release all held keys).");
                if active_peer == Some(peer) {
                    break;
                }
            }
            Ok(NetEvent::PeerDisconnected { peer, reason, .. }) => {
                println!("Peer {peer} disconnected: {reason}");
                if active_peer == Some(peer) {
                    break;
                }
            }
            Ok(
                NetEvent::PeerAddrChanged { .. }
                | NetEvent::TransientSocketError { .. }
                | NetEvent::UnknownSessionPacketsDropped { .. }
                | NetEvent::PongReceived { .. }
                | NetEvent::GroupStateSyncReceived { .. }
                | NetEvent::FocusEnterReceived { .. }
                | NetEvent::FocusLeaveReceived { .. }
                | NetEvent::FocusReturnReceived { .. }
                | NetEvent::EdgeReachedReceived { .. }
                | NetEvent::PointerSettingsReceived { .. }
                | NetEvent::PointerMeasureStartReceived { .. }
                | NetEvent::PointerMeasureResultReceived { .. }
                | NetEvent::ModulePresenceReceived { .. }
                | NetEvent::ModuleMessageReceived { .. }
                | NetEvent::ModuleMessageDropped { .. }
                | NetEvent::ModuleBlobIncoming { .. }
                | NetEvent::ModuleBlobProgress { .. }
                | NetEvent::ModuleBlobReceived { .. }
                | NetEvent::ModuleBlobFinished { .. }
                | NetEvent::SystemResumed,
            ) => {}
            Ok(NetEvent::FatalError { worker, detail }) => {
                eprintln!("Fatal net error in {worker}: {detail}");
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

fn run_initiator(
    node: &NetNode,
    events: &mpsc::Receiver<NetEvent>,
    manual_addr: Option<SocketAddr>,
    browse_rx: Option<&mpsc::Receiver<DiscoveryEvent>>,
    count: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let (target_addr, discovered_fp) = match manual_addr {
        Some(addr) => (addr, None),
        None => discover_target(node.local_fingerprint(), browse_rx)?,
    };

    let trusted = node.trusted_peers();
    let existing = discovered_fp
        .and_then(|fp| trusted.iter().find(|p| p.fingerprint == fp))
        .or_else(|| trusted.iter().find(|p| p.last_addr == Some(target_addr)));

    let peer_fp = if let Some(peer) = existing {
        println!(
            "Peer `{}` ({}) already trusted; connecting via Noise KK...",
            peer.name, peer.fingerprint
        );
        node.connect_peer(&peer.fingerprint, target_addr)?;
        wait_connected(events, peer.fingerprint)?
    } else {
        println!("Initiating Noise XX pairing with {target_addr}...");
        let id = node.start_pairing(target_addr)?;
        wait_pairing_and_connect(node, events, id)?
    };

    println!("Connected to {peer_fp}. Sending {count} synthetic input probes...");
    let mut scratch = SendScratch::new();
    let mut rtts = Vec::with_capacity(count);
    let mut lost = 0usize;

    for i in 0..count {
        let ev = if i.is_multiple_of(2) {
            Event::PointerMotion {
                dx: (i as i32) + 1,
                dy: 0,
            }
        } else {
            let state = if (i / 2).is_multiple_of(2) {
                KeyState::Press
            } else {
                KeyState::Release
            };
            Event::Key {
                code: KeyCode::F13,
                state,
            }
        };

        let sent_at = Instant::now();
        node.send_input(&peer_fp, ev, &mut scratch)?;

        let deadline = sent_at + Duration::from_millis(500);
        let mut echoed = false;
        while Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(Instant::now());
            match events.recv_timeout(rem) {
                Ok(NetEvent::InputReceived { peer, event, .. })
                    if peer == peer_fp && event == ev =>
                {
                    rtts.push(sent_at.elapsed());
                    echoed = true;
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        if !echoed {
            lost += 1;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    print_latency_summary(count, lost, &mut rtts);
    Ok(())
}

fn discover_target(
    local_fp: Fingerprint,
    browse_rx: Option<&mpsc::Receiver<DiscoveryEvent>>,
) -> Result<(SocketAddr, Option<Fingerprint>), Box<dyn std::error::Error>> {
    let rx = browse_rx.ok_or("pass --connect <ip:port> when --no-mdns is set")?;
    println!("Browsing for `_omniput._udp.local.` peers via mDNS (10s)...");
    let mut seen: HashMap<Fingerprint, DiscoveredPeer> = HashMap::new();
    let deadline = Instant::now() + Duration::from_secs(10);

    while Instant::now() < deadline {
        let rem = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(200));
        if let Ok(DiscoveryEvent::PeerDiscovered(peer)) = rx.recv_timeout(rem)
            && peer.fingerprint != local_fp
            && !seen.contains_key(&peer.fingerprint)
            && let Some(addr) = peer.preferred_addr()
        {
            println!(
                "Discovered `{}` at {addr} (fp={})",
                peer.device_name, peer.fingerprint
            );
            seen.insert(peer.fingerprint, peer);
            if seen.len() == 1 {
                // Wait briefly for any additional peers, then proceed.
                std::thread::sleep(Duration::from_millis(300));
                while let Ok(DiscoveryEvent::PeerDiscovered(extra)) = rx.try_recv() {
                    if extra.fingerprint != local_fp {
                        seen.entry(extra.fingerprint).or_insert(extra);
                    }
                }
                break;
            }
        }
    }

    if seen.is_empty() {
        return Err("no remote omniput peers discovered via mDNS".into());
    }
    let mut list: Vec<DiscoveredPeer> = seen.into_values().collect();
    list.sort_by(|a, b| a.device_name.cmp(&b.device_name));
    if list.len() == 1 {
        let peer = &list[0];
        return Ok((
            peer.preferred_addr().ok_or("peer has no IP address")?,
            Some(peer.fingerprint),
        ));
    }

    println!("Select a peer:");
    for (idx, peer) in list.iter().enumerate() {
        println!(
            "  [{idx}] {} ({:?}, fp={})",
            peer.device_name,
            peer.preferred_addr(),
            peer.fingerprint
        );
    }
    print!("Index [0]: ");
    let _ = io::stdout().flush();
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    let idx: usize = if line.trim().is_empty() {
        0
    } else {
        line.trim().parse()?
    };
    let chosen = list.get(idx).ok_or("selection out of range")?;
    Ok((
        chosen.preferred_addr().ok_or("peer has no IP address")?,
        Some(chosen.fingerprint),
    ))
}

fn wait_connected(
    events: &mpsc::Receiver<NetEvent>,
    expected: Fingerprint,
) -> Result<Fingerprint, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(rem)? {
            NetEvent::PeerConnected { peer, .. } if peer == expected => return Ok(peer),
            NetEvent::PeerDisconnected { peer, reason, .. } if peer == expected => {
                return Err(format!("connection failed: {reason}").into());
            }
            _ => {}
        }
    }
    Err("timed out waiting for Noise KK connection".into())
}

fn wait_pairing_and_connect(
    node: &NetNode,
    events: &mpsc::Receiver<NetEvent>,
    id: omniput_net::PairingId,
) -> Result<Fingerprint, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(rem)? {
            NetEvent::PairingRequested {
                id: req_id,
                peer_name,
                peer_fingerprint,
                code,
                ..
            } if req_id == id => {
                println!(
                    "\nPairing with `{peer_name}` (fp={peer_fingerprint})\nVerification code: {code}"
                );
                let ok = prompt_confirm("Does the code match on the other screen? [y/N]:");
                node.respond_pairing(req_id, ok)?;
            }
            NetEvent::PairingSucceeded {
                id: ok_id, peer, ..
            } if ok_id == id => {
                println!("Pairing succeeded with `{}`.", peer.name);
                return Ok(peer.fingerprint);
            }
            NetEvent::PairingFailed {
                id: fail_id,
                reason,
                ..
            } if fail_id == Some(id) => {
                return Err(format!("pairing failed: {reason:?}").into());
            }
            _ => {}
        }
    }
    Err("timed out waiting for pairing completion".into())
}

fn print_latency_summary(sent: usize, lost: usize, rtts: &mut [Duration]) {
    let received = rtts.len();
    let loss_pct = (lost as f64 / sent as f64) * 100.0;
    println!("\n=== Synthetic Input Check Summary ===");
    println!("Sent: {sent}, Echoed: {received}, Lost: {lost} ({loss_pct:.2}%)");
    if rtts.is_empty() {
        return;
    }
    rtts.sort_unstable();
    let percentile = |p: f64| -> f64 {
        let idx = ((p / 100.0) * (rtts.len().saturating_sub(1) as f64)).round() as usize;
        rtts[idx].as_secs_f64() * 1000.0
    };
    let min_ms = rtts[0].as_secs_f64() * 1000.0;
    let max_ms = rtts[rtts.len() - 1].as_secs_f64() * 1000.0;
    println!(
        "RTT (ms): min={min_ms:.3}  p50={:.3}  p95={:.3}  p99={:.3}  max={max_ms:.3}",
        percentile(50.0),
        percentile(95.0),
        percentile(99.0),
    );
}
