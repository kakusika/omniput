//! `omniput-net`: encrypted UDP transport, reliable key/button state delivery,
//! Noise XX/KK pairing, persistent trust store, and mDNS/DNS-SD discovery.
//!
//! # Architecture & Design Decisions
//!
//! - **Single UDP socket per process:** [`NetNode`] binds one UDP socket (default
//!   port [`DEFAULT_PORT`] = `24950`, configurable via [`NetConfig::listen_addr`])
//!   shared across all remote peers. Port `24950` sits in the unassigned IANA
//!   user-port range.
//! - **Noise suite and handshake patterns (`snow`):** Uses
//!   `Noise_XX_25519_ChaChaPoly_BLAKE2s` for first-time pairing (where static
//!   keys are exchanged and verified by a 6-digit handshake-bound code) and
//!   `Noise_KK_25519_ChaChaPoly_BLAKE2s` for all subsequent connections (where
//!   unknown static keys are rejected immediately). Both bind a fixed protocol
//!   prologue (`b"omniput-noise-v1"`).
//! - **Outer datagram framing & anti-replay:** Transport packets carry a 14-byte
//!   outer header (`[version: u8, kind: u8, dst_session_id: u32 BE, counter: u64 BE]`)
//!   authenticated as Noise AEAD `authtext` (AAD). Receivers check the 64-bit
//!   counter against a 2048-bit sliding [`replay::ReplayWindow`] **before** AEAD
//!   decryption and commit the counter **only after** tag verification succeeds,
//!   preventing unauthenticated window-advancement DoS. Handshakes carry a random
//!   non-zero `session_id` so re-handshakes and roaming peer addresses never
//!   collide with stale packets from prior sessions.
//! - **Hot-path allocation & threading:**
//!   - [`NetNode::send_input`] encodes into caller-reused [`SendScratch`] buffers
//!     and encrypts via `snow::StatelessTransportState` without per-event heap
//!     allocations or blocking on the network.
//!   - One dedicated receive thread blocks on `UdpSocket::recv_from` (woken cleanly
//!     on shutdown via a local loopback wake datagram, never polling).
//!   - One background timer thread drives handshake retransmission, reliable
//!     key/button retransmission, periodic held-state snapshots, keepalives, and
//!     liveness timeout detection.
//! - **Reliable key/button delivery:** Motion and scroll events use
//!   fire-and-forget `omniput.input.v1.InputEvent`. Key/button press and release
//!   transitions use `ReliableEvent` with monotonic sequence numbers, explicit
//!   `Ack`s, an in-order receiver reorder buffer, and periodic `HeldStateSnapshot`
//!   reconciliation. Stale snapshots (`snap_seq < next_seq`) and duplicate
//!   events never trigger spurious presses or releases.
//! - **Pairing & Trust Store:** Pairing requires an explicit time-limited window
//!   ([`PAIRING_WINDOW_DURATION`] = 2 minutes) on the accepting side, derives a
//!   uniform 6-digit code from the Noise `handshake_hash` via BLAKE2s rejection
//!   sampling, and requires explicit confirmation on **both** sides via an
//!   API event/callback ([`NetNode::respond_pairing`], never reading stdin).
//!   The trust store is serialized as cotomet (`.ctmt`) via `omniput-config`,
//!   written atomically (`tmp` + `fsync` + `rename`) with `0o600`/`0o700`
//!   permissions on Unix, and supports both direct (`TrustScope::Direct`) and
//!   group-introduced (`TrustScope::Group`) peers in `TrustMode::Group`.
//! - **Group control sync & KK tie-breaking:** `PairMetadata` carries optional
//!   group identity during Noise XX, multi-candidate KK probes share one
//!   handshake `session_id` and ephemeral key per round, simultaneous Noise KK
//!   handshakes resolve deterministically by comparing static-key fingerprints
//!   regardless of source address, responder KK sessions stay staged until
//!   confirmed by the initiator's first authenticated transport packet (so stale
//!   `M1`/`M2` or old-session `Disconnect` packets never disrupt an active
//!   session), and [`NetNode::send_group_sync`] reliably delivers `GroupStateSync` snapshots
//!   over the authenticated Noise control channel with `GroupStateAck`
//!   retransmission on the background timer thread.
//! - **Bidirectional edge-crossing & target return control:**
//!   [`NetNode::send_focus_enter`], [`NetNode::send_focus_leave`],
//!   [`NetNode::send_edge_reached`], and [`NetNode::send_focus_return`] reliably
//!   deliver `FocusEnter`, `FocusLeave`, `EdgeReached`, and `FocusReturn` control
//!   messages over the authenticated Noise control channel (retransmitted at
//!   `reliable_retransmit_interval` until acknowledged via `FocusControlAck` /
//!   `EdgeReachedAck` / `FocusReturnAck`, with per-session sequence deduplication).
//! - **Discovery:** Uses `mdns-sd` (`default-features = false`, zero async
//!   runtime) to advertise/discover `_omniput._udp.local.` with protocol version,
//!   device name, and public-key fingerprint in TXT records. Pure record
//!   building and parsing live in [`discovery`] and are tested without multicast.

