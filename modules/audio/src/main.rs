//! `omniput-audio`: peer-to-peer encrypted UDP audio sharing module for omniput.
//!
//! Connects to `omniput-core` via `omniput-module-sdk` to obtain peer IP
//! candidates and per-module derived 32-byte keys, exchanges UDP port
//! capabilities via `send_message`, and streams encrypted PCM frames directly
//! between peers over UDP.

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod audio_io;
mod vaudio_win;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::Parser;
use omniput_audio_core::{
    AUDIO_MODULE_NAME, AUDIO_PROTOCOL_VERSION, AudioCodec, AudioConfig, AudioControlHello,
    JitterBuffer, open_audio_packet, parse_and_validate_config, seal_audio_packet,
};
use omniput_module_sdk::{IpcEndpoint, ModuleClient, ModuleEvent, ModuleOptions, PeerState};

const MARKER_MAGIC: [u8; 16] = *b"OMNIPUT_BIN_V1\x00\x01";
const MARKER_KIND_AUDIO: u8 = b'A';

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
    build_binary_marker(MARKER_KIND_AUDIO, env!("CARGO_PKG_VERSION").as_bytes());

#[derive(Debug, Parser)]
#[command(
    name = "omniput-audio",
    version,
    about = "Encrypted UDP audio sharing module for omniput"
)]
struct AudioCli {
    /// Override local IPC socket (Unix) or named pipe (Windows).
    #[arg(long, value_name = "PATH")]
    ipc: Option<PathBuf>,
}

#[derive(Debug, Clone)]
struct PeerTransport {
    ips: Vec<IpAddr>,
    key: Option<[u8; 32]>,
    udp_port: Option<u16>,
    peer_listens: bool,
}

type PeerTable = Arc<Mutex<HashMap<String, PeerTransport>>>;

fn update_peer_from_state(table: &PeerTable, peer: &PeerState) {
    let ips: Vec<IpAddr> = peer
        .peer_addrs
        .iter()
        .filter_map(|s| s.parse::<SocketAddr>().ok().map(|sa| sa.ip()))
        .collect();
    let mut guard = table.lock().unwrap();
    let entry = guard
        .entry(peer.fingerprint.clone())
        .or_insert(PeerTransport {
            ips: Vec::new(),
            key: None,
            udp_port: None,
            peer_listens: false,
        });
    entry.ips = ips;
    entry.key = if peer.connected {
        peer.module_key
    } else {
        None
    };
    if !peer.connected {
        entry.udp_port = None;
    }
}

fn send_hello(client: &ModuleClient, peer_fp: &str, udp_port: u16, cfg: &AudioConfig) {
    let hello = AudioControlHello {
        udp_port,
        sample_rate: cfg.sample_rate,
        channels: cfg.channels,
        send: cfg.send,
        listen: cfg.listen,
    };
    let _ = client.send_message(peer_fp, &hello.encode());
}