pub mod addrs;
pub mod clock;
pub mod discovery;
pub mod module;
pub mod node;
pub mod pairing;
pub mod reliable;
pub mod replay;
pub mod trust;
pub mod wire;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use thiserror::Error;

/// Default UDP port for omniput peer communication (configurable via
/// [`NetConfig::listen_addr`]).
///
/// Chosen in the unassigned IANA user-port range, distinct from legacy KVM
/// tools (`24800`), so a single UDP firewall rule covers all omniput peers.
pub const DEFAULT_PORT: u16 = 24950;

/// Wire protocol version carried in handshake and outer transport headers.
pub const PROTOCOL_VERSION: u32 = 2;

/// Noise XX pattern used exclusively for initial pairing.
pub const NOISE_XX_PATTERN: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";

/// Noise KK pattern used for all connections with already-trusted peers.
pub const NOISE_KK_PATTERN: &str = "Noise_KK_25519_ChaChaPoly_BLAKE2s";

/// Fixed Noise prologue binding both XX and KK handshakes to omniput v1.
pub const NOISE_PROLOGUE: &[u8] = b"omniput-noise-v1";

/// Duration the accepting side remains open for incoming Noise XX pairing
/// requests (fixed at 2 minutes per `tmtroot/architecture.tmt`).
pub const PAIRING_WINDOW_DURATION: Duration = Duration::from_secs(120);

/// Default interval for retransmitting unanswered handshake messages
/// (**to be tuned by measurement**).
pub const DEFAULT_HANDSHAKE_RETRANSMIT_INTERVAL: Duration = Duration::from_millis(250);

/// Default bounded total duration for completing a handshake before failing
/// (**to be tuned by measurement**).
pub const DEFAULT_HANDSHAKE_TOTAL_TIMEOUT: Duration = Duration::from_secs(10);

/// Default timeout waiting for both users to confirm the 6-digit pairing code
/// (**to be tuned by measurement**).
pub const DEFAULT_PAIR_CONFIRM_TIMEOUT: Duration = Duration::from_secs(60);

/// Default interval for retransmitting unacknowledged key/button transitions
/// (**to be tuned by measurement**).
pub const DEFAULT_RELIABLE_RETRANSMIT_INTERVAL: Duration = Duration::from_millis(15);

/// Default interval for sending periodic `HeldStateSnapshot` messages
/// (**to be tuned by measurement**).
pub const DEFAULT_HELD_SNAPSHOT_INTERVAL: Duration = Duration::from_millis(250);

/// Default keepalive ping interval when a session is otherwise idle
/// (**to be tuned by measurement**).
pub const DEFAULT_KEEPALIVE_INTERVAL: Duration = Duration::from_millis(500);

/// Default silence threshold after which a peer is declared unreachable so the
/// caller releases all held keys and buttons (**to be tuned by measurement**).
pub const DEFAULT_LIVENESS_TIMEOUT: Duration = Duration::from_millis(2000);

/// Outgoing transport counter threshold at which a proactive KK re-handshake
/// is triggered before hitting the Noise nonce limit.
pub const DEFAULT_COUNTER_REKEY_THRESHOLD: u64 = 1 << 60;