fn main() {
    let cli = AudioCli::parse();
    let mut options = ModuleOptions::new(AUDIO_MODULE_NAME, AUDIO_PROTOCOL_VERSION)
        .with_validator(|sec| parse_and_validate_config(sec).err().unwrap_or_default());
    if let Some(path) = cli.ipc {
        options = options.with_endpoint(IpcEndpoint::from_path(path));
    }

    let client = match ModuleClient::connect(options) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("omniput-audio: failed to connect to omniput-daemon: {err}");
            return;
        }
    };

    let mut active_cfg = AudioConfig::default();
    let socket = Arc::new(
        UdpSocket::bind(("0.0.0.0", active_cfg.listen_port))
            .expect("omniput-audio: failed to bind UDP socket"),
    );
    let _ = socket.set_read_timeout(Some(Duration::from_millis(200)));
    let local_udp_port = socket.local_addr().map(|a| a.port()).unwrap_or(0);

    let peers: PeerTable = Arc::new(Mutex::new(HashMap::new()));
    let jitter = Arc::new(Mutex::new(JitterBuffer::new(
        active_cfg.jitter_frames as usize,
    )));
    let active_cfg_shared = Arc::new(Mutex::new(active_cfg.clone()));

    // Spawn UDP receiver thread.
    {
        let sock = Arc::clone(&socket);
        let peers_rx = Arc::clone(&peers);
        let jitter_rx = Arc::clone(&jitter);
        let cfg_rx = Arc::clone(&active_cfg_shared);
        std::thread::Builder::new()
            .name("audio-udp-rx".into())
            .spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    let Ok((len, src)) = sock.recv_from(&mut buf) else {
                        continue;
                    };
                    let cfg = cfg_rx.lock().unwrap().clone();
                    if !cfg.enabled || !cfg.listen {
                        continue;
                    }
                    let keys: Vec<[u8; 32]> = {
                        let g = peers_rx.lock().unwrap();
                        g.values()
                            .filter(|p| p.ips.is_empty() || p.ips.contains(&src.ip()))
                            .filter_map(|p| p.key)
                            .collect()
                    };
                    for key in keys {
                        if let Ok(pkt) = open_audio_packet(&key, &buf[..len]) {
                            if let Ok(mut jb) = jitter_rx.lock() {
                                jb.push(pkt.seq, pkt.samples);
                            }
                            break;
                        }
                    }
                }
            })
            .expect("failed to spawn audio-udp-rx");
    }

    let mut playback_stream: Option<audio_io::AudioPlayback> = None;
    let mut capture_stream: Option<audio_io::AudioCapture> = None;
    let tx_seq = Arc::new(AtomicU64::new(1));

    let reconfigure_streams =
        |cfg: &AudioConfig,
         playback: &mut Option<audio_io::AudioPlayback>,
         capture: &mut Option<audio_io::AudioCapture>| {
            *playback = None;
            *capture = None;
            if let Ok(mut jb) = jitter.lock() {
                *jb = JitterBuffer::new(cfg.jitter_frames as usize);
            }
            if !cfg.enabled {
                return;
            }
            if cfg.listen {
                match audio_io::start_playback(cfg, Arc::clone(&jitter)) {
                    Ok(s) => *playback = Some(s),
                    Err(err) => eprintln!("omniput-audio: playback unavailable: {err}"),
                }
            }
            if cfg.send {
                let sock = Arc::clone(&socket);
                let peers_tx = Arc::clone(&peers);
                let seq_tx = Arc::clone(&tx_seq);
                let channels = cfg.channels as u8;
                match audio_io::start_capture(cfg, move |frame| {
                    let seq = seq_tx.fetch_add(1, Ordering::Relaxed);
                    let targets: Vec<(SocketAddr, [u8; 32])> = {
                        let g = peers_tx.lock().unwrap();
                        g.values()
                            .filter(|p| p.peer_listens)
                            .filter_map(|p| {
                                let port = p.udp_port?;
                                let ip = *p.ips.first()?;
                                let key = p.key?;
                                Some((SocketAddr::new(ip, port), key))
                            })
                            .collect()
                    };
                    for (addr, key) in targets {
                        if let Ok(wire) =
                            seal_audio_packet(&key, AudioCodec::PcmI16Le, channels, seq, &frame)
                        {
                            let _ = sock.send_to(&wire, addr);
                        }
                    }
                }) {
                    Ok(s) => *capture = Some(s),
                    Err(err) => eprintln!("omniput-audio: capture unavailable: {err}"),
                }
            }
        };

    reconfigure_streams(&active_cfg, &mut playback_stream, &mut capture_stream);

    while let Ok(ev) = client.recv_event() {
        match ev {
            ModuleEvent::ConfigUpdated(sec) => {
                if let Ok(cfg) = parse_and_validate_config(&sec) {
                    active_cfg = cfg.clone();
                    *active_cfg_shared.lock().unwrap() = cfg.clone();
                    reconfigure_streams(&active_cfg, &mut playback_stream, &mut capture_stream);
                    for p in client.peers_with_module() {
                        send_hello(&client, &p.fingerprint, local_udp_port, &active_cfg);
                    }
                }
            }
            ModuleEvent::PeerPresence {
                peer,
                same_module_present,
            } => {
                update_peer_from_state(&peers, &peer);
                if same_module_present {
                    send_hello(&client, &peer.fingerprint, local_udp_port, &active_cfg);
                }
            }
            ModuleEvent::MessageReceived {
                peer_fingerprint,
                payload,
                ..
            } => {
                if let Ok(hello) = AudioControlHello::decode(&payload) {
                    let mut g = peers.lock().unwrap();
                    let entry = g.entry(peer_fingerprint).or_insert(PeerTransport {
                        ips: Vec::new(),
                        key: None,
                        udp_port: None,
                        peer_listens: false,
                    });
                    entry.udp_port = Some(hello.udp_port);
                    entry.peer_listens = hello.listen;
                }
            }
            _ => {}
        }
    }
}