/// Hard Noise nonce ceiling; nonce `u64::MAX` is forbidden by the Noise spec.
pub const COUNTER_HARD_LIMIT: u64 = u64::MAX - 1;

/// Explicit timing parameters for transport, reliability, and liveness.
///
/// Every duration below is **to be tuned by measurement** once end-to-end
/// input pipeline telemetry is available; defaults are chosen for responsive
/// LAN KVM operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimingConfig {
    /// Interval between handshake message retransmissions (to be tuned by measurement).
    pub handshake_retransmit_interval: Duration,
    /// Total bounded time allowed for a handshake to finish (to be tuned by measurement).
    pub handshake_total_timeout: Duration,
    /// Time allowed for both sides to confirm the 6-digit pairing code (to be tuned by measurement).
    pub pair_confirm_timeout: Duration,
    /// Retransmission interval for unacknowledged key/button events (to be tuned by measurement).
    pub reliable_retransmit_interval: Duration,
    /// Periodic interval for sending `HeldStateSnapshot` (to be tuned by measurement).
    pub held_snapshot_interval: Duration,
    /// Keepalive ping interval when idle (to be tuned by measurement).
    pub keepalive_interval: Duration,
    /// Silence duration before emitting [`NetEvent::PeerLivenessLost`] (to be tuned by measurement).
    pub liveness_timeout: Duration,
}

impl Default for TimingConfig {
    fn default() -> Self {
        Self {
            handshake_retransmit_interval: DEFAULT_HANDSHAKE_RETRANSMIT_INTERVAL,
            handshake_total_timeout: DEFAULT_HANDSHAKE_TOTAL_TIMEOUT,
            pair_confirm_timeout: DEFAULT_PAIR_CONFIRM_TIMEOUT,
            reliable_retransmit_interval: DEFAULT_RELIABLE_RETRANSMIT_INTERVAL,
            held_snapshot_interval: DEFAULT_HELD_SNAPSHOT_INTERVAL,
            keepalive_interval: DEFAULT_KEEPALIVE_INTERVAL,
            liveness_timeout: DEFAULT_LIVENESS_TIMEOUT,
        }
    }
}

/// Configuration for binding a [`NetNode`].
#[derive(Debug, Clone)]
pub struct NetConfig {
    /// Local UDP socket address to bind (default `0.0.0.0:24950`).
    pub listen_addr: SocketAddr,
    /// Human-readable device name advertised during pairing and discovery.
    pub device_name: String,
    /// Explicit timing parameters.
    pub timing: TimingConfig,
    /// Counter threshold triggering automatic KK re-handshake.
    pub rekey_counter_limit: u64,
    /// Sending-rate cap in bytes/sec for module blob transfers (`8 MiB/s` default;
    /// `0` disables pacing).
    pub blob_rate_limit_bytes_per_sec: u64,
    /// Core-wide maximum blob size in bytes (`64 MiB` default).
    pub max_blob_bytes: usize,
}

impl NetConfig {
    /// Creates a [`NetConfig`] bound to `0.0.0.0:DEFAULT_PORT` for `device_name`.
    #[must_use]
    pub fn new(device_name: impl Into<String>) -> Self {
        Self {
            listen_addr: SocketAddr::from(([0, 0, 0, 0], DEFAULT_PORT)),
            device_name: device_name.into(),
            timing: TimingConfig::default(),
            rekey_counter_limit: DEFAULT_COUNTER_REKEY_THRESHOLD,
            blob_rate_limit_bytes_per_sec: module::DEFAULT_BLOB_RATE_BYTES_PER_SEC,
            max_blob_bytes: omniput_proto::MAX_BLOB_BYTES,
        }
    }

    /// Returns a [`NetConfig`] bound to an ephemeral loopback port (`127.0.0.1:0`),
    /// useful in tests.
    #[must_use]
    pub fn loopback(device_name: impl Into<String>) -> Self {
        Self {
            listen_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            device_name: device_name.into(),
            timing: TimingConfig::default(),
            rekey_counter_limit: DEFAULT_COUNTER_REKEY_THRESHOLD,
            blob_rate_limit_bytes_per_sec: module::DEFAULT_BLOB_RATE_BYTES_PER_SEC,
            max_blob_bytes: omniput_proto::MAX_BLOB_BYTES,
        }
    }
}

/// Errors produced by `omniput-net`.
#[derive(Debug, Error)]
pub enum NetError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("wire codec error: {0}")]
    Wire(#[from] omniput_proto::WireError),
    #[error("trust store config error: {0}")]
    Config(#[from] omniput_config::ConfigError),
    #[error("noise protocol error: {0}")]
    Noise(#[from] snow::Error),
    #[error("entropy source error: {0}")]
    Random(String),
    #[error("mDNS discovery error: {0}")]
    Mdns(String),
    #[error("invalid datagram framing: {0}")]
    InvalidFrame(&'static str),
    #[error("unknown peer fingerprint `{0}`")]
    UnknownPeer(String),
    #[error("peer `{0}` has no active encrypted session")]
    NotConnected(String),
    #[error("unknown pairing request `{0}`")]
    UnknownPairing(u64),
    #[error("transport counter exhausted; re-handshake in progress")]
    CounterExhausted,
    #[error("reliable send queue full")]
    ReliableQueueFull,
    #[error("trust store error: {0}")]
    Trust(String),
    #[error("invalid module name: {0}")]
    ModuleInvalidName(String),
    #[error("module `{module}` is not registered on peer `{peer}`")]
    ModulePeerAbsent { peer: String, module: String },
    #[error("outbound message queue full for module `{module}` on peer `{peer}`")]
    ModuleQueueFull { peer: String, module: String },
    #[error("module payload size {size} bytes exceeds maximum {max} bytes")]
    ModulePayloadTooLarge { size: usize, max: usize },
    #[error("module transfer busy: {0}")]
    ModuleBusy(String),
    #[error("unknown module blob transfer `{0}`")]
    ModuleTransferNotFound(u64),
    #[error("network node has shut down")]
    Shutdown,
}

/// Optional location override or path wrapper used by trust-store helpers.
pub type TrustPath = PathBuf;

pub use addrs::{
    IpAddrTier, LocalInterfaceAddr, classify_ip_tier, enumerate_local_addr_hints,
    enumerate_local_unicast_ips, filter_usable_interface_ips, is_likely_bridge_ip,
    is_virtual_bridge_interface_name, rank_ip_addrs, rank_peer_candidates,
};
pub use clock::{
    BootTime, Clock, DEFAULT_RESUME_JUMP_THRESHOLD, ManualClock, ResumeDetector, SystemClock,
    system_clock,
};
pub use discovery::{
    DiscoveredPeer, DiscoveryError, MdnsDiscovery, PROTOCOL_VERSION_STR, SERVICE_TYPE,
    ServiceAdvertisement, parse_discovered_peer, validate_device_name,
};
pub use module::{
    BLOB_BURST_BYTES, BLOB_RETRANSMIT_INTERVAL, BLOB_STALL_TIMEOUT, BLOB_WINDOW_CHUNKS,
    DEFAULT_BLOB_RATE_BYTES_PER_SEC, MAX_CONCURRENT_BLOBS_PER_PEER, MAX_MODULE_MSG_QUEUE,
    MAX_TOTAL_BLOB_BUFFER_BYTES, ModuleDropReason, NetBlobOutcome,
};
pub use node::{
    BorderPoint, DEFAULT_TRUST_PERSIST_INTERVAL, DisconnectKind, MAX_PROBE_CANDIDATES, NetEvent,
    NetNode, PairingFailure, PairingId, PairingReplacement, SendScratch, UdpErrorClass,
    classify_udp_recv_error, classify_udp_send_error,
};
pub use omniput_config::{GroupInfo, TrustMode, TrustScope};
pub use omniput_proto::net_wire::net::NetModuleInfo;
pub use omniput_proto::net_wire::net::{FocusReturnReason as NetFocusReturnReason, NetEdge};
pub use pairing::{
    Fingerprint, derive_group_id, derive_module_key, derive_pairing_code, fingerprint_from_pubkey,
};
pub use reliable::{EvdevBitset, ReliableReceiver, ReliableSender};
pub use replay::{REPLAY_WINDOW_BITS, ReplayError, ReplayWindow};
pub use trust::{TrustStore, TrustedPeer, default_trust_store_path};
