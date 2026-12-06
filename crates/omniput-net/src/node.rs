//! Single-socket UDP Noise node, handshake/pairing state machines, hot-path
//! sender, dedicated blocking receiver, and timer/liveness maintenance.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const NET_SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

fn join_thread_bounded(handle: JoinHandle<()>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let mut step = Duration::from_micros(50);
    while !handle.is_finished() {
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        thread::sleep((deadline - now).min(step));
        step = (step * 2).min(Duration::from_millis(5));
    }
    let _ = handle.join();
}

use omniput_config::{GroupInfo, TrustMode, TrustScope};
use omniput_proto::net_wire::net::{
    ControlPacket, Disconnect, DisconnectReason, EdgeReached, EdgeReachedAck, FocusControlAck,
    FocusEnter, FocusLeave, FocusReturn, FocusReturnAck, FocusReturnReason, GroupStateAck,
    GroupStateSync, HandshakePacket, HandshakePattern, HandshakeReject, ModulePresenceAck,
    ModulePresenceUpdate, NetEdge, NetModuleInfo, NetPointerSettings, PairConflictMember,
    PairDecision, PairDecisionAck, PairMetadata, PairPrepare, PairPrepareAck, Ping,
    PointerMeasureResult, PointerMeasureResultAck, PointerMeasureStart, PointerMeasureStartAck,
    PointerSettingsAck, PointerSettingsUpdate, Pong, RejectReason, control_packet,
};
use omniput_proto::wire::input::{Ack, HeldStateSnapshot, InputEvent, InputPacket, input_packet};
use omniput_proto::{
    Event, decode_control_into, decode_handshake, decode_handshake_reject, decode_packet_into,
    decode_pair_metadata, encode_control_into, encode_handshake_into, encode_handshake_reject_into,
    encode_packet_into, encode_pair_metadata_into, from_reliable_event, to_reliable_event,
};
use snow::{HandshakeState, StatelessTransportState};

use crate::clock::{BootTime, Clock, ResumeDetector, system_clock};

use crate::module::{ModuleDropReason, ModuleNetState, NetBlobOutcome};
use crate::pairing::{
    Fingerprint, PairingWindow, derive_module_key, derive_pairing_code, fingerprint_from_pubkey,
};
use crate::reliable::ReliableReceiver;
use crate::reliable::ReliableSender;
use crate::replay::{ReplayError, ReplayWindow};
use crate::trust::{TrustStore, TrustedPeer};
use crate::wire::{
    DecodedDatagram, PacketKind, decrypt_transport_into, encode_transport_frame_into,
    encode_unencrypted_frame_into, parse_datagram,
};
use crate::{
    COUNTER_HARD_LIMIT, NOISE_KK_PATTERN, NOISE_PROLOGUE, NOISE_XX_PATTERN, NetConfig, NetError,
    PAIRING_WINDOW_DURATION, PROTOCOL_VERSION,
};

const RECV_BUF_BYTES: usize = 65536;
const UDP_RECV_BUF_BYTES: usize = 2 * 1024 * 1024;
const UDP_SEND_BUF_BYTES: usize = 512 * 1024;
const MAX_CACHED_HANDSHAKE_REPLIES: usize = 64;
const TIMER_POLL_CAP: Duration = Duration::from_millis(50);
const TRANSIENT_ERROR_REPORT_INTERVAL: Duration = Duration::from_secs(5);
const RECV_TRANSIENT_BACKOFF: Duration = Duration::from_millis(10);
const RECV_WOULDBLOCK_BACKOFF: Duration = Duration::from_millis(5);

/// Minimum interval between disk writes when updating a peer's working address
/// in `trust.ctmt` on handshake or authenticated roaming.
pub const DEFAULT_TRUST_PERSIST_INTERVAL: Duration = Duration::from_secs(5);

/// Maximum number of candidate addresses probed concurrently in one KK
/// reconnect round.
pub const MAX_PROBE_CANDIDATES: usize = 8;

/// Maximum number of unconfirmed responder KK sessions retained concurrently
/// per peer before evicting the oldest staged entry.
const MAX_STAGED_SESSIONS_PER_PEER: usize = 8;

/// Classification for UDP `recv_from` / `send_to` I/O errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UdpErrorClass {
    /// Syscall interrupted (`EINTR`); retry immediately without logging or sleeping.
    RetryImmediate,
    /// Non-blocking / timeout (`WouldBlock`, `TimedOut`); short sleep, no log.
    TransientSilent,
    /// Network or peer condition (network down/unreachable, host unreachable,
    /// connection reset/aborted/refused, address not available, buffer pressure,
    /// oversized datagram); rate-limited log, short sleep, continue.
    TransientNetwork,
    /// Closed/invalid socket or non-recoverable socket error (`EBADF`,
    /// `ENOTSOCK`, `InvalidInput`, etc.); terminates the worker loop fatally.
    Fatal,
}

fn is_transient_raw_os_error(code: i32) -> bool {
    // Platform-specific network/buffer error codes that may not map to a
    // dedicated `ErrorKind` variant on every target.
    matches!(
        code,
        90      // Linux EMSGSIZE
        | 99    // Linux EADDRNOTAVAIL
        | 100   // Linux ENETDOWN
        | 101   // Linux ENETUNREACH
        | 102   // Linux ENETRESET
        | 103   // Linux ECONNABORTED
        | 104   // Linux ECONNRESET
        | 105   // Linux ENOBUFS
        | 111   // Linux ECONNREFUSED
        | 112   // Linux EHOSTDOWN
        | 113   // Linux EHOSTUNREACH
        | 10040 // Windows WSAEMSGSIZE
        | 10049 // Windows WSAEADDRNOTAVAIL
        | 10050 // Windows WSAENETDOWN
        | 10051 // Windows WSAENETUNREACH
        | 10052 // Windows WSAENETRESET
        | 10053 // Windows WSAECONNABORTED
        | 10054 // Windows WSAECONNRESET
        | 10055 // Windows WSAENOBUFS
        | 10061 // Windows WSAECONNREFUSED
        | 10064 // Windows WSAEHOSTDOWN
        | 10065 // Windows WSAEHOSTUNREACH
    )
}

/// Classifies a UDP `recv_from` error into [`UdpErrorClass`].
#[must_use]
pub fn classify_udp_recv_error(err: &std::io::Error) -> UdpErrorClass {
    match err.kind() {
        ErrorKind::Interrupted => UdpErrorClass::RetryImmediate,
        ErrorKind::WouldBlock | ErrorKind::TimedOut => UdpErrorClass::TransientSilent,
        ErrorKind::NetworkDown
        | ErrorKind::NetworkUnreachable
        | ErrorKind::HostUnreachable
        | ErrorKind::ConnectionReset
        | ErrorKind::ConnectionAborted
        | ErrorKind::ConnectionRefused
        | ErrorKind::AddrNotAvailable
        | ErrorKind::OutOfMemory => UdpErrorClass::TransientNetwork,
        _ => {
            if err.raw_os_error().is_some_and(is_transient_raw_os_error) {
                UdpErrorClass::TransientNetwork
            } else {
                UdpErrorClass::Fatal
            }
        }
    }
}

/// Classifies a UDP `send_to` error into [`UdpErrorClass`].
#[must_use]
pub fn classify_udp_send_error(err: &std::io::Error) -> UdpErrorClass {
    match classify_udp_recv_error(err) {
        UdpErrorClass::Fatal => {
            // Local firewall/policy drops (`EACCES`/`EPERM`) on an outbound
            // datagram behave like a dropped packet rather than killing a grab.
            if err.kind() == ErrorKind::PermissionDenied {
                UdpErrorClass::TransientNetwork
            } else {
                UdpErrorClass::Fatal
            }
        }
        other => other,
    }
}

/// Identifier for an in-flight pairing session surfaced to the UI/CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PairingId(pub u64);

/// Existing member with the same name that a confirmed pairing will replace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingReplacement {
    pub name: String,
    pub fingerprint: Fingerprint,
    pub online: bool,
}

/// Reason a pairing attempt failed before storing trust.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairingFailure {
    /// Responder's 2-minute pairing window was closed.
    PairingWindowClosed,
    /// Local user rejected the 6-digit confirmation code.
    LocalRejected,
    /// Remote user rejected the 6-digit confirmation code.
    RemoteRejected,
    /// Handshake or code confirmation timed out.
    TimedOut,
    /// An online member with the same name already exists in the group.
    DuplicateOnlineName(String),
    /// Protocol version mismatch or cryptographic handshake error.
    ProtocolError(String),
}

/// Distinguishes a graceful peer departure from an error or failed handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisconnectKind {
    /// Peer cleanly shut down and notified us.
    Shutdown,
    /// Peer removed this node from its trust store and notified us.
    Removed,
    /// Peer sent an explicit disconnect without a specific code.
    Explicit,
    /// Session or handshake failed due to rejection or timeout.
    Error,
    /// Existing live session was replaced by a new session for the same peer.
    SessionReplaced,
}

/// High-level events emitted by [`NetNode`] for the core daemon or CLI/UI.
#[derive(Debug, Clone)]
pub enum NetEvent {
    /// Noise XX handshake finished; caller must display `code` to the user and
    /// call [`NetNode::respond_pairing`] with the user's explicit decision.
    PairingRequested {
        id: PairingId,
        addr: SocketAddr,
        peer_name: String,
        peer_fingerprint: Fingerprint,
        code: String,
        replaces: Vec<PairingReplacement>,
    },
    /// Both peers confirmed the 6-digit code and persisted the peer's static key.
    PairingSucceeded {
        id: PairingId,
        peer: TrustedPeer,
        addr: SocketAddr,
        remote_group: Option<GroupInfo>,
        replaced_peers: Vec<PairingReplacement>,
    },
    /// Pairing failed or was refused; nothing was persisted.
    PairingFailed {
        id: Option<PairingId>,
        addr: SocketAddr,
        reason: PairingFailure,
    },
    /// Encrypted Noise session became active (KK handshake or confirmed XX).
    PeerConnected { peer: Fingerprint, addr: SocketAddr },
    /// Authenticated traffic from a connected peer arrived from a new source
    /// address (roaming between interfaces / NAT rebind).
    PeerAddrChanged { peer: Fingerprint, addr: SocketAddr },
    /// Decrypted, deduplicated, in-order input event from a trusted peer,
    /// tagged with the sender's control-plane `focus_seq` (`0` if unset).
    InputReceived {
        peer: Fingerprint,
        focus_seq: u64,
        event: Event,
    },
    /// Authenticated group state snapshot received over the Noise control channel.
    GroupStateSyncReceived {
        peer: Fingerprint,
        sync: GroupStateSync,
    },
    /// Remote controller entered focus on this PC. When `exit_edge` is `Some`,
    /// the local cursor should be placed on the opposite edge at `position` (`[0.0, 1.0]`).
    FocusEnterReceived {
        peer: Fingerprint,
        seq: u64,
        exit_edge: Option<NetEdge>,
        position: f64,
    },
    /// Remote controller released focus on this PC.
    FocusLeaveReceived { peer: Fingerprint, seq: u64 },
    /// Controlled peer reported reaching one of its outer edges at `position` (`[0.0, 1.0]`).
    EdgeReachedReceived {
        peer: Fingerprint,
        edge: NetEdge,
        position: f64,
    },
    /// Controlled peer instructed the controlling PC to release control immediately.
    FocusReturnReceived {
        peer: Fingerprint,
        reason: FocusReturnReason,
    },
    /// Peer went silent past `liveness_timeout`; caller should release all held
    /// keys and buttons immediately.
    PeerLivenessLost { peer: Fingerprint },
    /// Peer explicitly disconnected or experienced a fatal session error.
    PeerDisconnected {
        peer: Fingerprint,
        kind: DisconnectKind,
        reason: String,
    },
    /// Keepalive RTT sample from a peer `Pong`.
    PongReceived { peer: Fingerprint, rtt: Duration },
    /// Live read-only OS pointer settings and screen outputs from a peer.
    PointerSettingsReceived {
        peer: Fingerprint,
        settings: NetPointerSettings,
    },
    /// Remote controller requested starting a pointer-speed measurement window.
    PointerMeasureStartReceived {
        peer: Fingerprint,
        session_id: u64,
        duration_ms: u32,
    },
    /// Controlled peer returned a completed pointer-speed measurement result.
    PointerMeasureResultReceived {
        peer: Fingerprint,
        result: PointerMeasureResult,
    },
    /// Peer advertised its currently registered live modules.
    ModulePresenceReceived {
        peer: Fingerprint,
        modules: Vec<NetModuleInfo>,
    },
    /// Reliable ordered small message delivered to a registered local module.
    ModuleMessageReceived {
        peer: Fingerprint,
        module: String,
        payload: Vec<u8>,
    },
    /// Queued outbound small module messages were dropped because the peer or
    /// its module disappeared.
    ModuleMessageDropped {
        peer: Fingerprint,
        module: String,
        count: usize,
        reason: ModuleDropReason,
    },
    /// Incoming blob transfer offered and accepted for a registered local module.
    ModuleBlobIncoming {
        transfer_id: u64,
        peer: Fingerprint,
        module: String,
        total_bytes: u64,
    },
    /// Progress update for an active inbound or outbound blob transfer.
    ModuleBlobProgress {
        transfer_id: u64,
        peer: Fingerprint,
        module: String,
        is_outbound: bool,
        bytes_transferred: u64,
        total_bytes: u64,
    },
    /// Completed inbound blob payload ready for delivery to the local module.
    ModuleBlobReceived {
        transfer_id: u64,
        peer: Fingerprint,
        module: String,
        data: Vec<u8>,
    },
    /// Terminal event for an inbound or outbound blob transfer.
    ModuleBlobFinished {
        transfer_id: u64,
        peer: Fingerprint,
        module: String,
        is_outbound: bool,
        outcome: NetBlobOutcome,
        reason: String,
    },
    /// The suspend-inclusive clock jumped ahead of the awake clock, indicating
    /// OS resume from suspend; active sessions were torn down.
    SystemResumed,
    /// Rate-limited transient UDP socket I/O error observed off the fatal path.
    TransientSocketError { op: &'static str, detail: String },
    /// Rate-limited summary of incoming transport datagrams dropped because
    /// their destination `session_id` did not match any active, staged, or
    /// pending pairing session.
    UnknownSessionPacketsDropped {
        count: u64,
        last_session_id: u32,
        last_src_addr: SocketAddr,
    },
    /// A `NetNode` worker thread (`omniput-net-recv` or `omniput-net-timer`)
    /// terminated unexpectedly due to a fatal I/O error or panic.
    FatalError {
        worker: &'static str,
        detail: String,
    },
}

/// Caller-owned reusable buffers for zero-allocation hot-path sending.
#[derive(Debug)]
pub struct SendScratch {
    plain_buf: Vec<u8>,
    wire_buf: Vec<u8>,
}

impl Default for SendScratch {
    fn default() -> Self {
        Self::new()
    }
}

impl SendScratch {
    /// Allocates reusable scratch buffers upfront (`512` bytes each).
    #[must_use]
    pub fn new() -> Self {
        Self {
            plain_buf: Vec::with_capacity(512),
            wire_buf: Vec::with_capacity(512),
        }
    }
}

pub(crate) struct TxSession {
    pub(crate) peer_fp: Fingerprint,
    pub(crate) peer_sid: u32,
    pub(crate) peer_addr: Mutex<SocketAddr>,
    pub(crate) cipher: Arc<StatelessTransportState>,
    pub(crate) handshake_hash: Vec<u8>,
    pub(crate) tx_counter: AtomicU64,
    active_focus_seq: AtomicU64,
    reliable: Mutex<ReliableSender>,
    pub(crate) last_tx_ms: AtomicU64,
    last_snapshot_ms: AtomicU64,
    rekey_requested: AtomicBool,
    confirmed_by_peer: AtomicBool,
    last_confirm_ping_ms: AtomicU64,
}

struct RxSession {
    local_sid: u32,
    cipher: Arc<StatelessTransportState>,
    replay: ReplayWindow,
    reliable: ReliableReceiver,
    last_rx: BootTime,
    last_focus_seq: u64,
    last_edge_seq: u64,
    last_focus_return_seq: u64,
    last_pointer_settings_seq: u64,
    last_measure_start_id: u64,
    last_measure_result_id: u64,
    last_module_presence_seq: u64,
}

struct PendingControlSync {
    sync_seq: u64,
    sync: GroupStateSync,
    last_sent: BootTime,
}

#[derive(Clone, Copy)]
enum PendingFocusKind {
    Enter { exit_edge: NetEdge, position: f64 },
    Leave,
}

impl PendingFocusKind {
    fn to_control_kind(self, seq: u64) -> control_packet::Kind {
        match self {
            Self::Enter {
                exit_edge,
                position,
            } => control_packet::Kind::FocusEnter(FocusEnter {
                seq,
                exit_edge: exit_edge as i32,
                position,
            }),
            Self::Leave => control_packet::Kind::FocusLeave(FocusLeave { seq }),
        }
    }
}

struct PendingFocusControl {
    seq: u64,
    kind: PendingFocusKind,
    last_sent: BootTime,
}

struct PendingEdgeReached {
    seq: u64,
    edge: NetEdge,
    position: f64,
    last_sent: BootTime,
}

struct PendingFocusReturn {
    seq: u64,
    reason: FocusReturnReason,
    last_sent: BootTime,
}

struct PendingPointerSettings {
    seq: u64,
    settings: NetPointerSettings,
    last_sent: BootTime,
}

struct PendingMeasureStart {
    session_id: u64,
    duration_ms: u32,
    last_sent: BootTime,
}

struct PendingMeasureResult {
    session_id: u64,
    result: PointerMeasureResult,
    last_sent: BootTime,
}

struct PendingModulePresence {
    seq: u64,
    modules: Vec<NetModuleInfo>,
    last_sent: BootTime,
}

struct PeerSlot {
    addr: SocketAddr,
    tx: Option<Arc<TxSession>>,
    rx: Option<RxSession>,
    pending_sync: Option<PendingControlSync>,
    pending_focus: Option<PendingFocusControl>,
    pending_edge_reached: Option<PendingEdgeReached>,
    pending_focus_return: Option<PendingFocusReturn>,
    pending_pointer_settings: Option<PendingPointerSettings>,
    pending_measure_start: Option<PendingMeasureStart>,
    pending_measure_result: Option<PendingMeasureResult>,
    pending_module_presence: Option<PendingModulePresence>,
}

impl PeerSlot {
    fn clear_session(&mut self) {
        self.tx = None;
        self.rx = None;
        self.pending_sync = None;
        self.pending_focus = None;
        self.pending_edge_reached = None;
        self.pending_focus_return = None;
        self.pending_pointer_settings = None;
        self.pending_measure_start = None;
        self.pending_measure_result = None;
        self.pending_module_presence = None;
    }
}

struct PendingKk {
    peer_fp: Fingerprint,
    peer_addrs: Vec<SocketAddr>,
    local_sid: u32,
    hs: HandshakeState,
    last_wire_bytes: Vec<u8>,
    last_sent: BootTime,
    started_at: BootTime,
}

/// Completed responder KK session waiting for the peer's first authenticated
/// transport packet (`Ping` / `Input` / `Control`) before promoting into
/// `PeerSlot` so stale or multi-path M1s never disrupt an active session.
struct StagedSession {
    peer_fp: Fingerprint,
    local_sid: u32,
    peer_sid: u32,
    cipher: Arc<StatelessTransportState>,
    handshake_hash: Vec<u8>,
    replay: ReplayWindow,
    created_at: BootTime,
}

enum XxPhase {
    Handshaking {
        hs: Box<HandshakeState>,
        is_initiator: bool,
        step: u32,
        last_wire_bytes: Vec<u8>,
        last_sent: BootTime,
        started_at: BootTime,
    },
    /// Encrypted channel established; exchanging `PairPrepare` conflict checks
    /// before displaying confirmation prompts on both sides.
    PreConfirm {
        peer_pubkey: [u8; 32],
        peer_fp: Fingerprint,
        peer_name: String,
        remote_group: Option<GroupInfo>,
        code: String,
        cipher: Arc<StatelessTransportState>,
        handshake_hash: Vec<u8>,
        replay: Box<ReplayWindow>,
        tx_counter: u64,
        local_refused: Option<String>,
        local_replaces: Vec<PairingReplacement>,
        local_prepare_wire: Vec<u8>,
        remote_acked_prepare: bool,
        started_at: BootTime,
        last_prepare_sent: BootTime,
    },
    AwaitingConfirm {
        peer_pubkey: [u8; 32],
        peer_fp: Fingerprint,
        peer_name: String,
        remote_group: Option<GroupInfo>,
        cipher: Arc<StatelessTransportState>,
        handshake_hash: Vec<u8>,
        replay: Box<ReplayWindow>,
        tx_counter: u64,
        local_prepare_wire: Vec<u8>,
        remote_acked_prepare: bool,
        last_prepare_sent: BootTime,
        local_decision: Option<bool>,
        remote_decision: Option<bool>,
        remote_acked_ours: bool,
        started_at: BootTime,
        both_accepted_at: Option<BootTime>,
        last_decision_sent: Option<BootTime>,
    },
    /// Local user refused; linger briefly to reliably deliver `PairDecision(false)`
    /// until `PairDecisionAck(false)` arrives or `handshake_total_timeout` elapses.
    Rejecting {
        cipher: Arc<StatelessTransportState>,
        replay: Box<ReplayWindow>,
        tx_counter: u64,
        started_at: BootTime,
        last_decision_sent: BootTime,
    },
}

struct PendingXx {
    id: PairingId,
    local_sid: u32,
    remote_sid: u32,
    addr: SocketAddr,
    phase: XxPhase,
}

struct CachedReply {
    remote_sid: u32,
    request_payload: Vec<u8>,
    reply_wire_bytes: Vec<u8>,
    recorded_at: BootTime,
}

struct SessionTable {
    peers: HashMap<Fingerprint, PeerSlot>,
    sid_to_peer: HashMap<u32, Fingerprint>,
    staged_sessions: HashMap<u32, StagedSession>,
    kk_handshakes: HashMap<u32, PendingKk>,
    xx_pairings: HashMap<PairingId, PendingXx>,
    sid_to_pairing: HashMap<u32, PairingId>,
    cached_replies: Vec<CachedReply>,
    next_pairing_id: u64,
    next_ping_seq: u64,
    next_sync_seq: u64,
    next_focus_seq: u64,
    next_edge_seq: u64,
    next_focus_return_seq: u64,
    next_pointer_settings_seq: u64,
    next_module_presence_seq: u64,
}

impl SessionTable {
    fn new() -> Self {
        Self {
            peers: HashMap::new(),
            sid_to_peer: HashMap::new(),
            staged_sessions: HashMap::new(),
            kk_handshakes: HashMap::new(),
            xx_pairings: HashMap::new(),
            sid_to_pairing: HashMap::new(),
            cached_replies: Vec::new(),
            next_pairing_id: 1,
            next_ping_seq: 1,
            next_sync_seq: 1,
            next_focus_seq: 1,
            next_edge_seq: 1,
            next_focus_return_seq: 1,
            next_pointer_settings_seq: 1,
            next_module_presence_seq: 1,
        }
    }

    fn alloc_sid(&self) -> Result<u32, NetError> {
        for _ in 0..32 {
            let sid = random_non_zero_u32()?;
            if !self.sid_to_peer.contains_key(&sid)
                && !self.staged_sessions.contains_key(&sid)
                && !self.kk_handshakes.contains_key(&sid)
                && !self.sid_to_pairing.contains_key(&sid)
            {
                return Ok(sid);
            }
        }
        Err(NetError::Random(
            "failed to allocate unique session id".to_string(),
        ))
    }

    fn cache_reply(
        &mut self,
        remote_sid: u32,
        request_payload: &[u8],
        reply_wire_bytes: &[u8],
        now: BootTime,
    ) {
        if self.cached_replies.len() >= MAX_CACHED_HANDSHAKE_REPLIES {
            self.cached_replies.remove(0);
        }
        self.cached_replies.push(CachedReply {
            remote_sid,
            request_payload: request_payload.to_vec(),
            reply_wire_bytes: reply_wire_bytes.to_vec(),
            recorded_at: now,
        });
    }

    fn find_cached_reply(&self, remote_sid: u32, request_payload: &[u8]) -> Option<&[u8]> {
        self.cached_replies
            .iter()
            .find(|c| c.remote_sid == remote_sid && c.request_payload == request_payload)
            .map(|c| c.reply_wire_bytes.as_slice())
    }
}

pub(crate) struct NodeInner {
    pub(crate) config: NetConfig,
    socket: UdpSocket,
    local_addr: SocketAddr,
    clock: Arc<dyn Clock>,
    epoch: BootTime,
    resume_detector: Mutex<ResumeDetector>,
    local_private_key: [u8; 32],
    local_public_key: [u8; 32],
    local_fingerprint: Fingerprint,
    trust: Mutex<TrustStore>,
    trust_write_lock: Mutex<()>,
    trust_dirty: AtomicBool,
    last_trust_save: Mutex<Option<BootTime>>,
    trust_persist_interval: Duration,
    tx_transient_drops: AtomicU64,
    last_tx_drop_report: Mutex<Option<BootTime>>,
    last_recv_err_report: Mutex<Option<BootTime>>,
    unknown_sid_drops_total: AtomicU64,
    unknown_sid_drops_pending: AtomicU64,
    last_unknown_sid_drop: Mutex<Option<(u32, SocketAddr)>>,
    last_unknown_sid_report: Mutex<Option<BootTime>>,
    pairing_window: Mutex<PairingWindow>,
    sessions: Mutex<SessionTable>,
    pub(crate) module_state: Mutex<ModuleNetState>,
    pub(crate) active_input_sends: AtomicUsize,
    pub(crate) has_pending_reliable_input: AtomicBool,
    event_tx: Mutex<Option<mpsc::Sender<NetEvent>>>,
    shutdown: AtomicBool,
    timer_wake_lock: Mutex<()>,
    timer_wake_cv: Condvar,
}

impl NodeInner {
    pub(crate) fn now(&self) -> BootTime {
        self.clock.now()
    }

    pub(crate) fn now_ms(&self) -> u64 {
        self.clock
            .now()
            .saturating_duration_since(self.epoch)
            .as_millis() as u64
    }

    fn now_nanos(&self) -> u64 {
        self.clock
            .now()
            .saturating_duration_since(self.epoch)
            .as_nanos() as u64
    }

    pub(crate) fn emit(&self, ev: NetEvent) {
        let guard = self.event_tx.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(tx) = guard.as_ref() {
            let _ = tx.send(ev);
        }
    }

    pub(crate) fn send_bytes(&self, bytes: &[u8], addr: SocketAddr) {
        if let Err(err) = self.socket.send_to(bytes, addr)
            && classify_udp_send_error(&err) != UdpErrorClass::Fatal
        {
            self.tx_transient_drops.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn wake_timer(&self) {
        self.timer_wake_cv.notify_one();
    }
}

struct ActiveInputSendGuard<'a>(&'a AtomicUsize);

impl Drop for ActiveInputSendGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

/// Encrypted UDP network node sharing one socket across all peers.
pub struct NetNode {
    inner: Arc<NodeInner>,
    recv_thread: Mutex<Option<JoinHandle<()>>>,
    timer_thread: Mutex<Option<JoinHandle<()>>>,
}

impl NetNode {
    /// Binds the single process UDP socket using the default platform [`Clock`]
    /// and starts the dedicated blocking receive thread and background timer thread.
    pub fn bind(
        config: NetConfig,
        trust: TrustStore,
    ) -> Result<(Self, mpsc::Receiver<NetEvent>), NetError> {
        Self::bind_with_clock(config, trust, system_clock())
    }

    /// Binds the single process UDP socket with an explicit [`Clock`]
    /// implementation (for suspend-inclusive timing and deterministic tests).
    pub fn bind_with_clock(
        config: NetConfig,
        trust: TrustStore,
        clock: Arc<dyn Clock>,
    ) -> Result<(Self, mpsc::Receiver<NetEvent>), NetError> {
        Self::bind_with_clock_and_setup(config, trust, clock, |_| Ok(()))
    }

    /// Binds the single process UDP socket with an explicit [`Clock`] and
    /// pre-traffic socket configuration hook (used on Windows to disable
    /// `SIO_UDP_CONNRESET` at bind time before worker loops start).
    pub fn bind_with_clock_and_setup<F>(
        config: NetConfig,
        trust: TrustStore,
        clock: Arc<dyn Clock>,
        setup_socket: F,
    ) -> Result<(Self, mpsc::Receiver<NetEvent>), NetError>
    where
        F: FnOnce(&UdpSocket) -> std::io::Result<()>,
    {
        let socket = UdpSocket::bind(config.listen_addr)?;
        configure_udp_socket_buffers(&socket);
        setup_socket(&socket)?;
        let local_addr = socket.local_addr()?;
        let local_private_key = *trust.local_private_key();
        let local_public_key = *trust.local_public_key();
        let local_fingerprint = trust.local_fingerprint();
        let epoch = clock.now();
        let resume_detector = Mutex::new(ResumeDetector::new(clock.as_ref()));
        let module_rate = config.blob_rate_limit_bytes_per_sec;

        let (event_tx, event_rx) = mpsc::channel();
        let inner = Arc::new(NodeInner {
            config,
            socket,
            local_addr,
            clock,
            epoch,
            resume_detector,
            local_private_key,
            local_public_key,
            local_fingerprint,
            trust: Mutex::new(trust),
            trust_write_lock: Mutex::new(()),
            trust_dirty: AtomicBool::new(false),
            last_trust_save: Mutex::new(None),
            trust_persist_interval: DEFAULT_TRUST_PERSIST_INTERVAL,
            tx_transient_drops: AtomicU64::new(0),
            last_tx_drop_report: Mutex::new(None),
            last_recv_err_report: Mutex::new(None),
            unknown_sid_drops_total: AtomicU64::new(0),
            unknown_sid_drops_pending: AtomicU64::new(0),
            last_unknown_sid_drop: Mutex::new(None),
            last_unknown_sid_report: Mutex::new(None),
            pairing_window: Mutex::new(PairingWindow::new()),
            sessions: Mutex::new(SessionTable::new()),
            module_state: Mutex::new(ModuleNetState::new(module_rate, epoch)),
            active_input_sends: AtomicUsize::new(0),
            has_pending_reliable_input: AtomicBool::new(false),
            event_tx: Mutex::new(Some(event_tx)),
            shutdown: AtomicBool::new(false),
            timer_wake_lock: Mutex::new(()),
            timer_wake_cv: Condvar::new(),
        });

        let recv_inner = Arc::clone(&inner);
        let recv_thread = thread::Builder::new()
            .name("omniput-net-recv".to_string())
            .spawn(move || recv_loop(&recv_inner))
            .map_err(NetError::Io)?;

        let timer_inner = Arc::clone(&inner);
        let timer_thread = thread::Builder::new()
            .name("omniput-net-timer".to_string())
            .spawn(move || timer_loop(&timer_inner))
            .map_err(NetError::Io)?;

        Ok((
            Self {
                inner,
                recv_thread: Mutex::new(Some(recv_thread)),
                timer_thread: Mutex::new(Some(timer_thread)),
            },
            event_rx,
        ))
    }

    /// Wakes the background timer thread immediately (used on clock advances in tests).
    pub fn wake_timer(&self) {
        self.inner.wake_timer();
    }

    /// Actual local socket address (useful when bound to ephemeral port `0`).
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.inner.local_addr
    }

    /// Local node's Curve25519 static public key.
    #[must_use]
    pub fn local_public_key(&self) -> [u8; 32] {
        self.inner.local_public_key
    }

    /// Local node's 128-bit public-key fingerprint.
    #[must_use]
    pub fn local_fingerprint(&self) -> Fingerprint {
        self.inner.local_fingerprint
    }

    /// Total number of incoming transport datagrams dropped because their
    /// destination `session_id` did not match any active, staged, or pending
    /// pairing session.
    #[must_use]
    pub fn unknown_session_drops(&self) -> u64 {
        self.inner.unknown_sid_drops_total.load(Ordering::Relaxed)
    }

    /// Opens the Noise XX pairing acceptance window for `duration`
    /// (typically [`PAIRING_WINDOW_DURATION`] = 2 minutes).
    pub fn open_pairing_window(&self, duration: Duration) {
        let mut win = self.inner.pairing_window.lock().unwrap();
        win.open_for(self.inner.now(), duration);
    }

    /// Opens the pairing acceptance window for the architecture-defined
    /// 2-minute duration.
    pub fn open_default_pairing_window(&self) {
        self.open_pairing_window(PAIRING_WINDOW_DURATION);
    }

    /// Closes the pairing acceptance window immediately.
    pub fn close_pairing_window(&self) {
        let mut win = self.inner.pairing_window.lock().unwrap();
        win.close();
    }

    /// Returns `true` if incoming Noise XX pairing requests are currently accepted.
    #[must_use]
    pub fn is_pairing_window_open(&self) -> bool {
        let win = self.inner.pairing_window.lock().unwrap();
        win.is_open(self.inner.now())
    }

    /// Returns a snapshot of currently trusted peers.
    #[must_use]
    pub fn trusted_peers(&self) -> Vec<TrustedPeer> {
        self.inner.trust.lock().unwrap().peers()
    }

    /// Returns the local node's current trust mode.
    #[must_use]
    pub fn trust_mode(&self) -> TrustMode {
        self.inner.trust.lock().unwrap().trust_mode()
    }

    /// Returns the local node's current group identity, if any.
    #[must_use]
    pub fn trust_group(&self) -> Option<GroupInfo> {
        self.inner.trust.lock().unwrap().group().cloned()
    }

    /// Updates and atomically persists the trust mode and group metadata.
    pub fn set_trust_group(
        &self,
        mode: TrustMode,
        group: Option<GroupInfo>,
    ) -> Result<(), NetError> {
        persist_trust_mutated(&self.inner, |trust| {
            if trust.trust_mode() == mode && trust.group() == group.as_ref() {
                (false, ())
            } else {
                trust.set_group(mode, group);
                (true, ())
            }
        })
    }

    /// Inserts or updates a trusted peer (e.g. learned through group membership
    /// sync) and atomically persists `trust.ctmt`.
    pub fn upsert_trusted_peer(
        &self,
        name: String,
        public_key: [u8; 32],
        trust_scope: TrustScope,
        introduced_by: Option<Fingerprint>,
        last_addr: Option<SocketAddr>,
    ) -> Result<TrustedPeer, NetError> {
        persist_trust_mutated(&self.inner, |trust| {
            let fp = fingerprint_from_pubkey(&public_key);
            if let Some(existing) = trust.get_peer(&fp) {
                let merged_addr = last_addr.or(existing.last_addr);
                if existing.name == name
                    && existing.public_key == public_key
                    && existing.trust_scope == trust_scope
                    && existing.introduced_by == introduced_by
                    && existing.last_addr == merged_addr
                {
                    return (false, existing.clone());
                }
            }
            let peer = trust.upsert_peer(name, public_key, trust_scope, introduced_by, last_addr);
            (true, peer)
        })
    }

    /// Leaves the current group: clears all trusted peers, resets trust mode
    /// to pairwise without a group, persists `trust.ctmt`, and drops all active
    /// sessions and pending KK handshakes.
    pub fn leave_group(&self) -> Result<(), NetError> {
        persist_trust_mutated(&self.inner, |trust| {
            trust.clear_peers();
            trust.set_group(TrustMode::Pairwise, None);
            (true, ())
        })?;
        {
            let mut table = self.inner.sessions.lock().unwrap();
            table.peers.clear();
            table.sid_to_peer.clear();
            table.staged_sessions.clear();
            table.kk_handshakes.clear();
        }
        let events = self
            .inner
            .module_state
            .lock()
            .unwrap()
            .clear_all("left group");
        for ev in events {
            self.inner.emit(ev);
        }
        Ok(())
    }

    /// Sends a [`GroupStateSync`] snapshot to a currently connected peer over
    /// the authenticated Noise control channel and schedules retransmission
    /// until acknowledged.
    pub fn send_group_sync(
        &self,
        peer_fp: &Fingerprint,
        mut sync: GroupStateSync,
    ) -> Result<(), NetError> {
        let mut plain_buf = Vec::with_capacity(512);
        let mut wire_buf = Vec::with_capacity(560);
        let addr = {
            let mut table = self.inner.sessions.lock().unwrap();
            let sync_seq = table.next_sync_seq;
            table.next_sync_seq += 1;
            sync.sync_seq = sync_seq;

            let Some(slot) = table.peers.get_mut(peer_fp) else {
                return Err(NetError::NotConnected(peer_fp.to_hex()));
            };
            let Some(tx) = slot.tx.as_ref() else {
                return Err(NetError::NotConnected(peer_fp.to_hex()));
            };
            let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
            if ctr >= COUNTER_HARD_LIMIT {
                return Err(NetError::CounterExhausted);
            }
            if !encode_control_frame_into(
                control_packet::Kind::StateSync(sync.clone()),
                tx.peer_sid,
                ctr,
                &tx.cipher,
                &mut plain_buf,
                &mut wire_buf,
            ) {
                return Err(NetError::InvalidFrame("failed to encode GroupStateSync"));
            }
            tx.last_tx_ms.store(self.inner.now_ms(), Ordering::Relaxed);
            let addr = slot.addr;
            slot.pending_sync = Some(PendingControlSync {
                sync_seq,
                sync,
                last_sent: self.inner.now(),
            });
            addr
        };
        self.inner.send_bytes(&wire_buf, addr);
        self.inner.wake_timer();
        Ok(())
    }

    /// Reliably notifies `peer_fp` over the Noise control channel that this PC
    /// is taking input focus. When `exit_edge` is `Some`, `peer_fp` places its
    /// cursor on the opposite edge at `position` (`[0.0, 1.0]`).
    pub fn send_focus_enter(
        &self,
        peer_fp: &Fingerprint,
        exit_edge: Option<NetEdge>,
        position: f64,
    ) -> Result<(), NetError> {
        let edge = exit_edge.unwrap_or(NetEdge::Unspecified);
        let pos = normalize_edge_ratio(position);
        self.send_focus_control(
            peer_fp,
            PendingFocusKind::Enter {
                exit_edge: edge,
                position: pos,
            },
        )
    }

    /// Reliably notifies `peer_fp` over the Noise control channel that this PC
    /// is releasing input focus.
    pub fn send_focus_leave(&self, peer_fp: &Fingerprint) -> Result<(), NetError> {
        self.send_focus_control(peer_fp, PendingFocusKind::Leave)
    }

    fn send_focus_control(
        &self,
        peer_fp: &Fingerprint,
        kind: PendingFocusKind,
    ) -> Result<(), NetError> {
        let mut plain_buf = Vec::with_capacity(64);
        let mut wire_buf = Vec::with_capacity(112);
        let addr = {
            let mut table = self.inner.sessions.lock().unwrap();
            let seq = table.next_focus_seq;
            table.next_focus_seq += 1;

            let Some(slot) = table.peers.get_mut(peer_fp) else {
                return Err(NetError::NotConnected(peer_fp.to_hex()));
            };
            let Some(tx) = slot.tx.as_ref() else {
                return Err(NetError::NotConnected(peer_fp.to_hex()));
            };
            let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
            if ctr >= COUNTER_HARD_LIMIT {
                return Err(NetError::CounterExhausted);
            }
            if !encode_control_frame_into(
                kind.to_control_kind(seq),
                tx.peer_sid,
                ctr,
                &tx.cipher,
                &mut plain_buf,
                &mut wire_buf,
            ) {
                return Err(NetError::InvalidFrame("failed to encode focus control"));
            }
            tx.last_tx_ms.store(self.inner.now_ms(), Ordering::Relaxed);
            match kind {
                PendingFocusKind::Enter { .. } => {
                    tx.active_focus_seq.store(seq, Ordering::Release);
                }
                PendingFocusKind::Leave => {
                    tx.active_focus_seq.store(0, Ordering::Release);
                }
            }
            let addr = slot.addr;
            slot.pending_focus = Some(PendingFocusControl {
                seq,
                kind,
                last_sent: self.inner.now(),
            });
            addr
        };
        self.inner.send_bytes(&wire_buf, addr);
        self.inner.wake_timer();
        Ok(())
    }

    /// Reliably reports to the controlling peer `controller_fp` that this
    /// controlled PC's cursor reached `edge` at normalized `position` (`[0.0, 1.0]`).
    pub fn send_edge_reached(
        &self,
        controller_fp: &Fingerprint,
        edge: NetEdge,
        position: f64,
    ) -> Result<(), NetError> {
        if edge == NetEdge::Unspecified {
            return Err(NetError::InvalidFrame("EdgeReached requires a valid edge"));
        }
        let pos = normalize_edge_ratio(position);
        let mut plain_buf = Vec::with_capacity(64);
        let mut wire_buf = Vec::with_capacity(112);
        let addr = {
            let mut table = self.inner.sessions.lock().unwrap();
            let seq = table.next_edge_seq;
            table.next_edge_seq += 1;

            let Some(slot) = table.peers.get_mut(controller_fp) else {
                return Err(NetError::NotConnected(controller_fp.to_hex()));
            };
            let Some(tx) = slot.tx.as_ref() else {
                return Err(NetError::NotConnected(controller_fp.to_hex()));
            };
            let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
            if ctr >= COUNTER_HARD_LIMIT {
                return Err(NetError::CounterExhausted);
            }
            if !encode_control_frame_into(
                control_packet::Kind::EdgeReached(EdgeReached {
                    seq,
                    edge: edge as i32,
                    position: pos,
                }),
                tx.peer_sid,
                ctr,
                &tx.cipher,
                &mut plain_buf,
                &mut wire_buf,
            ) {
                return Err(NetError::InvalidFrame("failed to encode EdgeReached"));
            }
            tx.last_tx_ms.store(self.inner.now_ms(), Ordering::Relaxed);
            let addr = slot.addr;
            slot.pending_edge_reached = Some(PendingEdgeReached {
                seq,
                edge,
                position: pos,
                last_sent: self.inner.now(),
            });
            addr
        };
        self.inner.send_bytes(&wire_buf, addr);
        self.inner.wake_timer();
        Ok(())
    }

    /// Reliably instructs the controlling peer `controller_fp` to release its
    /// grab immediately because this controlled PC cannot inject input or its
    /// local physical devices took over.
    pub fn send_focus_return(
        &self,
        controller_fp: &Fingerprint,
        reason: FocusReturnReason,
    ) -> Result<(), NetError> {
        if reason == FocusReturnReason::Unspecified {
            return Err(NetError::InvalidFrame(
                "FocusReturn requires a specific reason",
            ));
        }
        let mut plain_buf = Vec::with_capacity(64);
        let mut wire_buf = Vec::with_capacity(112);
        let addr = {
            let mut table = self.inner.sessions.lock().unwrap();
            let seq = table.next_focus_return_seq;
            table.next_focus_return_seq += 1;

            let Some(slot) = table.peers.get_mut(controller_fp) else {
                return Err(NetError::NotConnected(controller_fp.to_hex()));
            };
            let Some(tx) = slot.tx.as_ref() else {
                return Err(NetError::NotConnected(controller_fp.to_hex()));
            };
            let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
            if ctr >= COUNTER_HARD_LIMIT {
                return Err(NetError::CounterExhausted);
            }
            if !encode_control_frame_into(
                control_packet::Kind::FocusReturn(FocusReturn {
                    seq,
                    reason: reason as i32,
                }),
                tx.peer_sid,
                ctr,
                &tx.cipher,
                &mut plain_buf,
                &mut wire_buf,
            ) {
                return Err(NetError::InvalidFrame("failed to encode FocusReturn"));
            }
            tx.last_tx_ms.store(self.inner.now_ms(), Ordering::Relaxed);
            let addr = slot.addr;
            slot.pending_focus_return = Some(PendingFocusReturn {
                seq,
                reason,
                last_sent: self.inner.now(),
            });
            addr
        };
        self.inner.send_bytes(&wire_buf, addr);
        self.inner.wake_timer();
        Ok(())
    }

    /// Reliably sends this PC's live OS pointer settings to `peer_fp` over the
    /// authenticated Noise control channel.
    pub fn send_pointer_settings(
        &self,
        peer_fp: &Fingerprint,
        settings: NetPointerSettings,
    ) -> Result<(), NetError> {
        self.send_reliable_control_with(peer_fp, |table, slot, now| {
            let seq = table.next_pointer_settings_seq;
            table.next_pointer_settings_seq += 1;
            slot.pending_pointer_settings = Some(PendingPointerSettings {
                seq,
                settings: settings.clone(),
                last_sent: now,
            });
            control_packet::Kind::PointerSettingsUpdate(PointerSettingsUpdate {
                seq,
                settings: Some(settings),
            })
        })
    }

    /// Reliably instructs controlled peer `peer_fp` to begin a pointer-speed
    /// measurement window of `duration_ms` over the Noise control channel.
    pub fn send_pointer_measure_start(
        &self,
        peer_fp: &Fingerprint,
        session_id: u64,
        duration_ms: u32,
    ) -> Result<(), NetError> {
        self.send_reliable_control_with(peer_fp, |_table, slot, now| {
            slot.pending_measure_start = Some(PendingMeasureStart {
                session_id,
                duration_ms,
                last_sent: now,
            });
            control_packet::Kind::PointerMeasureStart(PointerMeasureStart {
                session_id,
                duration_ms,
            })
        })
    }

    /// Reliably returns a completed `PointerMeasureResult` to `controller_fp`
    /// over the Noise control channel.
    pub fn send_pointer_measure_result(
        &self,
        controller_fp: &Fingerprint,
        result: PointerMeasureResult,
    ) -> Result<(), NetError> {
        let session_id = result.session_id;
        self.send_reliable_control_with(controller_fp, |_table, slot, now| {
            slot.pending_measure_result = Some(PendingMeasureResult {
                session_id,
                result: result.clone(),
                last_sent: now,
            });
            control_packet::Kind::PointerMeasureResult(result)
        })
    }

    /// Updates the set of locally registered live modules (used to validate
    /// incoming module offers).
    pub fn set_local_modules(&self, modules: Vec<NetModuleInfo>) {
        let events = self
            .inner
            .module_state
            .lock()
            .unwrap()
            .set_local_modules(modules);
        for ev in events {
            self.inner.emit(ev);
        }
        self.inner.wake_timer();
    }

    /// Reliably advertises the local PC's currently registered modules to
    /// `peer_fp` over the Noise control channel.
    pub fn send_module_presence(
        &self,
        peer_fp: &Fingerprint,
        modules: Vec<NetModuleInfo>,
    ) -> Result<(), NetError> {
        self.send_reliable_control_with(peer_fp, |table, slot, now| {
            let seq = table.next_module_presence_seq;
            table.next_module_presence_seq += 1;
            slot.pending_module_presence = Some(PendingModulePresence {
                seq,
                modules: modules.clone(),
                last_sent: now,
            });
            control_packet::Kind::ModulePresenceUpdate(ModulePresenceUpdate { seq, modules })
        })
    }

    /// Enqueues a reliable, ordered small message to `module` on `peer_fp`.
    /// Fails immediately if `peer_fp` is offline, `peer_fp` has not advertised
    /// `module`, or the per-`(peer, module)` outbound queue is full.
    pub fn send_module_message(
        &self,
        peer_fp: &Fingerprint,
        module: &str,
        payload: Vec<u8>,
    ) -> Result<(), NetError> {
        {
            let mut st = self.inner.module_state.lock().unwrap();
            st.enqueue_small_message(peer_fp, module, payload)?;
        }
        self.inner.wake_timer();
        Ok(())
    }

    /// Starts a chunked, rate-capped, windowed reliable blob transfer to
    /// `module` on `peer_fp`, returning the assigned `transfer_id`.
    pub fn start_module_blob(
        &self,
        peer_fp: &Fingerprint,
        module: &str,
        data: Vec<u8>,
    ) -> Result<u64, NetError> {
        let now = self.inner.now();
        let max_blob = self.inner.config.max_blob_bytes;
        let id = {
            let mut st = self.inner.module_state.lock().unwrap();
            st.start_blob(peer_fp, module, data, max_blob, now)?
        };
        self.inner.wake_timer();
        Ok(id)
    }

    /// Cancels an active inbound or outbound blob transfer (`transfer_id`).
    pub fn cancel_module_blob(&self, transfer_id: u64, reason: &str) -> Result<(), NetError> {
        let now = self.inner.now();
        let events = {
            let mut st = self.inner.module_state.lock().unwrap();
            st.cancel_blob(transfer_id, reason, now)?
        };
        for ev in events {
            self.inner.emit(ev);
        }
        self.inner.wake_timer();
        Ok(())
    }

    /// Returns `true` if connected peer `peer_fp` currently advertises `module`.
    #[must_use]
    pub fn is_peer_module_present(&self, peer_fp: &Fingerprint, module: &str) -> bool {
        self.inner
            .module_state
            .lock()
            .unwrap()
            .has_peer_module(peer_fp, module)
    }

    /// Returns the modules currently advertised by connected peer `peer_fp`.
    #[must_use]
    pub fn peer_modules(&self, peer_fp: &Fingerprint) -> Vec<NetModuleInfo> {
        self.inner
            .module_state
            .lock()
            .unwrap()
            .peer_modules_for(peer_fp)
    }

    fn send_reliable_control_with(
        &self,
        peer_fp: &Fingerprint,
        build: impl FnOnce(&mut SessionTable, &mut PeerSlot, BootTime) -> control_packet::Kind,
    ) -> Result<(), NetError> {
        let mut plain_buf = Vec::with_capacity(256);
        let mut wire_buf = Vec::with_capacity(320);
        let addr = {
            let mut table = self.inner.sessions.lock().unwrap();
            let now = self.inner.now();
            let Some(mut slot) = table.peers.remove(peer_fp) else {
                return Err(NetError::NotConnected(peer_fp.to_hex()));
            };
            let res = (|| -> Result<SocketAddr, NetError> {
                let Some(tx) = slot.tx.as_ref().map(Arc::clone) else {
                    return Err(NetError::NotConnected(peer_fp.to_hex()));
                };
                let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
                if ctr >= COUNTER_HARD_LIMIT {
                    return Err(NetError::CounterExhausted);
                }
                let kind = build(&mut table, &mut slot, now);
                if !encode_control_frame_into(
                    kind,
                    tx.peer_sid,
                    ctr,
                    &tx.cipher,
                    &mut plain_buf,
                    &mut wire_buf,
                ) {
                    return Err(NetError::InvalidFrame("failed to encode control packet"));
                }
                tx.last_tx_ms.store(self.inner.now_ms(), Ordering::Relaxed);
                Ok(slot.addr)
            })();
            table.peers.insert(*peer_fp, slot);
            res?
        };
        self.inner.send_bytes(&wire_buf, addr);
        self.inner.wake_timer();
        Ok(())
    }

    /// Returns `true` if `fp` currently has an active encrypted transport session.
    #[must_use]
    pub fn is_peer_connected(&self, fp: &Fingerprint) -> bool {
        let table = self.inner.sessions.lock().unwrap();
        table.peers.get(fp).is_some_and(|slot| slot.tx.is_some())
    }

    /// Returns a snapshot of currently connected peers and their active addresses.
    #[must_use]
    pub fn connected_peers(&self) -> Vec<(Fingerprint, SocketAddr)> {
        let table = self.inner.sessions.lock().unwrap();
        table
            .peers
            .iter()
            .filter_map(|(&fp, slot)| slot.tx.as_ref().map(|_| (fp, slot.addr)))
            .collect()
    }

    /// Returns the last known socket address for `fp` (preserved across
    /// liveness loss and non-removal disconnects for reconnection).
    #[must_use]
    pub fn peer_addr(&self, fp: &Fingerprint) -> Option<SocketAddr> {
        let table = self.inner.sessions.lock().unwrap();
        table.peers.get(fp).map(|slot| slot.addr)
    }

    /// Returns reachable address candidates and a 32-byte module-specific
    /// derived key for `fp` if an active encrypted session exists.
    #[must_use]
    pub fn peer_module_transport(
        &self,
        fp: &Fingerprint,
        module_name: &str,
    ) -> Option<(Vec<SocketAddr>, [u8; 32])> {
        let (active_addr, handshake_hash) = {
            let table = self.inner.sessions.lock().unwrap();
            let slot = table.peers.get(fp)?;
            let tx = slot.tx.as_ref()?;
            let addr = *tx.peer_addr.lock().unwrap();
            (addr, tx.handshake_hash.clone())
        };
        let (local_priv, peer_pub, mut addrs) = {
            let trust = self.inner.trust.lock().unwrap();
            let peer = trust.get_peer(fp)?;
            let mut addrs = vec![active_addr];
            if let Some(last) = peer.last_addr
                && !addrs.contains(&last)
            {
                addrs.push(last);
            }
            (*trust.local_private_key(), peer.public_key, addrs)
        };
        addrs.dedup();
        let key = derive_module_key(&local_priv, &peer_pub, &handshake_hash, module_name);
        Some((addrs, key))
    }

    /// Sends `Disconnect(Shutdown)` to all connected peers before OS suspend
    /// and tears down active sessions while preserving peer addresses.
    pub fn suspend_disconnect_all(&self) -> Vec<Fingerprint> {
        self.send_disconnect_all(DisconnectReason::Shutdown, "system suspending");
        self.reset_all_sessions()
    }

    /// Tears down all active peer sessions and in-flight KK handshakes while
    /// preserving peer addresses (e.g. upon OS resume). Returns fingerprints of
    /// peers whose sessions were torn down.
    pub fn reset_all_sessions(&self) -> Vec<Fingerprint> {
        let mut detector = self.inner.resume_detector.lock().unwrap();
        let torn_down = {
            let mut table = self.inner.sessions.lock().unwrap();
            teardown_all_sessions_locked(&mut table)
        };
        let events = self
            .inner
            .module_state
            .lock()
            .unwrap()
            .clear_all("session reset");
        for ev in events {
            self.inner.emit(ev);
        }
        detector.sync(self.inner.clock.as_ref());
        torn_down
    }

    /// Resets the internal resume-jump baseline to the current clock readings.
    pub fn sync_resume_baseline(&self) {
        self.inner
            .resume_detector
            .lock()
            .unwrap()
            .sync(self.inner.clock.as_ref());
    }

    /// Removes a trusted peer from the trust store and tears down its active session,
    /// sending a graceful [`DisconnectReason::Removed`] notice if currently connected.
    pub fn remove_peer(&self, fp: &Fingerprint) -> Result<bool, NetError> {
        let removed = persist_trust_mutated(&self.inner, |trust| {
            let existed = trust.remove_peer(fp).is_some();
            (existed, existed)
        })?;
        if removed {
            let mut outbound = None;
            {
                let mut table = self.inner.sessions.lock().unwrap();
                table.kk_handshakes.retain(|_, k| k.peer_fp != *fp);
                table.staged_sessions.retain(|_, s| s.peer_fp != *fp);
                if let Some(slot) = table.peers.remove(fp) {
                    if let Some(tx) = slot.tx.as_ref() {
                        outbound = build_disconnect_frame(
                            tx,
                            slot.addr,
                            DisconnectReason::Removed,
                            "removed from trust store",
                        );
                    }
                    if let Some(rx) = slot.rx {
                        table.sid_to_peer.remove(&rx.local_sid);
                    }
                }
            }
            if let Some((wire, addr)) = outbound {
                self.inner.send_bytes(&wire, addr);
            }
            let events = self
                .inner
                .module_state
                .lock()
                .unwrap()
                .on_peer_disconnected(fp, "removed from trust store");
            for ev in events {
                self.inner.emit(ev);
            }
        }
        Ok(removed)
    }

    /// Initiates first-time pairing (Noise XX) with `addr`.
    pub fn start_pairing(&self, addr: SocketAddr) -> Result<PairingId, NetError> {
        let params: snow::params::NoiseParams = NOISE_XX_PATTERN.parse()?;
        let mut hs = snow::Builder::new(params)
            .local_private_key(&self.inner.local_private_key)?
            .prologue(NOISE_PROLOGUE)?
            .build_initiator()?;

        let mut noise_buf = [0u8; 256];
        let n = hs.write_message(&[], &mut noise_buf)?;

        let mut table = self.inner.sessions.lock().unwrap();
        let local_sid = table.alloc_sid()?;
        let id = PairingId(table.next_pairing_id);
        table.next_pairing_id += 1;

        let pkt = HandshakePacket {
            protocol_version: PROTOCOL_VERSION,
            pattern: HandshakePattern::Xx as i32,
            step: 1,
            sender_session_id: local_sid,
            target_session_id: 0,
            sender_static_key: Vec::new(),
            noise_payload: noise_buf[..n].to_vec(),
        };
        let mut proto_buf = Vec::with_capacity(256);
        encode_handshake_into(&pkt, &mut proto_buf)?;
        let mut wire_buf = Vec::with_capacity(proto_buf.len() + 4);
        encode_unencrypted_frame_into(PacketKind::Handshake, &proto_buf, &mut wire_buf)?;

        let now = self.inner.now();
        table.sid_to_pairing.insert(local_sid, id);
        table.xx_pairings.insert(
            id,
            PendingXx {
                id,
                local_sid,
                remote_sid: 0,
                addr,
                phase: XxPhase::Handshaking {
                    hs: Box::new(hs),
                    is_initiator: true,
                    step: 1,
                    last_wire_bytes: wire_buf.clone(),
                    last_sent: now,
                    started_at: now,
                },
            },
        );
        drop(table);

        self.inner.send_bytes(&wire_buf, addr);
        self.inner.wake_timer();
        Ok(id)
    }

    /// Supplies the local user's explicit confirmation (`true`) or refusal
    /// (`false`) for a [`NetEvent::PairingRequested`] code check.
    pub fn respond_pairing(&self, id: PairingId, accepted: bool) -> Result<(), NetError> {
        let now = self.inner.now();
        let mut table = self.inner.sessions.lock().unwrap();
        let Some(pending) = table.xx_pairings.get_mut(&id) else {
            return Err(NetError::UnknownPairing(id.0));
        };
        let addr = pending.addr;
        let remote_sid = pending.remote_sid;

        let mut plain = Vec::with_capacity(16);
        let mut send_wire = Vec::with_capacity(64);

        match &mut pending.phase {
            XxPhase::AwaitingConfirm {
                cipher,
                tx_counter,
                local_decision,
                remote_decision,
                both_accepted_at,
                last_decision_sent,
                ..
            } => {
                if local_decision.is_some() {
                    return Err(NetError::InvalidFrame("pairing decision already submitted"));
                }
                if *tx_counter >= COUNTER_HARD_LIMIT {
                    return Err(NetError::CounterExhausted);
                }
                let ctr = *tx_counter;
                *tx_counter += 1;
                if !encode_control_frame_into(
                    control_packet::Kind::PairDecision(PairDecision { accepted }),
                    remote_sid,
                    ctr,
                    cipher,
                    &mut plain,
                    &mut send_wire,
                ) {
                    return Err(NetError::InvalidFrame("failed to encode pairing decision"));
                }

                *local_decision = Some(accepted);
                *last_decision_sent = Some(now);
                if accepted && *remote_decision == Some(true) && both_accepted_at.is_none() {
                    *both_accepted_at = Some(now);
                }
            }
            XxPhase::Handshaking { .. } | XxPhase::PreConfirm { .. } => {
                return Err(NetError::InvalidFrame(
                    "pairing handshake has not finished yet",
                ));
            }
            XxPhase::Rejecting { .. } => {
                return Err(NetError::UnknownPairing(id.0));
            }
        }

        if !accepted {
            let mut taken = table.xx_pairings.remove(&id).unwrap();
            let XxPhase::AwaitingConfirm {
                cipher,
                replay,
                tx_counter,
                ..
            } = taken.phase
            else {
                unreachable!();
            };
            taken.phase = XxPhase::Rejecting {
                cipher,
                replay,
                tx_counter,
                started_at: now,
                last_decision_sent: now,
            };
            table.xx_pairings.insert(id, taken);
            drop(table);
            self.inner.send_bytes(&send_wire, addr);
            self.inner.emit(NetEvent::PairingFailed {
                id: Some(id),
                addr,
                reason: PairingFailure::LocalRejected,
            });
            self.inner.wake_timer();
            return Ok(());
        }

        drop(table);
        self.inner.send_bytes(&send_wire, addr);
        self.inner.wake_timer();
        Ok(())
    }

    /// Initiates a Noise KK connection to an already-trusted peer at `addr`.
    pub fn connect_peer(&self, peer_fp: &Fingerprint, addr: SocketAddr) -> Result<(), NetError> {
        self.connect_peer_candidates(peer_fp, &[addr])
    }

    /// Initiates a Noise KK handshake concurrently to every ranked candidate
    /// address (up to [`MAX_PROBE_CANDIDATES`]) for `peer_fp`.
    ///
    /// All candidate addresses in a reconnect round share a single handshake
    /// `session_id` and Noise ephemeral key so the responder's reply cache
    /// prevents duplicate session creation across interfaces, and probing
    /// stops across all candidates as soon as one response completes.
    pub fn connect_peer_candidates(
        &self,
        peer_fp: &Fingerprint,
        addrs: &[SocketAddr],
    ) -> Result<(), NetError> {
        let mut unique_addrs = Vec::with_capacity(addrs.len().min(MAX_PROBE_CANDIDATES));
        for &addr in addrs {
            if addr.port() != 0 && !unique_addrs.contains(&addr) {
                unique_addrs.push(addr);
                if unique_addrs.len() >= MAX_PROBE_CANDIDATES {
                    break;
                }
            }
        }
        if unique_addrs.is_empty() {
            return Ok(());
        }

        let peer_pk = {
            let trust = self.inner.trust.lock().unwrap();
            trust
                .get_peer(peer_fp)
                .map(|p| p.public_key)
                .ok_or_else(|| NetError::UnknownPeer(peer_fp.to_hex()))?
        };
        let (wire, send_addrs) = {
            let mut table = self.inner.sessions.lock().unwrap();
            let now = self.inner.now();
            if let Some(existing) = table
                .kk_handshakes
                .values_mut()
                .find(|pending| pending.peer_fp == *peer_fp)
            {
                if now.saturating_duration_since(existing.started_at)
                    < self.inner.config.timing.handshake_total_timeout
                {
                    let mut added_new = false;
                    let mut merged = Vec::with_capacity(MAX_PROBE_CANDIDATES);
                    for &addr in &unique_addrs {
                        if !existing.peer_addrs.contains(&addr) {
                            added_new = true;
                        }
                        if merged.len() < MAX_PROBE_CANDIDATES {
                            merged.push(addr);
                        }
                    }
                    for &addr in &existing.peer_addrs {
                        if merged.len() >= MAX_PROBE_CANDIDATES {
                            break;
                        }
                        if !merged.contains(&addr) {
                            merged.push(addr);
                        }
                    }
                    existing.peer_addrs = merged;
                    existing.last_sent = now;
                    if added_new {
                        existing.started_at = now;
                    }
                    (existing.last_wire_bytes.clone(), unique_addrs)
                } else {
                    let sid = existing.local_sid;
                    table.kk_handshakes.remove(&sid);
                    let wire = start_kk_probe_locked(
                        &self.inner,
                        &mut table,
                        *peer_fp,
                        peer_pk,
                        unique_addrs.clone(),
                    )?;
                    (wire, unique_addrs)
                }
            } else {
                let wire = start_kk_probe_locked(
                    &self.inner,
                    &mut table,
                    *peer_fp,
                    peer_pk,
                    unique_addrs.clone(),
                )?;
                (wire, unique_addrs)
            }
        };
        for addr in send_addrs {
            self.inner.send_bytes(&wire, addr);
        }
        self.inner.wake_timer();
        Ok(())
    }

    /// Sends an input [`Event`] to an active trusted peer on the hot path
    /// without per-event heap allocation or blocking on the network.
    pub fn send_input(
        &self,
        peer_fp: &Fingerprint,
        event: Event,
        scratch: &mut SendScratch,
    ) -> Result<(), NetError> {
        self.inner.active_input_sends.fetch_add(1, Ordering::AcqRel);
        let _active_guard = ActiveInputSendGuard(&self.inner.active_input_sends);

        let tx = {
            let table = self.inner.sessions.lock().unwrap();
            table
                .peers
                .get(peer_fp)
                .and_then(|slot| slot.tx.as_ref().map(Arc::clone))
                .ok_or_else(|| NetError::NotConnected(peer_fp.to_hex()))?
        };

        let now = self.inner.now();
        let now_ms = self.inner.now_ms();
        let focus_seq = tx.active_focus_seq.load(Ordering::Acquire);
        let is_reliable = matches!(event, Event::Key { .. } | Event::Button { .. });

        let pkt = if is_reliable {
            let seq = {
                let mut rel = tx.reliable.lock().unwrap();
                rel.record_transition_with_focus(event, focus_seq, now)?
            };
            self.inner
                .has_pending_reliable_input
                .store(true, Ordering::Release);
            let rel_msg = to_reliable_event(seq, event)?;
            InputPacket {
                payload: Some(input_packet::Payload::Reliable(rel_msg)),
                focus_seq,
            }
        } else {
            InputPacket {
                payload: Some(input_packet::Payload::Unreliable(InputEvent::from(event))),
                focus_seq,
            }
        };

        let counter = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
        if counter >= COUNTER_HARD_LIMIT {
            trigger_rekey(&self.inner, &tx);
            return Err(NetError::CounterExhausted);
        }
        if counter >= self.inner.config.rekey_counter_limit
            && !tx.rekey_requested.swap(true, Ordering::AcqRel)
        {
            trigger_rekey(&self.inner, &tx);
        }

        encode_packet_into(&pkt, &mut scratch.plain_buf)?;
        encode_transport_frame_into(
            PacketKind::Input,
            tx.peer_sid,
            counter,
            &scratch.plain_buf,
            &tx.cipher,
            &mut scratch.wire_buf,
        )?;
        tx.last_tx_ms.store(now_ms, Ordering::Relaxed);
        let addr = *tx.peer_addr.lock().unwrap();
        if let Err(err) = self.inner.socket.send_to(&scratch.wire_buf, addr) {
            if classify_udp_send_error(&err) == UdpErrorClass::Fatal {
                return Err(NetError::Io(err));
            }
            // Transient send failure behaves like a dropped UDP packet;
            // reliability retransmits, snapshots, and liveness handle recovery.
            self.inner
                .tx_transient_drops
                .fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Notifies all active peers of an orderly shutdown, flushes any pending
    /// trust updates, then stops the receive and timer threads and releases the
    /// UDP socket.
    pub fn shutdown(&mut self) {
        self.shutdown_shared();
    }

    /// Shared-reference variant of [`Self::shutdown`], allowing a coordinator
    /// holding `Arc<NetNode>` to shut down networking cleanly even if another
    /// exiting worker thread temporarily retains an `Arc<NetNode>` clone.
    pub fn shutdown_shared(&self) {
        if !self.inner.shutdown.load(Ordering::Acquire) {
            self.send_disconnect_all(DisconnectReason::Shutdown, "daemon shutdown");
        }
        flush_dirty_trust(&self.inner, true);
        self.stop_threads();
    }

    #[cfg(test)]
    pub(crate) fn shutdown_silent(&mut self) {
        self.stop_threads();
    }

    fn send_disconnect_all(&self, code: DisconnectReason, reason: &str) {
        let frames: Vec<(Vec<u8>, SocketAddr)> = {
            let table = self
                .inner
                .sessions
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            table
                .peers
                .values()
                .filter_map(|slot| {
                    let tx = slot.tx.as_ref()?;
                    build_disconnect_frame(tx, slot.addr, code, reason)
                })
                .collect()
        };
        for (wire, addr) in frames {
            self.inner.send_bytes(&wire, addr);
        }
    }

    fn stop_threads(&self) {
        let already = self.inner.shutdown.swap(true, Ordering::AcqRel);
        if let Ok(mut guard) = self.inner.event_tx.lock() {
            *guard = None;
        }
        if already {
            return;
        }
        self.inner.wake_timer();
        // Wake the blocking recv_from loop cleanly via a local 1-byte datagram.
        let wake_addr = match self.inner.local_addr {
            SocketAddr::V4(v4) if v4.ip().is_unspecified() => {
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), v4.port())
            }
            SocketAddr::V6(v6) if v6.ip().is_unspecified() => {
                SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), v6.port())
            }
            addr => addr,
        };
        let _ = self.inner.socket.send_to(&[0u8], wake_addr);

        if let Some(h) = self
            .recv_thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            join_thread_bounded(h, NET_SHUTDOWN_JOIN_TIMEOUT);
        }
        if let Some(h) = self
            .timer_thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            join_thread_bounded(h, NET_SHUTDOWN_JOIN_TIMEOUT);
        }
    }
}

impl Drop for NetNode {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn start_kk_locked(
    inner: &NodeInner,
    table: &mut SessionTable,
    peer_fp: Fingerprint,
    peer_pk: [u8; 32],
    addr: SocketAddr,
) -> Result<Vec<u8>, NetError> {
    // Drop any stale in-flight KK handshake to the same peer before starting a fresh one.
    table
        .kk_handshakes
        .retain(|_, pending| pending.peer_fp != peer_fp);
    start_kk_probe_locked(inner, table, peer_fp, peer_pk, vec![addr])
}

fn start_kk_probe_locked(
    inner: &NodeInner,
    table: &mut SessionTable,
    peer_fp: Fingerprint,
    peer_pk: [u8; 32],
    peer_addrs: Vec<SocketAddr>,
) -> Result<Vec<u8>, NetError> {
    let params: snow::params::NoiseParams = NOISE_KK_PATTERN.parse()?;
    let mut hs = snow::Builder::new(params)
        .local_private_key(&inner.local_private_key)?
        .remote_public_key(&peer_pk)?
        .prologue(NOISE_PROLOGUE)?
        .build_initiator()?;

    let mut noise_buf = [0u8; 256];
    let n = hs.write_message(&[], &mut noise_buf)?;
    let local_sid = table.alloc_sid()?;

    let pkt = HandshakePacket {
        protocol_version: PROTOCOL_VERSION,
        pattern: HandshakePattern::Kk as i32,
        step: 1,
        sender_session_id: local_sid,
        target_session_id: 0,
        sender_static_key: inner.local_public_key.to_vec(),
        noise_payload: noise_buf[..n].to_vec(),
    };
    let mut proto_buf = Vec::with_capacity(256);
    encode_handshake_into(&pkt, &mut proto_buf)?;
    let mut wire_buf = Vec::with_capacity(proto_buf.len() + 4);
    encode_unencrypted_frame_into(PacketKind::Handshake, &proto_buf, &mut wire_buf)?;

    let now = inner.now();
    table.kk_handshakes.insert(
        local_sid,
        PendingKk {
            peer_fp,
            peer_addrs,
            local_sid,
            hs,
            last_wire_bytes: wire_buf.clone(),
            last_sent: now,
            started_at: now,
        },
    );
    Ok(wire_buf)
}

fn trigger_rekey(inner: &NodeInner, tx: &TxSession) {
    let peer_fp = tx.peer_fp;
    let addr = *tx.peer_addr.lock().unwrap();
    let peer_pk = {
        let trust = inner.trust.lock().unwrap();
        trust.get_peer(&peer_fp).map(|p| p.public_key)
    };
    let Some(peer_pk) = peer_pk else {
        return;
    };
    let wire_opt = {
        let mut table = inner.sessions.lock().unwrap();
        if table.kk_handshakes.values().any(|k| k.peer_fp == peer_fp) {
            None
        } else {
            start_kk_locked(inner, &mut table, peer_fp, peer_pk, addr).ok()
        }
    };
    if let Some(wire) = wire_opt {
        inner.send_bytes(&wire, addr);
        inner.wake_timer();
    }
}

struct WorkerPanicGuard<'a> {
    inner: &'a NodeInner,
    worker: &'static str,
    disarmed: bool,
}

impl<'a> WorkerPanicGuard<'a> {
    fn new(inner: &'a NodeInner, worker: &'static str) -> Self {
        Self {
            inner,
            worker,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for WorkerPanicGuard<'_> {
    fn drop(&mut self) {
        if !self.disarmed && !self.inner.shutdown.load(Ordering::Acquire) {
            let detail = if thread::panicking() {
                format!("{} panicked", self.worker)
            } else {
                format!("{} exited unexpectedly", self.worker)
            };
            self.inner.emit(NetEvent::FatalError {
                worker: self.worker,
                detail,
            });
        }
    }
}

fn teardown_all_sessions_locked(table: &mut SessionTable) -> Vec<Fingerprint> {
    let mut torn_down = Vec::new();
    table.kk_handshakes.clear();
    table.staged_sessions.clear();
    table.sid_to_peer.clear();
    for (&fp, slot) in &mut table.peers {
        if slot.tx.is_some() || slot.rx.is_some() {
            torn_down.push(fp);
        }
        slot.clear_session();
    }
    torn_down
}

fn recv_loop(inner: &NodeInner) {
    let mut panic_guard = WorkerPanicGuard::new(inner, "omniput-net-recv");
    let mut recv_buf = vec![0u8; RECV_BUF_BYTES];
    let mut plain_buf = Vec::with_capacity(2048);
    let mut ack_plain_buf = Vec::with_capacity(64);
    let mut ack_wire_buf = Vec::with_capacity(128);
    let mut input_pkt = InputPacket::default();
    let mut ctrl_pkt = ControlPacket::default();
    let mut out_events = Vec::with_capacity(32);
    let mut out_net_events = Vec::with_capacity(32);

    while !inner.shutdown.load(Ordering::Acquire) {
        let (len, src_addr) = match inner.socket.recv_from(&mut recv_buf) {
            Ok(res) => res,
            Err(err) => {
                if inner.shutdown.load(Ordering::Acquire) {
                    break;
                }
                match classify_udp_recv_error(&err) {
                    UdpErrorClass::RetryImmediate => continue,
                    UdpErrorClass::TransientSilent => {
                        thread::sleep(RECV_WOULDBLOCK_BACKOFF);
                        continue;
                    }
                    UdpErrorClass::TransientNetwork => {
                        let now = inner.now();
                        let should_log = {
                            let mut last = inner.last_recv_err_report.lock().unwrap();
                            let emit_now = last.is_none_or(|prev| {
                                now.saturating_duration_since(prev)
                                    >= TRANSIENT_ERROR_REPORT_INTERVAL
                            });
                            if emit_now {
                                *last = Some(now);
                            }
                            emit_now
                        };
                        if should_log {
                            inner.emit(NetEvent::TransientSocketError {
                                op: "recv_from",
                                detail: err.to_string(),
                            });
                        }
                        thread::sleep(RECV_TRANSIENT_BACKOFF);
                        continue;
                    }
                    UdpErrorClass::Fatal => {
                        panic_guard.disarm();
                        inner.emit(NetEvent::FatalError {
                            worker: "omniput-net-recv",
                            detail: format!("UDP recv_from failed: {err}"),
                        });
                        break;
                    }
                }
            }
        };

        if inner.shutdown.load(Ordering::Acquire) {
            break;
        }

        let datagram = &recv_buf[..len];
        let Ok(parsed) = parse_datagram(datagram) else {
            continue;
        };

        match parsed {
            DecodedDatagram::Handshake(body) => {
                if let Ok(hs_pkt) = decode_handshake(body) {
                    handle_handshake(inner, hs_pkt, src_addr);
                }
            }
            DecodedDatagram::HandshakeReject(body) => {
                if let Ok(rej) = decode_handshake_reject(body) {
                    handle_handshake_reject(inner, rej, src_addr);
                }
            }
            DecodedDatagram::Transport(hdr) => {
                handle_transport(
                    inner,
                    hdr,
                    src_addr,
                    &mut plain_buf,
                    &mut ack_plain_buf,
                    &mut ack_wire_buf,
                    &mut input_pkt,
                    &mut ctrl_pkt,
                    &mut out_events,
                    &mut out_net_events,
                );
            }
        }
    }
    panic_guard.disarm();
}

fn handle_handshake_reject(inner: &NodeInner, rej: HandshakeReject, src_addr: SocketAddr) {
    let mut table = inner.sessions.lock().unwrap();
    if let Some(id) = table.sid_to_pairing.remove(&rej.target_session_id)
        && let Some(pending) = table.xx_pairings.remove(&id)
    {
        let reason = match RejectReason::try_from(rej.reason) {
            Ok(RejectReason::PairingClosed) => PairingFailure::PairingWindowClosed,
            Ok(RejectReason::ProtocolMismatch) => {
                PairingFailure::ProtocolError("protocol version mismatch".to_string())
            }
            _ => PairingFailure::ProtocolError("handshake rejected by peer".to_string()),
        };
        drop(table);
        inner.emit(NetEvent::PairingFailed {
            id: Some(id),
            addr: pending.addr,
            reason,
        });
        return;
    }
    let mut emit_disconnect = None;
    if let Some(kk) = table.kk_handshakes.get_mut(&rej.target_session_id) {
        if kk.peer_addrs.len() > 1 {
            // An unauthenticated reject from one candidate address must not
            // abort sibling probes in the same round.
            if let Some(pos) = kk.peer_addrs.iter().position(|&a| a == src_addr) {
                kk.peer_addrs.swap_remove(pos);
            }
            return;
        }
        if kk.peer_addrs.len() == 1 && kk.peer_addrs[0] != src_addr {
            return;
        }
        let kk = table.kk_handshakes.remove(&rej.target_session_id).unwrap();
        let peer_fp = kk.peer_fp;
        let any_remaining = table
            .kk_handshakes
            .values()
            .any(|other| other.peer_fp == peer_fp);
        let connected = table
            .peers
            .get(&peer_fp)
            .is_some_and(|slot| slot.tx.is_some());
        if !any_remaining && !connected {
            emit_disconnect = Some(peer_fp);
        }
    }
    drop(table);
    if let Some(peer_fp) = emit_disconnect {
        inner.emit(NetEvent::PeerDisconnected {
            peer: peer_fp,
            kind: DisconnectKind::Error,
            reason: format!("KK handshake rejected from {src_addr}"),
        });
    }
}

fn send_handshake_reject(
    inner: &NodeInner,
    target_session_id: u32,
    reason: RejectReason,
    addr: SocketAddr,
) {
    let rej = HandshakeReject {
        protocol_version: PROTOCOL_VERSION,
        target_session_id,
        reason: reason as i32,
    };
    let mut proto_buf = Vec::with_capacity(32);
    let mut wire_buf = Vec::with_capacity(36);
    if encode_handshake_reject_into(&rej, &mut proto_buf).is_ok()
        && encode_unencrypted_frame_into(PacketKind::HandshakeReject, &proto_buf, &mut wire_buf)
            .is_ok()
    {
        inner.send_bytes(&wire_buf, addr);
    }
}

fn handle_handshake(inner: &NodeInner, pkt: HandshakePacket, src_addr: SocketAddr) {
    if pkt.protocol_version != PROTOCOL_VERSION {
        send_handshake_reject(
            inner,
            pkt.sender_session_id,
            RejectReason::ProtocolMismatch,
            src_addr,
        );
        return;
    }

    match HandshakePattern::try_from(pkt.pattern) {
        Ok(HandshakePattern::Xx) => handle_xx_handshake(inner, pkt, src_addr),
        Ok(HandshakePattern::Kk) => handle_kk_handshake(inner, pkt, src_addr),
        _ => {}
    }
}

fn handle_xx_handshake(inner: &NodeInner, pkt: HandshakePacket, src_addr: SocketAddr) {
    let now = inner.now();
    match pkt.step {
        // M1 (Initiator -> Responder): `-> e`
        1 => {
            // Check duplicate M1 reply cache first before checking window state.
            {
                let table = inner.sessions.lock().unwrap();
                if let Some(cached) =
                    table.find_cached_reply(pkt.sender_session_id, &pkt.noise_payload)
                {
                    let copy = cached.to_vec();
                    drop(table);
                    inner.send_bytes(&copy, src_addr);
                    return;
                }
                if let Some(&existing_id) = table
                    .xx_pairings
                    .values()
                    .find(|p| p.remote_sid == pkt.sender_session_id && p.addr == src_addr)
                    .map(|p| &p.id)
                    && let Some(p) = table.xx_pairings.get(&existing_id)
                    && let XxPhase::Handshaking {
                        last_wire_bytes, ..
                    } = &p.phase
                {
                    let copy = last_wire_bytes.clone();
                    drop(table);
                    inner.send_bytes(&copy, src_addr);
                    return;
                }
            }

            // Require an open 2-minute pairing window on the accepting side.
            let is_open = inner.pairing_window.lock().unwrap().is_open(now);
            if !is_open {
                send_handshake_reject(
                    inner,
                    pkt.sender_session_id,
                    RejectReason::PairingClosed,
                    src_addr,
                );
                return;
            }

            let Ok(params) = NOISE_XX_PATTERN.parse::<snow::params::NoiseParams>() else {
                return;
            };
            let Ok(mut hs) = snow::Builder::new(params)
                .local_private_key(&inner.local_private_key)
                .and_then(|b| b.prologue(NOISE_PROLOGUE))
                .and_then(|b| b.build_responder())
            else {
                return;
            };

            let mut read_scratch = [0u8; 256];
            if hs
                .read_message(&pkt.noise_payload, &mut read_scratch)
                .is_err()
            {
                send_handshake_reject(
                    inner,
                    pkt.sender_session_id,
                    RejectReason::HandshakeFailed,
                    src_addr,
                );
                return;
            }

            let meta = local_pair_metadata(inner);
            let mut meta_buf = Vec::with_capacity(64);
            if encode_pair_metadata_into(&meta, &mut meta_buf).is_err() {
                return;
            }

            let mut noise_out = [0u8; 512];
            let Ok(n) = hs.write_message(&meta_buf, &mut noise_out) else {
                return;
            };

            let mut table = inner.sessions.lock().unwrap();
            let Ok(local_sid) = table.alloc_sid() else {
                return;
            };
            let id = PairingId(table.next_pairing_id);
            table.next_pairing_id += 1;

            let reply = HandshakePacket {
                protocol_version: PROTOCOL_VERSION,
                pattern: HandshakePattern::Xx as i32,
                step: 2,
                sender_session_id: local_sid,
                target_session_id: pkt.sender_session_id,
                sender_static_key: Vec::new(),
                noise_payload: noise_out[..n].to_vec(),
            };
            let mut proto_buf = Vec::with_capacity(512);
            let mut wire_buf = Vec::with_capacity(520);
            if encode_handshake_into(&reply, &mut proto_buf).is_err()
                || encode_unencrypted_frame_into(PacketKind::Handshake, &proto_buf, &mut wire_buf)
                    .is_err()
            {
                return;
            }

            table.cache_reply(pkt.sender_session_id, &pkt.noise_payload, &wire_buf, now);
            table.sid_to_pairing.insert(local_sid, id);
            table.xx_pairings.insert(
                id,
                PendingXx {
                    id,
                    local_sid,
                    remote_sid: pkt.sender_session_id,
                    addr: src_addr,
                    phase: XxPhase::Handshaking {
                        hs: Box::new(hs),
                        is_initiator: false,
                        step: 2,
                        last_wire_bytes: wire_buf.clone(),
                        last_sent: now,
                        started_at: now,
                    },
                },
            );
            drop(table);
            inner.send_bytes(&wire_buf, src_addr);
            inner.wake_timer();
        }
        // M2 (Responder -> Initiator): `<- e, ee, s, es`
        2 => {
            let mut table = inner.sessions.lock().unwrap();
            if let Some(cached) = table.find_cached_reply(pkt.sender_session_id, &pkt.noise_payload)
            {
                let copy = cached.to_vec();
                drop(table);
                inner.send_bytes(&copy, src_addr);
                return;
            }
            let Some(&id) = table.sid_to_pairing.get(&pkt.target_session_id) else {
                return;
            };
            let Some(pending) = table.xx_pairings.get_mut(&id) else {
                return;
            };
            let XxPhase::Handshaking {
                hs,
                is_initiator: true,
                step: 1,
                ..
            } = &mut pending.phase
            else {
                return;
            };

            let mut meta_bytes = [0u8; 512];
            let Ok(meta_len) = hs.read_message(&pkt.noise_payload, &mut meta_bytes) else {
                let removed = table.xx_pairings.remove(&id).unwrap();
                table.sid_to_pairing.remove(&removed.local_sid);
                drop(table);
                inner.emit(NetEvent::PairingFailed {
                    id: Some(id),
                    addr: src_addr,
                    reason: PairingFailure::ProtocolError("invalid XX message 2".to_string()),
                });
                return;
            };
            let Ok(remote_meta) = decode_pair_metadata(&meta_bytes[..meta_len]) else {
                return;
            };
            let remote_group = parse_remote_group(&remote_meta);

            let my_meta = local_pair_metadata(inner);
            let mut my_meta_buf = Vec::with_capacity(64);
            if encode_pair_metadata_into(&my_meta, &mut my_meta_buf).is_err() {
                return;
            }
            let mut noise_out = [0u8; 512];
            let Ok(n) = hs.write_message(&my_meta_buf, &mut noise_out) else {
                return;
            };

            let Some(remote_static) = hs
                .get_remote_static()
                .and_then(|s| <[u8; 32]>::try_from(s).ok())
            else {
                return;
            };
            let handshake_hash = hs.get_handshake_hash().to_vec();
            let code = derive_pairing_code(&handshake_hash);
            let peer_fp = fingerprint_from_pubkey(&remote_static);

            // Replace Handshaking with PreConfirm after extracting StatelessTransportState.
            let local_sid = pending.local_sid;
            let remote_sid = pkt.sender_session_id;
            let taken = table.xx_pairings.remove(&id).unwrap();
            let XxPhase::Handshaking { hs, .. } = taken.phase else {
                unreachable!();
            };
            let Ok(stateless) = (*hs).into_stateless_transport_mode() else {
                table.sid_to_pairing.remove(&local_sid);
                return;
            };
            let cipher = Arc::new(stateless);

            let m3_pkt = HandshakePacket {
                protocol_version: PROTOCOL_VERSION,
                pattern: HandshakePattern::Xx as i32,
                step: 3,
                sender_session_id: local_sid,
                target_session_id: remote_sid,
                sender_static_key: Vec::new(),
                noise_payload: noise_out[..n].to_vec(),
            };
            let mut proto_buf = Vec::with_capacity(512);
            let mut wire_buf = Vec::with_capacity(520);
            if encode_handshake_into(&m3_pkt, &mut proto_buf).is_err()
                || encode_unencrypted_frame_into(PacketKind::Handshake, &proto_buf, &mut wire_buf)
                    .is_err()
            {
                table.sid_to_pairing.remove(&local_sid);
                return;
            }

            let (local_refused, local_replaces, local_prepare_wire) = match build_local_pair_prepare(
                inner,
                &table,
                &remote_meta.device_name,
                peer_fp,
                remote_sid,
                &cipher,
            ) {
                Some(res) => res,
                None => {
                    table.sid_to_pairing.remove(&local_sid);
                    return;
                }
            };

            table.cache_reply(remote_sid, &pkt.noise_payload, &wire_buf, now);
            table.xx_pairings.insert(
                id,
                PendingXx {
                    id,
                    local_sid,
                    remote_sid,
                    addr: src_addr,
                    phase: XxPhase::PreConfirm {
                        peer_pubkey: remote_static,
                        peer_fp,
                        peer_name: remote_meta.device_name,
                        remote_group,
                        code,
                        cipher,
                        handshake_hash,
                        replay: Box::new(ReplayWindow::new()),
                        tx_counter: 1,
                        local_refused,
                        local_replaces,
                        local_prepare_wire: local_prepare_wire.clone(),
                        remote_acked_prepare: false,
                        started_at: now,
                        last_prepare_sent: now,
                    },
                },
            );
            drop(table);

            inner.send_bytes(&wire_buf, src_addr);
            inner.send_bytes(&local_prepare_wire, src_addr);
            inner.wake_timer();
        }
        // M3 (Initiator -> Responder): `-> s, se`
        3 => {
            let mut table = inner.sessions.lock().unwrap();
            let Some(&id) = table.sid_to_pairing.get(&pkt.target_session_id) else {
                return;
            };
            let Some(pending) = table.xx_pairings.get_mut(&id) else {
                return;
            };
            if pending.remote_sid != pkt.sender_session_id {
                return;
            }
            let XxPhase::Handshaking {
                hs,
                is_initiator: false,
                step: 2,
                ..
            } = &mut pending.phase
            else {
                return;
            };

            let mut meta_bytes = [0u8; 512];
            let Ok(meta_len) = hs.read_message(&pkt.noise_payload, &mut meta_bytes) else {
                return;
            };
            let Ok(remote_meta) = decode_pair_metadata(&meta_bytes[..meta_len]) else {
                return;
            };
            let remote_group = parse_remote_group(&remote_meta);
            let Some(remote_static) = hs
                .get_remote_static()
                .and_then(|s| <[u8; 32]>::try_from(s).ok())
            else {
                return;
            };
            let handshake_hash = hs.get_handshake_hash().to_vec();
            let code = derive_pairing_code(&handshake_hash);
            let peer_fp = fingerprint_from_pubkey(&remote_static);

            let taken = table.xx_pairings.remove(&id).unwrap();
            let XxPhase::Handshaking { hs, .. } = taken.phase else {
                unreachable!();
            };
            let Ok(stateless) = (*hs).into_stateless_transport_mode() else {
                table.sid_to_pairing.remove(&taken.local_sid);
                return;
            };
            let cipher = Arc::new(stateless);

            let (local_refused, local_replaces, local_prepare_wire) = match build_local_pair_prepare(
                inner,
                &table,
                &remote_meta.device_name,
                peer_fp,
                taken.remote_sid,
                &cipher,
            ) {
                Some(res) => res,
                None => {
                    table.sid_to_pairing.remove(&taken.local_sid);
                    return;
                }
            };

            table.xx_pairings.insert(
                id,
                PendingXx {
                    id,
                    local_sid: taken.local_sid,
                    remote_sid: taken.remote_sid,
                    addr: src_addr,
                    phase: XxPhase::PreConfirm {
                        peer_pubkey: remote_static,
                        peer_fp,
                        peer_name: remote_meta.device_name,
                        remote_group,
                        code,
                        cipher,
                        handshake_hash,
                        replay: Box::new(ReplayWindow::new()),
                        tx_counter: 1,
                        local_refused,
                        local_replaces,
                        local_prepare_wire: local_prepare_wire.clone(),
                        remote_acked_prepare: false,
                        started_at: now,
                        last_prepare_sent: now,
                    },
                },
            );
            drop(table);

            inner.send_bytes(&local_prepare_wire, src_addr);
            inner.wake_timer();
        }
        _ => {}
    }
}

fn local_pair_metadata(inner: &NodeInner) -> PairMetadata {
    let trust = inner.trust.lock().unwrap();
    let (group_id, group_name) = if trust.trust_mode() == TrustMode::Group
        && !trust.peers().is_empty()
        && let Some(g) = trust.group()
    {
        (g.id.clone(), g.name.clone())
    } else {
        (String::new(), String::new())
    };
    PairMetadata {
        protocol_version: PROTOCOL_VERSION,
        device_name: inner.config.device_name.clone(),
        group_id,
        group_name,
    }
}

fn parse_remote_group(meta: &PairMetadata) -> Option<GroupInfo> {
    let id = meta.group_id.trim();
    if id.is_empty() {
        return None;
    }
    let name = if meta.group_name.trim().is_empty() {
        "default".to_string()
    } else {
        meta.group_name.clone()
    };
    Some(GroupInfo {
        id: id.to_string(),
        name,
    })
}

fn handle_kk_handshake(inner: &NodeInner, pkt: HandshakePacket, src_addr: SocketAddr) {
    let now = inner.now();
    match pkt.step {
        // KK M1 (Initiator -> Responder): `-> e, es, ss`
        1 => {
            // Check duplicate M1 reply cache first (covers both retransmits
            // and multi-candidate copies sharing the same `sender_session_id`).
            {
                let table = inner.sessions.lock().unwrap();
                if let Some(cached) =
                    table.find_cached_reply(pkt.sender_session_id, &pkt.noise_payload)
                {
                    let copy = cached.to_vec();
                    drop(table);
                    inner.send_bytes(&copy, src_addr);
                    return;
                }
            }

            let Ok(claimed_pk) = <[u8; 32]>::try_from(pkt.sender_static_key.as_slice()) else {
                send_handshake_reject(
                    inner,
                    pkt.sender_session_id,
                    RejectReason::UnknownPeer,
                    src_addr,
                );
                return;
            };

            // Only trusted peers from TrustStore may connect via KK.
            let trusted_peer = {
                let trust = inner.trust.lock().unwrap();
                trust.find_by_public_key(&claimed_pk).cloned()
            };
            let Some(peer) = trusted_peer else {
                send_handshake_reject(
                    inner,
                    pkt.sender_session_id,
                    RejectReason::UnknownPeer,
                    src_addr,
                );
                return;
            };

            // Verify Noise KK M1 (`-> e, es, ss`) before altering any handshake
            // state so unauthenticated packets cannot spoof `src_addr` or cancel
            // in-flight probes.
            let Ok(params) = NOISE_KK_PATTERN.parse::<snow::params::NoiseParams>() else {
                return;
            };
            let Ok(mut hs) = snow::Builder::new(params)
                .local_private_key(&inner.local_private_key)
                .and_then(|b| b.remote_public_key(&peer.public_key))
                .and_then(|b| b.prologue(NOISE_PROLOGUE))
                .and_then(|b| b.build_responder())
            else {
                return;
            };

            let mut scratch = [0u8; 256];
            if hs.read_message(&pkt.noise_payload, &mut scratch).is_err() {
                send_handshake_reject(
                    inner,
                    pkt.sender_session_id,
                    RejectReason::HandshakeFailed,
                    src_addr,
                );
                return;
            }

            let handshake_hash = hs.get_handshake_hash().to_vec();
            let mut noise_out = [0u8; 256];
            let Ok(n) = hs.write_message(&[], &mut noise_out) else {
                return;
            };
            let Ok(stateless) = hs.into_stateless_transport_mode() else {
                return;
            };

            let mut table = inner.sessions.lock().unwrap();
            if let Some(cached) = table.find_cached_reply(pkt.sender_session_id, &pkt.noise_payload)
            {
                let copy = cached.to_vec();
                drop(table);
                inner.send_bytes(&copy, src_addr);
                return;
            }

            // Resolve simultaneous KK initiation deterministically regardless
            // of which address each packet came from: the peer with the
            // smaller fingerprint wins as canonical initiator. Because `M1` is
            // already authenticated above, if we win as initiator we also
            // ensure `src_addr` is added to our probe targets and send our
            // winning `M1` back over that proven path (so dead local candidates
            // never stall a live incoming peer).
            if let Some(kk) = table
                .kk_handshakes
                .values_mut()
                .find(|k| k.peer_fp == peer.fingerprint)
            {
                if inner.local_fingerprint < peer.fingerprint {
                    let send_m1_to_src = if !kk.peer_addrs.contains(&src_addr) {
                        if kk.peer_addrs.len() >= MAX_PROBE_CANDIDATES {
                            kk.peer_addrs.pop();
                        }
                        kk.peer_addrs.push(src_addr);
                        Some(kk.last_wire_bytes.clone())
                    } else {
                        None
                    };
                    drop(table);
                    if let Some(wire) = send_m1_to_src {
                        inner.send_bytes(&wire, src_addr);
                    }
                    return;
                }
                table
                    .kk_handshakes
                    .retain(|_, k| k.peer_fp != peer.fingerprint);
            }

            let Ok(local_sid) = table.alloc_sid() else {
                return;
            };

            let reply = HandshakePacket {
                protocol_version: PROTOCOL_VERSION,
                pattern: HandshakePattern::Kk as i32,
                step: 2,
                sender_session_id: local_sid,
                target_session_id: pkt.sender_session_id,
                sender_static_key: Vec::new(),
                noise_payload: noise_out[..n].to_vec(),
            };
            let mut proto_buf = Vec::with_capacity(256);
            let mut wire_buf = Vec::with_capacity(264);
            if encode_handshake_into(&reply, &mut proto_buf).is_err()
                || encode_unencrypted_frame_into(PacketKind::Handshake, &proto_buf, &mut wire_buf)
                    .is_err()
            {
                return;
            }

            table.cache_reply(pkt.sender_session_id, &pkt.noise_payload, &wire_buf, now);

            // Stage the responder session without disturbing any active session
            // until the initiator confirms by sending an authenticated
            // transport packet on `local_sid`.
            while table
                .staged_sessions
                .values()
                .filter(|s| s.peer_fp == peer.fingerprint)
                .count()
                >= MAX_STAGED_SESSIONS_PER_PEER
            {
                let Some(oldest_sid) = table
                    .staged_sessions
                    .iter()
                    .filter(|(_, s)| s.peer_fp == peer.fingerprint)
                    .min_by_key(|(_, s)| s.created_at)
                    .map(|(&sid, _)| sid)
                else {
                    break;
                };
                table.staged_sessions.remove(&oldest_sid);
            }
            table.staged_sessions.insert(
                local_sid,
                StagedSession {
                    peer_fp: peer.fingerprint,
                    local_sid,
                    peer_sid: pkt.sender_session_id,
                    cipher: Arc::new(stateless),
                    handshake_hash,
                    replay: ReplayWindow::new(),
                    created_at: now,
                },
            );
            drop(table);

            inner.send_bytes(&wire_buf, src_addr);
            inner.wake_timer();
        }
        // KK M2 (Responder -> Initiator): `<- e, ee, se`
        2 => {
            let mut table = inner.sessions.lock().unwrap();
            let Some(mut kk) = table.kk_handshakes.remove(&pkt.target_session_id) else {
                return;
            };

            let mut scratch = [0u8; 256];
            if kk
                .hs
                .read_message(&pkt.noise_payload, &mut scratch)
                .is_err()
            {
                table.kk_handshakes.insert(pkt.target_session_id, kk);
                return;
            }
            let handshake_hash = kk.hs.get_handshake_hash().to_vec();
            let Ok(stateless) = kk.hs.into_stateless_transport_mode() else {
                return;
            };

            // Stop all sibling probes and clear obsolete staged responder
            // sessions for this peer now that our initiator handshake succeeded.
            table.kk_handshakes.retain(|_, k| k.peer_fp != kk.peer_fp);
            table.staged_sessions.retain(|_, s| s.peer_fp != kk.peer_fp);

            let replaced = install_active_session(
                inner,
                &mut table,
                kk.peer_fp,
                src_addr,
                kk.local_sid,
                pkt.sender_session_id,
                Arc::new(stateless),
                handshake_hash,
                ReplayWindow::new(),
                0,
                now,
                false,
            );

            // Send an immediate encrypted Ping so the responder promotes its
            // staged session without waiting for the first idle keepalive.
            let mut ping_wire = None;
            let mut connected_tx = None;
            if let Some(tx) = table
                .peers
                .get(&kk.peer_fp)
                .and_then(|slot| slot.tx.as_ref().map(Arc::clone))
            {
                connected_tx = Some(Arc::clone(&tx));
                let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
                if ctr < COUNTER_HARD_LIMIT {
                    let seq = table.next_ping_seq;
                    table.next_ping_seq += 1;
                    let mut pbuf = Vec::with_capacity(32);
                    let mut wbuf = Vec::with_capacity(64);
                    if encode_control_frame_into(
                        control_packet::Kind::Ping(Ping {
                            seq,
                            timestamp_nanos: inner.now_nanos(),
                        }),
                        tx.peer_sid,
                        ctr,
                        &tx.cipher,
                        &mut pbuf,
                        &mut wbuf,
                    ) {
                        let now_ms = inner.now_ms();
                        tx.last_tx_ms.store(now_ms, Ordering::Relaxed);
                        tx.last_confirm_ping_ms.store(now_ms, Ordering::Relaxed);
                        ping_wire = Some(wbuf);
                    }
                }
            }
            drop(table);

            finalize_session_install(inner, kk.peer_fp, src_addr, connected_tx, replaced);
            if let Some(wire) = ping_wire {
                inner.send_bytes(&wire, src_addr);
            }
            inner.emit(NetEvent::PeerConnected {
                peer: kk.peer_fp,
                addr: src_addr,
            });
            inner.wake_timer();
        }
        _ => {}
    }
}

/// Emits disconnect notifications for any replaced live session before registering
/// the new session with `module_state` and persisting the peer's working address.
fn finalize_session_install(
    inner: &NodeInner,
    peer_fp: Fingerprint,
    addr: SocketAddr,
    connected_tx: Option<Arc<TxSession>>,
    replaced_live: bool,
) {
    if replaced_live {
        inner.emit(NetEvent::PeerDisconnected {
            peer: peer_fp,
            kind: DisconnectKind::SessionReplaced,
            reason: "session replaced".to_string(),
        });
        let mod_evs = inner
            .module_state
            .lock()
            .unwrap()
            .on_peer_disconnected(&peer_fp, "session replaced");
        for ev in mod_evs {
            inner.emit(ev);
        }
    }
    if let Some(tx) = connected_tx {
        inner
            .module_state
            .lock()
            .unwrap()
            .on_peer_connected(peer_fp, tx, addr);
    }
    record_working_addr(inner, peer_fp, addr);
}

#[allow(clippy::too_many_arguments)]
fn install_active_session(
    inner: &NodeInner,
    table: &mut SessionTable,
    peer_fp: Fingerprint,
    addr: SocketAddr,
    local_sid: u32,
    peer_sid: u32,
    cipher: Arc<StatelessTransportState>,
    handshake_hash: Vec<u8>,
    replay: ReplayWindow,
    tx_counter: u64,
    now: BootTime,
    confirmed_by_peer: bool,
) -> bool {
    let replaced_live = if let Some(old) = table.peers.get(&peer_fp) {
        if let Some(old_rx) = &old.rx {
            table.sid_to_peer.remove(&old_rx.local_sid);
        }
        old.tx.is_some() || old.rx.is_some()
    } else {
        false
    };
    let now_ms = inner.now_ms();
    let tx = Arc::new(TxSession {
        peer_fp,
        peer_sid,
        peer_addr: Mutex::new(addr),
        cipher: Arc::clone(&cipher),
        handshake_hash,
        tx_counter: AtomicU64::new(tx_counter),
        reliable: Mutex::new(ReliableSender::new()),
        active_focus_seq: AtomicU64::new(0),
        last_tx_ms: AtomicU64::new(now_ms),
        last_snapshot_ms: AtomicU64::new(now_ms),
        rekey_requested: AtomicBool::new(false),
        confirmed_by_peer: AtomicBool::new(confirmed_by_peer),
        last_confirm_ping_ms: AtomicU64::new(now_ms),
    });
    let rx = RxSession {
        local_sid,
        cipher,
        replay,
        reliable: ReliableReceiver::new(),
        last_rx: now,
        last_focus_seq: 0,
        last_edge_seq: 0,
        last_focus_return_seq: 0,
        last_pointer_settings_seq: 0,
        last_measure_start_id: 0,
        last_measure_result_id: 0,
        last_module_presence_seq: 0,
    };
    table.sid_to_peer.insert(local_sid, peer_fp);
    table.peers.insert(
        peer_fp,
        PeerSlot {
            addr,
            tx: Some(tx),
            rx: Some(rx),
            pending_sync: None,
            pending_focus: None,
            pending_edge_reached: None,
            pending_focus_return: None,
            pending_pointer_settings: None,
            pending_measure_start: None,
            pending_measure_result: None,
            pending_module_presence: None,
        },
    );
    replaced_live
}

/// Records an authenticated peer source address in `TrustStore` and marks it
/// dirty for rate-limited disk persistence. Must NOT be called while holding
/// `inner.sessions`.
fn record_working_addr(inner: &NodeInner, peer_fp: Fingerprint, addr: SocketAddr) {
    let changed = {
        let mut trust = inner.trust.lock().unwrap();
        if trust
            .get_peer(&peer_fp)
            .is_some_and(|p| p.last_addr == Some(addr))
        {
            false
        } else {
            trust.update_peer_addr(&peer_fp, addr)
        }
    };
    if changed {
        inner.trust_dirty.store(true, Ordering::Release);
    }
}

/// Mutates `TrustStore` and atomically writes the updated `.ctmt` snapshot to disk
/// while keeping disk I/O (`fsync`/`rename`) outside `inner.trust.lock()`.
fn persist_trust_mutated<R>(
    inner: &NodeInner,
    mutate: impl FnOnce(&mut TrustStore) -> (bool, R),
) -> Result<R, NetError> {
    let _write_guard = inner.trust_write_lock.lock().unwrap();
    let (result, snapshot) = {
        let mut trust = inner.trust.lock().unwrap();
        let (changed, result) = mutate(&mut trust);
        let snapshot = if changed {
            Some(trust.prepare_atomic_save()?)
        } else {
            None
        };
        (result, snapshot)
    };
    if let Some((path, bytes)) = snapshot {
        crate::trust::atomic_write_restricted(&path, &bytes)?;
    }
    Ok(result)
}

/// Flushes dirty `TrustStore` working-address updates to disk at most once per
/// `inner.trust_persist_interval` (or immediately when `force` is true).
fn flush_dirty_trust(inner: &NodeInner, force: bool) {
    if !inner.trust_dirty.load(Ordering::Acquire) {
        return;
    }
    let now = inner.now();
    let mut last_save = inner.last_trust_save.lock().unwrap();
    let due = force
        || last_save
            .is_none_or(|prev| now.saturating_duration_since(prev) >= inner.trust_persist_interval);
    if !due {
        return;
    }
    // Clear dirty before saving so concurrent updates re-dirty it cleanly.
    inner.trust_dirty.store(false, Ordering::Release);
    let res = persist_trust_mutated(inner, |_| (true, ()));
    *last_save = Some(now);
    if let Err(_err) = res {
        // Restore dirty bit; next interval tick or shutdown will retry.
        inner.trust_dirty.store(true, Ordering::Release);
    }
}

fn build_disconnect_frame(
    tx: &TxSession,
    addr: SocketAddr,
    code: DisconnectReason,
    reason: &str,
) -> Option<(Vec<u8>, SocketAddr)> {
    let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
    if ctr >= COUNTER_HARD_LIMIT {
        return None;
    }
    let mut plain_buf = Vec::with_capacity(64);
    let mut wire_buf = Vec::with_capacity(128);
    let ok = encode_control_frame_into(
        control_packet::Kind::Disconnect(Disconnect {
            reason: reason.to_string(),
            code: code as i32,
        }),
        tx.peer_sid,
        ctr,
        &tx.cipher,
        &mut plain_buf,
        &mut wire_buf,
    );
    ok.then_some((wire_buf, addr))
}

pub(crate) fn encode_control_frame_into(
    kind: control_packet::Kind,
    remote_sid: u32,
    counter: u64,
    cipher: &StatelessTransportState,
    plain_buf: &mut Vec<u8>,
    wire_buf: &mut Vec<u8>,
) -> bool {
    let pkt = ControlPacket { kind: Some(kind) };
    encode_control_into(&pkt, plain_buf).is_ok()
        && encode_transport_frame_into(
            PacketKind::Control,
            remote_sid,
            counter,
            plain_buf,
            cipher,
            wire_buf,
        )
        .is_ok()
}

fn evaluate_local_pairing_conflict(
    inner: &NodeInner,
    table: &SessionTable,
    remote_name: &str,
    remote_fp: Fingerprint,
) -> Result<Vec<PairingReplacement>, String> {
    if inner.config.device_name == remote_name && inner.local_fingerprint != remote_fp {
        return Err(format!(
            "cannot pair with `{remote_name}` (fp={remote_fp}): this PC is already online with name `{remote_name}` (fp={}); rename one of the PCs before pairing",
            inner.local_fingerprint
        ));
    }

    let trust = inner.trust.lock().unwrap();
    let mut replaces = Vec::new();
    for p in trust.peers() {
        if p.name == remote_name && p.fingerprint != remote_fp {
            let online = table
                .peers
                .get(&p.fingerprint)
                .is_some_and(|slot| slot.tx.is_some());
            if online {
                return Err(format!(
                    "cannot pair with `{remote_name}` (fp={remote_fp}): existing member `{}` (fp={}, online) already uses this name; rename one of the PCs before pairing",
                    p.name, p.fingerprint
                ));
            }
            replaces.push(PairingReplacement {
                name: p.name,
                fingerprint: p.fingerprint,
                online: false,
            });
        }
    }
    Ok(replaces)
}

fn build_local_pair_prepare(
    inner: &NodeInner,
    table: &SessionTable,
    remote_name: &str,
    remote_fp: Fingerprint,
    remote_sid: u32,
    cipher: &StatelessTransportState,
) -> Option<(Option<String>, Vec<PairingReplacement>, Vec<u8>)> {
    let (local_refused, local_replaces, msg) =
        match evaluate_local_pairing_conflict(inner, table, remote_name, remote_fp) {
            Ok(replaces) => {
                let proto_replaces = replaces
                    .iter()
                    .map(|r| PairConflictMember {
                        name: r.name.clone(),
                        fingerprint: r.fingerprint.to_hex(),
                        online: r.online,
                    })
                    .collect();
                (
                    None,
                    replaces,
                    PairPrepare {
                        refused: false,
                        refuse_reason: String::new(),
                        replaces: proto_replaces,
                    },
                )
            }
            Err(reason) => (
                Some(reason.clone()),
                Vec::new(),
                PairPrepare {
                    refused: true,
                    refuse_reason: reason,
                    replaces: Vec::new(),
                },
            ),
        };
    let mut plain = Vec::with_capacity(128);
    let mut wire = Vec::with_capacity(160);
    if !encode_control_frame_into(
        control_packet::Kind::PairPrepare(msg),
        remote_sid,
        0,
        cipher,
        &mut plain,
        &mut wire,
    ) {
        return None;
    }
    Some((local_refused, local_replaces, wire))
}

fn merge_pairing_replacements(
    local: Vec<PairingReplacement>,
    remote: Vec<PairingReplacement>,
) -> Vec<PairingReplacement> {
    let mut out = local;
    for r in remote {
        if !out.iter().any(|x| x.fingerprint == r.fingerprint) {
            out.push(r);
        }
    }
    out.sort_by_key(|r| r.fingerprint);
    out
}

type InstalledSessionInfo = (Fingerprint, Arc<TxSession>, SocketAddr, bool);

fn promote_confirmed_pairing(
    inner: &NodeInner,
    table: &mut SessionTable,
    pending: PendingXx,
    now: BootTime,
) -> (Vec<NetEvent>, Option<InstalledSessionInfo>) {
    let XxPhase::AwaitingConfirm {
        peer_pubkey,
        peer_fp,
        peer_name,
        remote_group,
        cipher,
        handshake_hash,
        replay,
        tx_counter,
        ..
    } = pending.phase
    else {
        return (Vec::new(), None);
    };

    let local_replaces = match evaluate_local_pairing_conflict(inner, table, &peer_name, peer_fp) {
        Ok(replaces) => replaces,
        Err(reason) => {
            return (
                vec![NetEvent::PairingFailed {
                    id: Some(pending.id),
                    addr: pending.addr,
                    reason: PairingFailure::DuplicateOnlineName(reason),
                }],
                None,
            );
        }
    };

    let peer = match persist_trust_mutated(inner, |trust| {
        for old in &local_replaces {
            trust.remove_peer(&old.fingerprint);
        }
        let peer = trust.insert_direct_peer(peer_name.clone(), peer_pubkey, Some(pending.addr));
        (true, peer)
    }) {
        Ok(peer) => peer,
        Err(err) => {
            return (
                vec![NetEvent::PairingFailed {
                    id: Some(pending.id),
                    addr: pending.addr,
                    reason: PairingFailure::ProtocolError(format!(
                        "failed to persist trust store: {err}"
                    )),
                }],
                None,
            );
        }
    };

    for old in &local_replaces {
        table
            .kk_handshakes
            .retain(|_, k| k.peer_fp != old.fingerprint);
        table
            .staged_sessions
            .retain(|_, s| s.peer_fp != old.fingerprint);
        if let Some(slot) = table.peers.remove(&old.fingerprint)
            && let Some(rx) = slot.rx
        {
            table.sid_to_peer.remove(&rx.local_sid);
        }
    }
    table.kk_handshakes.retain(|_, k| k.peer_fp != peer_fp);
    table.staged_sessions.retain(|_, s| s.peer_fp != peer_fp);

    let replaced = install_active_session(
        inner,
        table,
        peer_fp,
        pending.addr,
        pending.local_sid,
        pending.remote_sid,
        cipher,
        handshake_hash,
        *replay,
        tx_counter,
        now,
        true,
    );
    let installed = table.peers.get(&peer_fp).and_then(|slot| {
        slot.tx
            .as_ref()
            .map(|tx| (peer_fp, Arc::clone(tx), slot.addr, replaced))
    });

    (
        vec![
            NetEvent::PairingSucceeded {
                id: pending.id,
                peer,
                addr: pending.addr,
                remote_group,
                replaced_peers: local_replaces,
            },
            NetEvent::PeerConnected {
                peer: peer_fp,
                addr: pending.addr,
            },
        ],
        installed,
    )
}

#[allow(clippy::too_many_arguments)]
fn handle_decrypted_input(
    rx: &mut RxSession,
    tx_opt: Option<&Arc<TxSession>>,
    plain_buf: &[u8],
    ack_plain_buf: &mut Vec<u8>,
    ack_wire_buf: &mut Vec<u8>,
    input_pkt: &mut InputPacket,
    out_events: &mut Vec<Event>,
) -> (bool, u64) {
    out_events.clear();
    if decode_packet_into(plain_buf, input_pkt).is_err() {
        return (false, 0);
    }
    let focus_seq = input_pkt.focus_seq;
    let send_ack = match input_pkt.payload.take() {
        Some(input_packet::Payload::Unreliable(ev_msg)) => {
            if let Ok(ev) = Event::try_from(ev_msg) {
                out_events.push(ev);
            }
            false
        }
        Some(input_packet::Payload::Reliable(rel)) => {
            let Ok((seq, ev)) = from_reliable_event(rel) else {
                return (false, 0);
            };
            rx.reliable.on_reliable(seq, ev, out_events);
            let ack_pkt = InputPacket {
                payload: Some(input_packet::Payload::Ack(Ack { seq })),
                focus_seq: 0,
            };
            tx_opt
                .and_then(|tx| {
                    let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
                    if ctr >= COUNTER_HARD_LIMIT {
                        return None;
                    }
                    encode_packet_into(&ack_pkt, ack_plain_buf).ok()?;
                    encode_transport_frame_into(
                        PacketKind::Input,
                        tx.peer_sid,
                        ctr,
                        ack_plain_buf,
                        &tx.cipher,
                        ack_wire_buf,
                    )
                    .ok()?;
                    Some(ctr)
                })
                .is_some()
        }
        Some(input_packet::Payload::Ack(ack)) => {
            if let Some(tx) = tx_opt {
                tx.reliable.lock().unwrap().ack(ack.seq);
            }
            false
        }
        Some(input_packet::Payload::HeldSnapshot(snap)) => {
            rx.reliable
                .on_snapshot(snap.seq, &snap.held_keys, &snap.held_buttons, out_events);
            false
        }
        None => false,
    };
    (send_ack, focus_seq)
}

struct RoamGuard<'a> {
    inner: &'a NodeInner,
    target: Option<(Fingerprint, SocketAddr)>,
}

impl Drop for RoamGuard<'_> {
    fn drop(&mut self) {
        if let Some((peer_fp, new_addr)) = self.target {
            self.inner
                .module_state
                .lock()
                .unwrap()
                .on_peer_addr_changed(peer_fp, new_addr);
            record_working_addr(self.inner, peer_fp, new_addr);
            self.inner.emit(NetEvent::PeerAddrChanged {
                peer: peer_fp,
                addr: new_addr,
            });
            self.inner.wake_timer();
        }
    }
}

struct SessionPacketEffects {
    send_wire: bool,
    rekey_tx: Option<Arc<TxSession>>,
    disconnected: Option<(Fingerprint, String)>,
    presence_updates: Vec<(Fingerprint, Vec<NetModuleInfo>)>,
    module_packets: Vec<(Fingerprint, control_packet::Kind)>,
}

fn apply_deferred_module_effects(
    inner: &NodeInner,
    effects: SessionPacketEffects,
    src_addr: SocketAddr,
    ack_wire_buf: &[u8],
    out_net_events: &mut Vec<NetEvent>,
) {
    if effects.send_wire {
        inner.send_bytes(ack_wire_buf, src_addr);
    }
    if let Some(tx) = effects.rekey_tx {
        trigger_rekey(inner, &tx);
    }
    if let Some((fp, reason)) = effects.disconnected {
        let mod_evs = inner
            .module_state
            .lock()
            .unwrap()
            .on_peer_disconnected(&fp, &reason);
        for ev in mod_evs {
            out_net_events.push(ev);
        }
    }
    for (fp, mods) in effects.presence_updates {
        let mod_evs = inner
            .module_state
            .lock()
            .unwrap()
            .on_peer_presence(fp, mods);
        for ev in mod_evs {
            out_net_events.push(ev);
        }
    }
    for ev in out_net_events.drain(..) {
        inner.emit(ev);
    }
    if !effects.module_packets.is_empty() {
        crate::module::handle_inbound_packets(inner, effects.module_packets);
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_authenticated_session_packet(
    inner: &NodeInner,
    table: &mut SessionTable,
    roam_guard: &mut RoamGuard<'_>,
    peer_fp: Fingerprint,
    kind: PacketKind,
    plain_buf: &[u8],
    ack_plain_buf: &mut Vec<u8>,
    ack_wire_buf: &mut Vec<u8>,
    input_pkt: &mut InputPacket,
    ctrl_pkt: &mut ControlPacket,
    out_events: &mut Vec<Event>,
    out_net_events: &mut Vec<NetEvent>,
) -> SessionPacketEffects {
    let mut effects = SessionPacketEffects {
        send_wire: false,
        rekey_tx: None,
        disconnected: None,
        presence_updates: Vec::new(),
        module_packets: Vec::new(),
    };
    let Some(slot) = table.peers.get_mut(&peer_fp) else {
        return effects;
    };
    let Some(rx) = slot.rx.as_mut() else {
        return effects;
    };
    let tx_opt = slot.tx.clone();

    match kind {
        PacketKind::Input => {
            let (send_ack, focus_seq) = handle_decrypted_input(
                rx,
                tx_opt.as_ref(),
                plain_buf,
                ack_plain_buf,
                ack_wire_buf,
                input_pkt,
                out_events,
            );
            effects.send_wire = send_ack;
            for ev in out_events.drain(..) {
                out_net_events.push(NetEvent::InputReceived {
                    peer: peer_fp,
                    focus_seq,
                    event: ev,
                });
            }
        }
        PacketKind::Control => {
            if decode_control_into(plain_buf, ctrl_pkt).is_err() {
                return effects;
            }
            match ctrl_pkt.kind.take() {
                Some(control_packet::Kind::Ping(ping)) => {
                    if let Some(tx) = tx_opt {
                        let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
                        if ctr < COUNTER_HARD_LIMIT
                            && encode_control_frame_into(
                                control_packet::Kind::Pong(Pong {
                                    seq: ping.seq,
                                    echo_timestamp_nanos: ping.timestamp_nanos,
                                }),
                                tx.peer_sid,
                                ctr,
                                &tx.cipher,
                                ack_plain_buf,
                                ack_wire_buf,
                            )
                        {
                            effects.send_wire = true;
                        }
                    }
                }
                Some(control_packet::Kind::Pong(pong)) => {
                    let now_nanos = inner.now_nanos();
                    let rtt =
                        Duration::from_nanos(now_nanos.saturating_sub(pong.echo_timestamp_nanos));
                    out_net_events.push(NetEvent::PongReceived { peer: peer_fp, rtt });
                }
                Some(control_packet::Kind::PairDecision(dec)) => {
                    // Peer may still be waiting for PairDecisionAck after we promoted.
                    if dec.accepted
                        && let Some(tx) = tx_opt
                    {
                        let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
                        if ctr < COUNTER_HARD_LIMIT
                            && encode_control_frame_into(
                                control_packet::Kind::PairDecisionAck(PairDecisionAck {
                                    accepted: true,
                                }),
                                tx.peer_sid,
                                ctr,
                                &tx.cipher,
                                ack_plain_buf,
                                ack_wire_buf,
                            )
                        {
                            effects.send_wire = true;
                        }
                    }
                }
                Some(control_packet::Kind::Disconnect(disc)) => {
                    roam_guard.target = None;
                    let kind = match DisconnectReason::try_from(disc.code) {
                        Ok(DisconnectReason::Shutdown) => DisconnectKind::Shutdown,
                        Ok(DisconnectReason::Removed) => DisconnectKind::Removed,
                        _ => DisconnectKind::Explicit,
                    };
                    if kind == DisconnectKind::Removed {
                        if let Some(slot) = table.peers.remove(&peer_fp)
                            && let Some(rx) = slot.rx
                        {
                            table.sid_to_peer.remove(&rx.local_sid);
                        }
                    } else if let Some(slot) = table.peers.get_mut(&peer_fp) {
                        let sid = slot.rx.as_ref().map(|rx| rx.local_sid);
                        slot.clear_session();
                        if let Some(sid) = sid {
                            table.sid_to_peer.remove(&sid);
                        }
                    }
                    out_net_events.push(NetEvent::PeerDisconnected {
                        peer: peer_fp,
                        kind,
                        reason: disc.reason.clone(),
                    });
                    effects.disconnected = Some((peer_fp, disc.reason));
                }
                Some(control_packet::Kind::RekeyRequest(_)) => {
                    effects.rekey_tx = tx_opt;
                }
                Some(control_packet::Kind::StateSync(sync)) => {
                    let sync_seq = sync.sync_seq;
                    if let Some(tx) = tx_opt {
                        let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
                        if ctr < COUNTER_HARD_LIMIT
                            && encode_control_frame_into(
                                control_packet::Kind::StateSyncAck(GroupStateAck { sync_seq }),
                                tx.peer_sid,
                                ctr,
                                &tx.cipher,
                                ack_plain_buf,
                                ack_wire_buf,
                            )
                        {
                            effects.send_wire = true;
                        }
                    }
                    out_net_events.push(NetEvent::GroupStateSyncReceived {
                        peer: peer_fp,
                        sync,
                    });
                }
                Some(control_packet::Kind::StateSyncAck(ack))
                    if slot
                        .pending_sync
                        .as_ref()
                        .is_some_and(|p| p.sync_seq == ack.sync_seq) =>
                {
                    slot.pending_sync = None;
                }
                Some(control_packet::Kind::FocusEnter(enter)) => {
                    let seq = enter.seq;
                    let is_fresh = seq > rx.last_focus_seq;
                    if is_fresh {
                        rx.last_focus_seq = seq;
                        slot.pending_focus_return = None;
                    }
                    if let Some(tx) = tx_opt {
                        let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
                        if ctr < COUNTER_HARD_LIMIT
                            && encode_control_frame_into(
                                control_packet::Kind::FocusControlAck(FocusControlAck { seq }),
                                tx.peer_sid,
                                ctr,
                                &tx.cipher,
                                ack_plain_buf,
                                ack_wire_buf,
                            )
                        {
                            effects.send_wire = true;
                        }
                    }
                    if is_fresh {
                        let exit_edge = match NetEdge::try_from(enter.exit_edge) {
                            Ok(
                                e @ (NetEdge::Left
                                | NetEdge::Right
                                | NetEdge::Top
                                | NetEdge::Bottom),
                            ) => Some(e),
                            _ => None,
                        };
                        out_net_events.push(NetEvent::FocusEnterReceived {
                            peer: peer_fp,
                            seq,
                            exit_edge,
                            position: normalize_edge_ratio(enter.position),
                        });
                    }
                }
                Some(control_packet::Kind::FocusLeave(leave)) => {
                    let seq = leave.seq;
                    let is_fresh = seq > rx.last_focus_seq;
                    if is_fresh {
                        rx.last_focus_seq = seq;
                        slot.pending_edge_reached = None;
                    }
                    if let Some(tx) = tx_opt {
                        let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
                        if ctr < COUNTER_HARD_LIMIT
                            && encode_control_frame_into(
                                control_packet::Kind::FocusControlAck(FocusControlAck { seq }),
                                tx.peer_sid,
                                ctr,
                                &tx.cipher,
                                ack_plain_buf,
                                ack_wire_buf,
                            )
                        {
                            effects.send_wire = true;
                        }
                    }
                    if is_fresh {
                        out_net_events.push(NetEvent::FocusLeaveReceived { peer: peer_fp, seq });
                    }
                }
                Some(control_packet::Kind::FocusControlAck(ack))
                    if slot
                        .pending_focus
                        .as_ref()
                        .is_some_and(|p| p.seq == ack.seq) =>
                {
                    slot.pending_focus = None;
                }
                Some(control_packet::Kind::EdgeReached(reached)) => {
                    let seq = reached.seq;
                    let is_fresh = seq > rx.last_edge_seq;
                    if is_fresh {
                        rx.last_edge_seq = seq;
                    }
                    if let Some(tx) = tx_opt {
                        let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
                        if ctr < COUNTER_HARD_LIMIT
                            && encode_control_frame_into(
                                control_packet::Kind::EdgeReachedAck(EdgeReachedAck { seq }),
                                tx.peer_sid,
                                ctr,
                                &tx.cipher,
                                ack_plain_buf,
                                ack_wire_buf,
                            )
                        {
                            effects.send_wire = true;
                        }
                    }
                    if is_fresh
                        && let Ok(
                            edge
                            @ (NetEdge::Left | NetEdge::Right | NetEdge::Top | NetEdge::Bottom),
                        ) = NetEdge::try_from(reached.edge)
                    {
                        out_net_events.push(NetEvent::EdgeReachedReceived {
                            peer: peer_fp,
                            edge,
                            position: normalize_edge_ratio(reached.position),
                        });
                    }
                }
                Some(control_packet::Kind::EdgeReachedAck(ack))
                    if slot
                        .pending_edge_reached
                        .as_ref()
                        .is_some_and(|p| p.seq == ack.seq) =>
                {
                    slot.pending_edge_reached = None;
                }
                Some(control_packet::Kind::FocusReturn(ret)) => {
                    let seq = ret.seq;
                    let is_fresh = seq > rx.last_focus_return_seq;
                    if is_fresh {
                        rx.last_focus_return_seq = seq;
                    }
                    if let Some(tx) = tx_opt {
                        let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
                        if ctr < COUNTER_HARD_LIMIT
                            && encode_control_frame_into(
                                control_packet::Kind::FocusReturnAck(FocusReturnAck { seq }),
                                tx.peer_sid,
                                ctr,
                                &tx.cipher,
                                ack_plain_buf,
                                ack_wire_buf,
                            )
                        {
                            effects.send_wire = true;
                        }
                    }
                    if is_fresh
                        && let Ok(
                            reason @ (FocusReturnReason::HigherIntegrityForeground
                            | FocusReturnReason::EmitFailed
                            | FocusReturnReason::TargetLocked
                            | FocusReturnReason::TargetRequested),
                        ) = FocusReturnReason::try_from(ret.reason)
                    {
                        out_net_events.push(NetEvent::FocusReturnReceived {
                            peer: peer_fp,
                            reason,
                        });
                    }
                }
                Some(control_packet::Kind::FocusReturnAck(ack))
                    if slot
                        .pending_focus_return
                        .as_ref()
                        .is_some_and(|p| p.seq == ack.seq) =>
                {
                    slot.pending_focus_return = None;
                }
                Some(control_packet::Kind::PointerSettingsUpdate(upd)) => {
                    let seq = upd.seq;
                    let is_fresh = seq > rx.last_pointer_settings_seq;
                    if is_fresh {
                        rx.last_pointer_settings_seq = seq;
                    }
                    if let Some(tx) = tx_opt {
                        let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
                        if ctr < COUNTER_HARD_LIMIT
                            && encode_control_frame_into(
                                control_packet::Kind::PointerSettingsAck(PointerSettingsAck {
                                    seq,
                                }),
                                tx.peer_sid,
                                ctr,
                                &tx.cipher,
                                ack_plain_buf,
                                ack_wire_buf,
                            )
                        {
                            effects.send_wire = true;
                        }
                    }
                    if is_fresh && let Some(settings) = upd.settings {
                        out_net_events.push(NetEvent::PointerSettingsReceived {
                            peer: peer_fp,
                            settings,
                        });
                    }
                }
                Some(control_packet::Kind::PointerSettingsAck(ack))
                    if slot
                        .pending_pointer_settings
                        .as_ref()
                        .is_some_and(|p| p.seq == ack.seq) =>
                {
                    slot.pending_pointer_settings = None;
                }
                Some(control_packet::Kind::PointerMeasureStart(start)) => {
                    let session_id = start.session_id;
                    let is_fresh = session_id > rx.last_measure_start_id;
                    if is_fresh {
                        rx.last_measure_start_id = session_id;
                    }
                    if let Some(tx) = tx_opt {
                        let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
                        if ctr < COUNTER_HARD_LIMIT
                            && encode_control_frame_into(
                                control_packet::Kind::PointerMeasureStartAck(
                                    PointerMeasureStartAck { session_id },
                                ),
                                tx.peer_sid,
                                ctr,
                                &tx.cipher,
                                ack_plain_buf,
                                ack_wire_buf,
                            )
                        {
                            effects.send_wire = true;
                        }
                    }
                    if is_fresh {
                        out_net_events.push(NetEvent::PointerMeasureStartReceived {
                            peer: peer_fp,
                            session_id,
                            duration_ms: start.duration_ms,
                        });
                    }
                }
                Some(control_packet::Kind::PointerMeasureStartAck(ack))
                    if slot
                        .pending_measure_start
                        .as_ref()
                        .is_some_and(|p| p.session_id == ack.session_id) =>
                {
                    slot.pending_measure_start = None;
                }
                Some(control_packet::Kind::PointerMeasureResult(result)) => {
                    let session_id = result.session_id;
                    let is_fresh = session_id > rx.last_measure_result_id;
                    if is_fresh {
                        rx.last_measure_result_id = session_id;
                    }
                    if let Some(tx) = tx_opt {
                        let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
                        if ctr < COUNTER_HARD_LIMIT
                            && encode_control_frame_into(
                                control_packet::Kind::PointerMeasureResultAck(
                                    PointerMeasureResultAck { session_id },
                                ),
                                tx.peer_sid,
                                ctr,
                                &tx.cipher,
                                ack_plain_buf,
                                ack_wire_buf,
                            )
                        {
                            effects.send_wire = true;
                        }
                    }
                    if is_fresh {
                        out_net_events.push(NetEvent::PointerMeasureResultReceived {
                            peer: peer_fp,
                            result,
                        });
                    }
                }
                Some(control_packet::Kind::PointerMeasureResultAck(ack))
                    if slot
                        .pending_measure_result
                        .as_ref()
                        .is_some_and(|p| p.session_id == ack.session_id) =>
                {
                    slot.pending_measure_result = None;
                }
                Some(control_packet::Kind::ModulePresenceUpdate(upd)) => {
                    let seq = upd.seq;
                    let is_fresh = seq > rx.last_module_presence_seq;
                    if is_fresh {
                        rx.last_module_presence_seq = seq;
                    }
                    if let Some(tx) = tx_opt {
                        let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
                        if ctr < COUNTER_HARD_LIMIT
                            && encode_control_frame_into(
                                control_packet::Kind::ModulePresenceAck(ModulePresenceAck { seq }),
                                tx.peer_sid,
                                ctr,
                                &tx.cipher,
                                ack_plain_buf,
                                ack_wire_buf,
                            )
                        {
                            effects.send_wire = true;
                        }
                    }
                    if is_fresh {
                        effects
                            .presence_updates
                            .push((peer_fp, upd.modules.clone()));
                        out_net_events.push(NetEvent::ModulePresenceReceived {
                            peer: peer_fp,
                            modules: upd.modules,
                        });
                    }
                }
                Some(control_packet::Kind::ModulePresenceAck(ack))
                    if slot
                        .pending_module_presence
                        .as_ref()
                        .is_some_and(|p| p.seq == ack.seq) =>
                {
                    slot.pending_module_presence = None;
                }
                Some(
                    kind @ (control_packet::Kind::ModuleMessage(_)
                    | control_packet::Kind::ModuleMessageAck(_)
                    | control_packet::Kind::ModuleBlobOffer(_)
                    | control_packet::Kind::ModuleBlobOfferAck(_)
                    | control_packet::Kind::ModuleBlobChunk(_)
                    | control_packet::Kind::ModuleBlobAck(_)
                    | control_packet::Kind::ModuleBlobCancel(_)
                    | control_packet::Kind::ModuleBlobCancelAck(_)),
                ) => {
                    effects.module_packets.push((peer_fp, kind));
                }
                _ => {}
            }
        }
        _ => {}
    }

    effects
}

#[allow(clippy::too_many_arguments)]
fn handle_transport(
    inner: &NodeInner,
    hdr: crate::wire::TransportHeader<'_>,
    src_addr: SocketAddr,
    plain_buf: &mut Vec<u8>,
    ack_plain_buf: &mut Vec<u8>,
    ack_wire_buf: &mut Vec<u8>,
    input_pkt: &mut InputPacket,
    ctrl_pkt: &mut ControlPacket,
    out_events: &mut Vec<Event>,
    out_net_events: &mut Vec<NetEvent>,
) {
    let now = inner.now();
    // Declared before `table` so Drop runs strictly after releasing `sessions`.
    let mut roam_guard = RoamGuard {
        inner,
        target: None,
    };
    let mut table = inner.sessions.lock().unwrap();
    out_net_events.clear();

    // Case 1: Active peer session
    if let Some(&peer_fp) = table.sid_to_peer.get(&hdr.dst_session_id) {
        let Some(slot) = table.peers.get_mut(&peer_fp) else {
            return;
        };
        let Some(rx) = slot.rx.as_mut() else {
            return;
        };
        if rx.local_sid != hdr.dst_session_id {
            return;
        }

        // Check replay window BEFORE AEAD decryption.
        match rx.replay.check(hdr.counter) {
            Ok(()) => {}
            Err(ReplayError::CounterExhausted) => {
                let tx_opt = slot.tx.clone();
                drop(table);
                if let Some(tx) = tx_opt {
                    trigger_rekey(inner, &tx);
                }
                return;
            }
            Err(ReplayError::Duplicate | ReplayError::TooOld) => return,
        }

        if decrypt_transport_into(&hdr, &rx.cipher, plain_buf).is_err() {
            return;
        }
        // Commit counter into anti-replay window ONLY after AEAD authentication succeeds.
        rx.replay.accept(hdr.counter);
        rx.last_rx = now;
        if slot.addr != src_addr {
            slot.addr = src_addr;
            roam_guard.target = Some((peer_fp, src_addr));
        }

        if let Some(tx) = slot.tx.as_ref() {
            *tx.peer_addr.lock().unwrap() = src_addr;
            tx.confirmed_by_peer.store(true, Ordering::Release);
        }

        let effects = dispatch_authenticated_session_packet(
            inner,
            &mut table,
            &mut roam_guard,
            peer_fp,
            hdr.kind,
            plain_buf,
            ack_plain_buf,
            ack_wire_buf,
            input_pkt,
            ctrl_pkt,
            out_events,
            out_net_events,
        );
        drop(table);
        apply_deferred_module_effects(inner, effects, src_addr, ack_wire_buf, out_net_events);
        return;
    }

    // Case 2: Staged responder KK session awaiting initiator's first
    // authenticated transport packet.
    if let Some(staged) = table.staged_sessions.get_mut(&hdr.dst_session_id) {
        if staged.replay.check(hdr.counter).is_err() {
            return;
        }
        if decrypt_transport_into(&hdr, &staged.cipher, plain_buf).is_err() {
            return;
        }
        let mut staged = table.staged_sessions.remove(&hdr.dst_session_id).unwrap();
        staged.replay.accept(hdr.counter);
        let peer_fp = staged.peer_fp;
        table.staged_sessions.retain(|_, s| s.peer_fp != peer_fp);
        table.kk_handshakes.retain(|_, k| k.peer_fp != peer_fp);

        let replaced = install_active_session(
            inner,
            &mut table,
            peer_fp,
            src_addr,
            staged.local_sid,
            staged.peer_sid,
            staged.cipher,
            staged.handshake_hash,
            staged.replay,
            0,
            now,
            true,
        );
        let connected_tx = table
            .peers
            .get(&peer_fp)
            .and_then(|slot| slot.tx.as_ref().map(Arc::clone));
        out_net_events.push(NetEvent::PeerConnected {
            peer: peer_fp,
            addr: src_addr,
        });
        let effects = dispatch_authenticated_session_packet(
            inner,
            &mut table,
            &mut roam_guard,
            peer_fp,
            hdr.kind,
            plain_buf,
            ack_plain_buf,
            ack_wire_buf,
            input_pkt,
            ctrl_pkt,
            out_events,
            out_net_events,
        );
        drop(table);
        finalize_session_install(inner, peer_fp, src_addr, connected_tx, replaced);
        apply_deferred_module_effects(inner, effects, src_addr, ack_wire_buf, out_net_events);
        inner.wake_timer();
        return;
    }

    // Case 3: Pending XX pairing awaiting confirmation or lingering rejection.
    if let Some(&pairing_id) = table.sid_to_pairing.get(&hdr.dst_session_id)
        && let Some(pending) = table.xx_pairings.get_mut(&pairing_id)
    {
        let remote_sid = pending.remote_sid;
        match &mut pending.phase {
            XxPhase::Handshaking { .. } => {}
            XxPhase::Rejecting {
                cipher,
                replay,
                tx_counter,
                last_decision_sent,
                ..
            } => {
                if hdr.kind != PacketKind::Control {
                    return;
                }
                if replay.check(hdr.counter).is_err() {
                    return;
                }
                if decrypt_transport_into(&hdr, cipher, plain_buf).is_err() {
                    return;
                }
                replay.accept(hdr.counter);
                if decode_control_into(plain_buf, ctrl_pkt).is_err() {
                    return;
                }
                match ctrl_pkt.kind.take() {
                    Some(control_packet::Kind::PairDecision(dec)) => {
                        if *tx_counter >= COUNTER_HARD_LIMIT {
                            return;
                        }
                        let ctr = *tx_counter;
                        *tx_counter += 1;
                        if !dec.accepted {
                            let ok = encode_control_frame_into(
                                control_packet::Kind::PairDecisionAck(PairDecisionAck {
                                    accepted: false,
                                }),
                                remote_sid,
                                ctr,
                                cipher,
                                ack_plain_buf,
                                ack_wire_buf,
                            );
                            let removed = table.xx_pairings.remove(&pairing_id).unwrap();
                            table.sid_to_pairing.remove(&removed.local_sid);
                            drop(table);
                            if ok {
                                inner.send_bytes(ack_wire_buf, src_addr);
                            }
                        } else if encode_control_frame_into(
                            control_packet::Kind::PairDecision(PairDecision { accepted: false }),
                            remote_sid,
                            ctr,
                            cipher,
                            ack_plain_buf,
                            ack_wire_buf,
                        ) {
                            *last_decision_sent = now;
                            drop(table);
                            inner.send_bytes(ack_wire_buf, src_addr);
                        }
                    }
                    Some(control_packet::Kind::PairDecisionAck(ack)) if !ack.accepted => {
                        let removed = table.xx_pairings.remove(&pairing_id).unwrap();
                        table.sid_to_pairing.remove(&removed.local_sid);
                    }
                    _ => {}
                }
            }
            XxPhase::PreConfirm {
                peer_pubkey,
                peer_fp,
                peer_name,
                remote_group,
                code,
                cipher,
                replay,
                tx_counter,
                local_refused,
                local_replaces,
                local_prepare_wire,
                remote_acked_prepare,
                started_at,
                last_prepare_sent,
                handshake_hash: _,
            } => {
                if hdr.kind != PacketKind::Control {
                    return;
                }
                if replay.check(hdr.counter).is_err() {
                    return;
                }
                if decrypt_transport_into(&hdr, cipher, plain_buf).is_err() {
                    return;
                }
                replay.accept(hdr.counter);
                pending.addr = src_addr;

                if decode_control_into(plain_buf, ctrl_pkt).is_err() {
                    return;
                }
                match ctrl_pkt.kind.take() {
                    Some(control_packet::Kind::PairPrepare(prep)) => {
                        let ack_ok = *tx_counter < COUNTER_HARD_LIMIT && {
                            let ctr = *tx_counter;
                            *tx_counter += 1;
                            encode_control_frame_into(
                                control_packet::Kind::PairPrepareAck(PairPrepareAck {}),
                                remote_sid,
                                ctr,
                                cipher,
                                ack_plain_buf,
                                ack_wire_buf,
                            )
                        };

                        if prep.refused {
                            let reason = if prep.refuse_reason.trim().is_empty() {
                                "pairing refused due to name collision with an online member"
                                    .to_string()
                            } else {
                                prep.refuse_reason
                            };
                            let removed = table.xx_pairings.remove(&pairing_id).unwrap();
                            table.sid_to_pairing.remove(&removed.local_sid);
                            drop(table);
                            if ack_ok {
                                inner.send_bytes(ack_wire_buf, src_addr);
                            }
                            inner.emit(NetEvent::PairingFailed {
                                id: Some(pairing_id),
                                addr: src_addr,
                                reason: PairingFailure::DuplicateOnlineName(reason),
                            });
                            return;
                        }

                        if let Some(reason) = local_refused.clone() {
                            if *remote_acked_prepare {
                                let removed = table.xx_pairings.remove(&pairing_id).unwrap();
                                table.sid_to_pairing.remove(&removed.local_sid);
                                drop(table);
                                if ack_ok {
                                    inner.send_bytes(ack_wire_buf, src_addr);
                                }
                                inner.emit(NetEvent::PairingFailed {
                                    id: Some(pairing_id),
                                    addr: src_addr,
                                    reason: PairingFailure::DuplicateOnlineName(reason),
                                });
                            } else {
                                drop(table);
                                if ack_ok {
                                    inner.send_bytes(ack_wire_buf, src_addr);
                                }
                            }
                            return;
                        }

                        let remote_replaces: Vec<PairingReplacement> = prep
                            .replaces
                            .into_iter()
                            .filter_map(|m| {
                                Fingerprint::from_hex(&m.fingerprint).ok().map(|fp| {
                                    PairingReplacement {
                                        name: m.name,
                                        fingerprint: fp,
                                        online: m.online,
                                    }
                                })
                            })
                            .collect();
                        let replaces = merge_pairing_replacements(
                            std::mem::take(local_replaces),
                            remote_replaces,
                        );
                        let peer_pubkey = *peer_pubkey;
                        let peer_fp = *peer_fp;
                        let peer_name = peer_name.clone();
                        let remote_group = remote_group.clone();
                        let code = code.clone();
                        let cipher = Arc::clone(cipher);
                        let tx_counter = *tx_counter;
                        let local_prepare_wire = std::mem::take(local_prepare_wire);
                        let remote_acked_prepare = *remote_acked_prepare;
                        let started_at = *started_at;
                        let last_prepare_sent = *last_prepare_sent;

                        let taken = table.xx_pairings.remove(&pairing_id).unwrap();
                        let XxPhase::PreConfirm {
                            replay,
                            handshake_hash,
                            ..
                        } = taken.phase
                        else {
                            unreachable!();
                        };
                        table.xx_pairings.insert(
                            pairing_id,
                            PendingXx {
                                id: taken.id,
                                local_sid: taken.local_sid,
                                remote_sid: taken.remote_sid,
                                addr: src_addr,
                                phase: XxPhase::AwaitingConfirm {
                                    peer_pubkey,
                                    peer_fp,
                                    peer_name: peer_name.clone(),
                                    remote_group,
                                    cipher,
                                    handshake_hash,
                                    replay,
                                    tx_counter,
                                    local_prepare_wire,
                                    remote_acked_prepare,
                                    last_prepare_sent,
                                    local_decision: None,
                                    remote_decision: None,
                                    remote_acked_ours: false,
                                    started_at,
                                    both_accepted_at: None,
                                    last_decision_sent: None,
                                },
                            },
                        );
                        drop(table);
                        if ack_ok {
                            inner.send_bytes(ack_wire_buf, src_addr);
                        }
                        inner.emit(NetEvent::PairingRequested {
                            id: pairing_id,
                            addr: src_addr,
                            peer_name,
                            peer_fingerprint: peer_fp,
                            code,
                            replaces,
                        });
                        inner.wake_timer();
                    }
                    Some(control_packet::Kind::PairPrepareAck(_)) => {
                        *remote_acked_prepare = true;
                        if let Some(reason) = local_refused.clone() {
                            let removed = table.xx_pairings.remove(&pairing_id).unwrap();
                            table.sid_to_pairing.remove(&removed.local_sid);
                            drop(table);
                            inner.emit(NetEvent::PairingFailed {
                                id: Some(pairing_id),
                                addr: src_addr,
                                reason: PairingFailure::DuplicateOnlineName(reason),
                            });
                        }
                    }
                    Some(control_packet::Kind::Ping(ping)) if *tx_counter < COUNTER_HARD_LIMIT => {
                        let ctr = *tx_counter;
                        *tx_counter += 1;
                        if encode_control_frame_into(
                            control_packet::Kind::Pong(Pong {
                                seq: ping.seq,
                                echo_timestamp_nanos: ping.timestamp_nanos,
                            }),
                            remote_sid,
                            ctr,
                            cipher,
                            ack_plain_buf,
                            ack_wire_buf,
                        ) {
                            drop(table);
                            inner.send_bytes(ack_wire_buf, src_addr);
                        }
                    }
                    _ => {}
                }
            }
            XxPhase::AwaitingConfirm {
                peer_fp,
                cipher,
                replay,
                tx_counter,
                remote_acked_prepare,
                local_decision,
                remote_decision,
                remote_acked_ours,
                both_accepted_at,
                ..
            } => {
                let peer_fp = *peer_fp;
                if hdr.kind == PacketKind::Input {
                    // Only promote on authenticated Input if both users already confirmed;
                    // this handles PairDecisionAck being reordered behind or lost before Input.
                    if *local_decision != Some(true) || *remote_decision != Some(true) {
                        return;
                    }
                    if replay.check(hdr.counter).is_err() {
                        return;
                    }
                    if decrypt_transport_into(&hdr, cipher, plain_buf).is_err() {
                        return;
                    }
                    replay.accept(hdr.counter);
                    pending.addr = src_addr;

                    let completed = table.xx_pairings.remove(&pairing_id).unwrap();
                    table.sid_to_pairing.remove(&completed.local_sid);
                    let (promote_events, installed) =
                        promote_confirmed_pairing(inner, &mut table, completed, now);
                    let (send_ack, focus_seq) = if let Some(slot) = table.peers.get_mut(&peer_fp)
                        && let Some(rx) = slot.rx.as_mut()
                    {
                        let tx_opt = slot.tx.clone();
                        handle_decrypted_input(
                            rx,
                            tx_opt.as_ref(),
                            plain_buf,
                            ack_plain_buf,
                            ack_wire_buf,
                            input_pkt,
                            out_events,
                        )
                    } else {
                        (false, 0)
                    };
                    drop(table);
                    if let Some((fp, tx, addr, replaced)) = installed {
                        finalize_session_install(inner, fp, addr, Some(tx), replaced);
                    }
                    if send_ack {
                        inner.send_bytes(ack_wire_buf, src_addr);
                    }
                    for ev in promote_events {
                        inner.emit(ev);
                    }
                    inner.wake_timer();
                    for ev in out_events.drain(..) {
                        inner.emit(NetEvent::InputReceived {
                            peer: peer_fp,
                            focus_seq,
                            event: ev,
                        });
                    }
                    return;
                }

                if hdr.kind != PacketKind::Control {
                    return;
                }
                if replay.check(hdr.counter).is_err() {
                    return;
                }
                if decrypt_transport_into(&hdr, cipher, plain_buf).is_err() {
                    return;
                }
                replay.accept(hdr.counter);
                pending.addr = src_addr;

                if decode_control_into(plain_buf, ctrl_pkt).is_err() {
                    return;
                }
                match ctrl_pkt.kind.take() {
                    Some(control_packet::Kind::PairDecision(dec)) => {
                        let ack_ok = *tx_counter < COUNTER_HARD_LIMIT && {
                            let ctr = *tx_counter;
                            *tx_counter += 1;
                            encode_control_frame_into(
                                control_packet::Kind::PairDecisionAck(PairDecisionAck {
                                    accepted: dec.accepted,
                                }),
                                remote_sid,
                                ctr,
                                cipher,
                                ack_plain_buf,
                                ack_wire_buf,
                            )
                        };

                        if !dec.accepted {
                            let removed = table.xx_pairings.remove(&pairing_id).unwrap();
                            table.sid_to_pairing.remove(&removed.local_sid);
                            drop(table);
                            if ack_ok {
                                inner.send_bytes(ack_wire_buf, src_addr);
                            }
                            inner.emit(NetEvent::PairingFailed {
                                id: Some(pairing_id),
                                addr: src_addr,
                                reason: PairingFailure::RemoteRejected,
                            });
                            return;
                        }

                        *remote_decision = Some(true);
                        if *local_decision == Some(true) && both_accepted_at.is_none() {
                            *both_accepted_at = Some(now);
                        }
                        let ready = *local_decision == Some(true) && *remote_acked_ours;
                        let (promote_events, installed) = if ready {
                            let completed = table.xx_pairings.remove(&pairing_id).unwrap();
                            table.sid_to_pairing.remove(&completed.local_sid);
                            promote_confirmed_pairing(inner, &mut table, completed, now)
                        } else {
                            (Vec::new(), None)
                        };
                        drop(table);
                        if let Some((fp, tx, addr, replaced)) = installed {
                            finalize_session_install(inner, fp, addr, Some(tx), replaced);
                        }
                        if ack_ok {
                            inner.send_bytes(ack_wire_buf, src_addr);
                        }
                        if !promote_events.is_empty() {
                            for ev in promote_events {
                                inner.emit(ev);
                            }
                            inner.wake_timer();
                        }
                    }
                    Some(control_packet::Kind::PairDecisionAck(ack)) if ack.accepted => {
                        *remote_acked_ours = true;
                        *remote_acked_prepare = true;
                        let ready = *local_decision == Some(true) && *remote_decision == Some(true);
                        let (promote_events, installed) = if ready {
                            let completed = table.xx_pairings.remove(&pairing_id).unwrap();
                            table.sid_to_pairing.remove(&completed.local_sid);
                            promote_confirmed_pairing(inner, &mut table, completed, now)
                        } else {
                            (Vec::new(), None)
                        };
                        drop(table);
                        if let Some((fp, tx, addr, replaced)) = installed {
                            finalize_session_install(inner, fp, addr, Some(tx), replaced);
                        }
                        if !promote_events.is_empty() {
                            for ev in promote_events {
                                inner.emit(ev);
                            }
                            inner.wake_timer();
                        }
                    }
                    Some(control_packet::Kind::PairPrepare(_)) => {
                        let ack_ok = *tx_counter < COUNTER_HARD_LIMIT && {
                            let ctr = *tx_counter;
                            *tx_counter += 1;
                            encode_control_frame_into(
                                control_packet::Kind::PairPrepareAck(PairPrepareAck {}),
                                remote_sid,
                                ctr,
                                cipher,
                                ack_plain_buf,
                                ack_wire_buf,
                            )
                        };
                        drop(table);
                        if ack_ok {
                            inner.send_bytes(ack_wire_buf, src_addr);
                        }
                    }
                    Some(control_packet::Kind::PairPrepareAck(_)) => {
                        *remote_acked_prepare = true;
                    }
                    Some(control_packet::Kind::Ping(ping)) if *tx_counter < COUNTER_HARD_LIMIT => {
                        let ctr = *tx_counter;
                        *tx_counter += 1;
                        if encode_control_frame_into(
                            control_packet::Kind::Pong(Pong {
                                seq: ping.seq,
                                echo_timestamp_nanos: ping.timestamp_nanos,
                            }),
                            remote_sid,
                            ctr,
                            cipher,
                            ack_plain_buf,
                            ack_wire_buf,
                        ) {
                            drop(table);
                            inner.send_bytes(ack_wire_buf, src_addr);
                        }
                    }
                    _ => {}
                }
            }
        }
        return;
    }

    // Case 4: Unknown session ID (late packet from a superseded/torn-down
    // session, split-brain mismatch, or stray datagram).
    drop(table);
    inner
        .unknown_sid_drops_total
        .fetch_add(1, Ordering::Relaxed);
    let prev = inner
        .unknown_sid_drops_pending
        .fetch_add(1, Ordering::AcqRel);
    *inner
        .last_unknown_sid_drop
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some((hdr.dst_session_id, src_addr));
    if prev == 0 {
        inner.wake_timer();
    }
}

fn timer_loop(inner: &NodeInner) {
    let mut panic_guard = WorkerPanicGuard::new(inner, "omniput-net-timer");
    let mut retrans_buf = Vec::with_capacity(64);
    let mut snap = HeldStateSnapshot::default();
    let mut plain_buf = Vec::with_capacity(512);
    let mut wire_buf = Vec::with_capacity(512);
    let mut outbound: Vec<(Vec<u8>, SocketAddr)> = Vec::with_capacity(32);

    while !inner.shutdown.load(Ordering::Acquire) {
        let now = inner.now();
        let now_ms = inner.now_ms();
        let timing = inner.config.timing;
        outbound.clear();

        let resumed = {
            let mut detector = inner.resume_detector.lock().unwrap();
            if detector.poll(inner.clock.as_ref()).is_some() {
                let mut table = inner.sessions.lock().unwrap();
                for slot in table.peers.values() {
                    if let Some(tx) = slot.tx.as_ref()
                        && let Some((wire, addr)) = build_disconnect_frame(
                            tx,
                            slot.addr,
                            DisconnectReason::Shutdown,
                            "system resumed",
                        )
                    {
                        outbound.push((wire, addr));
                    }
                }
                teardown_all_sessions_locked(&mut table);
                true
            } else {
                false
            }
        };
        if resumed {
            let mod_evs = inner
                .module_state
                .lock()
                .unwrap()
                .clear_all("system resumed");
            for ev in mod_evs {
                inner.emit(ev);
            }
            // Send queued Disconnect(Shutdown) frames before emitting SystemResumed so an
            // immediate reconnect round triggered by the caller never overtakes Disconnect.
            for (bytes, addr) in outbound.drain(..) {
                inner.send_bytes(&bytes, addr);
            }
            inner.emit(NetEvent::SystemResumed);
        } else {
            let mut table = inner.sessions.lock().unwrap();
            let mut any_reliable_pending = false;

            // 1. Prune expired handshake reply cache and staged responder sessions.
            table.cached_replies.retain(|c| {
                now.saturating_duration_since(c.recorded_at) < timing.handshake_total_timeout
            });
            table.staged_sessions.retain(|_, s| {
                now.saturating_duration_since(s.created_at) < timing.handshake_total_timeout
            });

            // 2. Drive pending KK handshakes (retransmit to all candidates or timeout).
            let mut expired_kk = Vec::new();
            for (&sid, kk) in &mut table.kk_handshakes {
                if now.saturating_duration_since(kk.started_at) >= timing.handshake_total_timeout {
                    expired_kk.push(sid);
                } else if now.saturating_duration_since(kk.last_sent)
                    >= timing.handshake_retransmit_interval
                {
                    kk.last_sent = now;
                    for &addr in &kk.peer_addrs {
                        outbound.push((kk.last_wire_bytes.clone(), addr));
                    }
                }
            }
            for sid in expired_kk {
                if let Some(kk) = table.kk_handshakes.remove(&sid) {
                    let any_remaining = table
                        .kk_handshakes
                        .values()
                        .any(|other| other.peer_fp == kk.peer_fp);
                    let connected = table
                        .peers
                        .get(&kk.peer_fp)
                        .is_some_and(|slot| slot.tx.is_some());
                    if !any_remaining && !connected {
                        inner.emit(NetEvent::PeerDisconnected {
                            peer: kk.peer_fp,
                            kind: DisconnectKind::Error,
                            reason: "KK handshake timed out".to_string(),
                        });
                    }
                }
            }

            // 3. Drive pending XX pairings (retransmit handshake, PairPrepare, PairDecision, or timeout).
            let mut expired_xx: Vec<(PairingId, Option<String>)> = Vec::new();
            let mut expired_rejecting = Vec::new();
            for (&id, pending) in &mut table.xx_pairings {
                let remote_sid = pending.remote_sid;
                let addr = pending.addr;
                match &mut pending.phase {
                    XxPhase::Handshaking {
                        last_wire_bytes,
                        last_sent,
                        started_at,
                        ..
                    } => {
                        if now.saturating_duration_since(*started_at)
                            >= timing.handshake_total_timeout
                        {
                            expired_xx.push((id, None));
                        } else if now.saturating_duration_since(*last_sent)
                            >= timing.handshake_retransmit_interval
                        {
                            *last_sent = now;
                            outbound.push((last_wire_bytes.clone(), addr));
                        }
                    }
                    XxPhase::PreConfirm {
                        local_refused,
                        local_prepare_wire,
                        remote_acked_prepare,
                        started_at,
                        last_prepare_sent,
                        ..
                    } => {
                        if now.saturating_duration_since(*started_at)
                            >= timing.handshake_total_timeout
                        {
                            expired_xx.push((id, local_refused.clone()));
                        } else if !*remote_acked_prepare
                            && now.saturating_duration_since(*last_prepare_sent)
                                >= timing.handshake_retransmit_interval
                        {
                            *last_prepare_sent = now;
                            outbound.push((local_prepare_wire.clone(), addr));
                        }
                    }
                    XxPhase::AwaitingConfirm {
                        cipher,
                        tx_counter,
                        local_prepare_wire,
                        remote_acked_prepare,
                        last_prepare_sent,
                        local_decision,
                        remote_decision,
                        remote_acked_ours,
                        started_at,
                        both_accepted_at,
                        last_decision_sent,
                        ..
                    } => {
                        let base_deadline = *started_at + timing.pair_confirm_timeout;
                        let deadline = match *both_accepted_at {
                            Some(t) => base_deadline.max(t + timing.handshake_total_timeout),
                            None => base_deadline,
                        };
                        if now >= deadline {
                            expired_xx.push((id, None));
                        } else {
                            if !*remote_acked_prepare
                                && remote_decision.is_none()
                                && now.saturating_duration_since(*last_prepare_sent)
                                    >= timing.handshake_retransmit_interval
                            {
                                *last_prepare_sent = now;
                                outbound.push((local_prepare_wire.clone(), addr));
                            }
                            if *local_decision == Some(true)
                                && !*remote_acked_ours
                                && *tx_counter < COUNTER_HARD_LIMIT
                                && last_decision_sent.is_some_and(|t| {
                                    now.saturating_duration_since(t)
                                        >= timing.handshake_retransmit_interval
                                })
                            {
                                let ctr = *tx_counter;
                                *tx_counter += 1;
                                if encode_control_frame_into(
                                    control_packet::Kind::PairDecision(PairDecision {
                                        accepted: true,
                                    }),
                                    remote_sid,
                                    ctr,
                                    cipher,
                                    &mut plain_buf,
                                    &mut wire_buf,
                                ) {
                                    *last_decision_sent = Some(now);
                                    outbound.push((wire_buf.clone(), addr));
                                }
                            }
                        }
                    }
                    XxPhase::Rejecting {
                        cipher,
                        tx_counter,
                        started_at,
                        last_decision_sent,
                        ..
                    } => {
                        if now.saturating_duration_since(*started_at)
                            >= timing.handshake_total_timeout
                        {
                            expired_rejecting.push(id);
                        } else if *tx_counter < COUNTER_HARD_LIMIT
                            && now.saturating_duration_since(*last_decision_sent)
                                >= timing.handshake_retransmit_interval
                        {
                            let ctr = *tx_counter;
                            *tx_counter += 1;
                            if encode_control_frame_into(
                                control_packet::Kind::PairDecision(PairDecision {
                                    accepted: false,
                                }),
                                remote_sid,
                                ctr,
                                cipher,
                                &mut plain_buf,
                                &mut wire_buf,
                            ) {
                                *last_decision_sent = now;
                                outbound.push((wire_buf.clone(), addr));
                            }
                        }
                    }
                }
            }
            for (id, refused_reason) in expired_xx {
                if let Some(removed) = table.xx_pairings.remove(&id) {
                    table.sid_to_pairing.remove(&removed.local_sid);
                    inner.emit(NetEvent::PairingFailed {
                        id: Some(id),
                        addr: removed.addr,
                        reason: match refused_reason {
                            Some(reason) => PairingFailure::DuplicateOnlineName(reason),
                            None => PairingFailure::TimedOut,
                        },
                    });
                }
            }
            for id in expired_rejecting {
                if let Some(removed) = table.xx_pairings.remove(&id) {
                    table.sid_to_pairing.remove(&removed.local_sid);
                }
            }

            // 4. Active peer sessions: reliable retransmit, held snapshot, keepalive, liveness timeout.
            let ping_base = table.next_ping_seq;
            let mut pings_sent = 0u64;
            let mut liveness_lost: Vec<(Fingerprint, u32)> = Vec::new();
            let mut rekey_targets = Vec::new();

            for (&peer_fp, slot) in &mut table.peers {
                let addr = slot.addr;
                if let Some(rx) = slot.rx.as_ref()
                    && now.saturating_duration_since(rx.last_rx) >= timing.liveness_timeout
                {
                    liveness_lost.push((peer_fp, rx.local_sid));
                    slot.clear_session();
                    continue;
                }

                let Some(tx) = slot.tx.as_ref() else {
                    continue;
                };

                // Reliable key/button retransmits
                {
                    let mut rel = tx.reliable.lock().unwrap();
                    if rel.pending_count() > 0 {
                        any_reliable_pending = true;
                    }
                    rel.collect_retransmits_with_focus(
                        now,
                        timing.reliable_retransmit_interval,
                        &mut retrans_buf,
                    );
                }
                for &(seq, focus_seq, ev) in &retrans_buf {
                    if let Ok(rel_msg) = to_reliable_event(seq, ev) {
                        let pkt = InputPacket {
                            payload: Some(input_packet::Payload::Reliable(rel_msg)),
                            focus_seq,
                        };
                        let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
                        if ctr >= COUNTER_HARD_LIMIT {
                            rekey_targets.push(Arc::clone(tx));
                            break;
                        }
                        if encode_packet_into(&pkt, &mut plain_buf).is_ok()
                            && encode_transport_frame_into(
                                PacketKind::Input,
                                tx.peer_sid,
                                ctr,
                                &plain_buf,
                                &tx.cipher,
                                &mut wire_buf,
                            )
                            .is_ok()
                        {
                            tx.last_tx_ms.store(now_ms, Ordering::Relaxed);
                            outbound.push((wire_buf.clone(), addr));
                        }
                    }
                }

                // Periodic HeldStateSnapshot
                let last_snap_ms = tx.last_snapshot_ms.load(Ordering::Relaxed);
                if now_ms.saturating_sub(last_snap_ms)
                    >= timing.held_snapshot_interval.as_millis() as u64
                {
                    tx.last_snapshot_ms.store(now_ms, Ordering::Relaxed);
                    {
                        let rel = tx.reliable.lock().unwrap();
                        rel.fill_snapshot(&mut snap);
                    }
                    if snap.seq > 0 {
                        let pkt = InputPacket {
                            payload: Some(input_packet::Payload::HeldSnapshot(snap.clone())),
                            focus_seq: tx.active_focus_seq.load(Ordering::Acquire),
                        };
                        let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
                        if ctr < COUNTER_HARD_LIMIT
                            && encode_packet_into(&pkt, &mut plain_buf).is_ok()
                            && encode_transport_frame_into(
                                PacketKind::Input,
                                tx.peer_sid,
                                ctr,
                                &plain_buf,
                                &tx.cipher,
                                &mut wire_buf,
                            )
                            .is_ok()
                        {
                            tx.last_tx_ms.store(now_ms, Ordering::Relaxed);
                            outbound.push((wire_buf.clone(), addr));
                        }
                    }
                }

                // Retransmit unacknowledged GroupStateSync control messages.
                if let Some(pending) = slot.pending_sync.as_mut()
                    && now.saturating_duration_since(pending.last_sent)
                        >= timing.handshake_retransmit_interval
                {
                    let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
                    if ctr >= COUNTER_HARD_LIMIT {
                        rekey_targets.push(Arc::clone(tx));
                    } else if encode_control_frame_into(
                        control_packet::Kind::StateSync(pending.sync.clone()),
                        tx.peer_sid,
                        ctr,
                        &tx.cipher,
                        &mut plain_buf,
                        &mut wire_buf,
                    ) {
                        pending.last_sent = now;
                        tx.last_tx_ms.store(now_ms, Ordering::Relaxed);
                        outbound.push((wire_buf.clone(), addr));
                    }
                }

                // Retransmit unacknowledged FocusEnter / FocusLeave control messages.
                if let Some(pending) = slot.pending_focus.as_mut()
                    && now.saturating_duration_since(pending.last_sent)
                        >= timing.reliable_retransmit_interval
                {
                    let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
                    if ctr >= COUNTER_HARD_LIMIT {
                        rekey_targets.push(Arc::clone(tx));
                    } else if encode_control_frame_into(
                        pending.kind.to_control_kind(pending.seq),
                        tx.peer_sid,
                        ctr,
                        &tx.cipher,
                        &mut plain_buf,
                        &mut wire_buf,
                    ) {
                        pending.last_sent = now;
                        tx.last_tx_ms.store(now_ms, Ordering::Relaxed);
                        outbound.push((wire_buf.clone(), addr));
                    }
                }

                // Retransmit unacknowledged EdgeReached control messages.
                if let Some(pending) = slot.pending_edge_reached.as_mut()
                    && now.saturating_duration_since(pending.last_sent)
                        >= timing.reliable_retransmit_interval
                {
                    let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
                    if ctr >= COUNTER_HARD_LIMIT {
                        rekey_targets.push(Arc::clone(tx));
                    } else if encode_control_frame_into(
                        control_packet::Kind::EdgeReached(EdgeReached {
                            seq: pending.seq,
                            edge: pending.edge as i32,
                            position: pending.position,
                        }),
                        tx.peer_sid,
                        ctr,
                        &tx.cipher,
                        &mut plain_buf,
                        &mut wire_buf,
                    ) {
                        pending.last_sent = now;
                        tx.last_tx_ms.store(now_ms, Ordering::Relaxed);
                        outbound.push((wire_buf.clone(), addr));
                    }
                }

                // Retransmit unacknowledged FocusReturn control messages.
                if let Some(pending) = slot.pending_focus_return.as_mut()
                    && now.saturating_duration_since(pending.last_sent)
                        >= timing.reliable_retransmit_interval
                {
                    let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
                    if ctr >= COUNTER_HARD_LIMIT {
                        rekey_targets.push(Arc::clone(tx));
                    } else if encode_control_frame_into(
                        control_packet::Kind::FocusReturn(FocusReturn {
                            seq: pending.seq,
                            reason: pending.reason as i32,
                        }),
                        tx.peer_sid,
                        ctr,
                        &tx.cipher,
                        &mut plain_buf,
                        &mut wire_buf,
                    ) {
                        pending.last_sent = now;
                        tx.last_tx_ms.store(now_ms, Ordering::Relaxed);
                        outbound.push((wire_buf.clone(), addr));
                    }
                }

                // Retransmit unacknowledged PointerSettingsUpdate control messages.
                if let Some(pending) = slot.pending_pointer_settings.as_mut()
                    && now.saturating_duration_since(pending.last_sent)
                        >= timing.handshake_retransmit_interval
                {
                    let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
                    if ctr >= COUNTER_HARD_LIMIT {
                        rekey_targets.push(Arc::clone(tx));
                    } else if encode_control_frame_into(
                        control_packet::Kind::PointerSettingsUpdate(PointerSettingsUpdate {
                            seq: pending.seq,
                            settings: Some(pending.settings.clone()),
                        }),
                        tx.peer_sid,
                        ctr,
                        &tx.cipher,
                        &mut plain_buf,
                        &mut wire_buf,
                    ) {
                        pending.last_sent = now;
                        tx.last_tx_ms.store(now_ms, Ordering::Relaxed);
                        outbound.push((wire_buf.clone(), addr));
                    }
                }

                // Retransmit unacknowledged PointerMeasureStart control messages.
                if let Some(pending) = slot.pending_measure_start.as_mut()
                    && now.saturating_duration_since(pending.last_sent)
                        >= timing.reliable_retransmit_interval
                {
                    let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
                    if ctr >= COUNTER_HARD_LIMIT {
                        rekey_targets.push(Arc::clone(tx));
                    } else if encode_control_frame_into(
                        control_packet::Kind::PointerMeasureStart(PointerMeasureStart {
                            session_id: pending.session_id,
                            duration_ms: pending.duration_ms,
                        }),
                        tx.peer_sid,
                        ctr,
                        &tx.cipher,
                        &mut plain_buf,
                        &mut wire_buf,
                    ) {
                        pending.last_sent = now;
                        tx.last_tx_ms.store(now_ms, Ordering::Relaxed);
                        outbound.push((wire_buf.clone(), addr));
                    }
                }

                // Retransmit unacknowledged PointerMeasureResult control messages.
                if let Some(pending) = slot.pending_measure_result.as_mut()
                    && now.saturating_duration_since(pending.last_sent)
                        >= timing.reliable_retransmit_interval
                {
                    let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
                    if ctr >= COUNTER_HARD_LIMIT {
                        rekey_targets.push(Arc::clone(tx));
                    } else if encode_control_frame_into(
                        control_packet::Kind::PointerMeasureResult(pending.result.clone()),
                        tx.peer_sid,
                        ctr,
                        &tx.cipher,
                        &mut plain_buf,
                        &mut wire_buf,
                    ) {
                        pending.last_sent = now;
                        tx.last_tx_ms.store(now_ms, Ordering::Relaxed);
                        outbound.push((wire_buf.clone(), addr));
                    }
                }

                // Retransmit unacknowledged ModulePresenceUpdate control messages.
                if let Some(pending) = slot.pending_module_presence.as_mut()
                    && now.saturating_duration_since(pending.last_sent)
                        >= timing.handshake_retransmit_interval
                {
                    let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
                    if ctr >= COUNTER_HARD_LIMIT {
                        rekey_targets.push(Arc::clone(tx));
                    } else if encode_control_frame_into(
                        control_packet::Kind::ModulePresenceUpdate(ModulePresenceUpdate {
                            seq: pending.seq,
                            modules: pending.modules.clone(),
                        }),
                        tx.peer_sid,
                        ctr,
                        &tx.cipher,
                        &mut plain_buf,
                        &mut wire_buf,
                    ) {
                        pending.last_sent = now;
                        tx.last_tx_ms.store(now_ms, Ordering::Relaxed);
                        outbound.push((wire_buf.clone(), addr));
                    }
                }

                // Confirmation Ping until responder acknowledges the new session,
                // or regular keepalive Ping when idle.
                let needs_confirm_ping = !tx.confirmed_by_peer.load(Ordering::Acquire)
                    && now_ms.saturating_sub(tx.last_confirm_ping_ms.load(Ordering::Relaxed))
                        >= timing.handshake_retransmit_interval.as_millis() as u64;
                let last_tx_ms = tx.last_tx_ms.load(Ordering::Relaxed);
                let needs_keepalive_ping = now_ms.saturating_sub(last_tx_ms)
                    >= timing.keepalive_interval.as_millis() as u64;
                if needs_confirm_ping || needs_keepalive_ping {
                    let ctr = tx.tx_counter.fetch_add(1, Ordering::Relaxed);
                    if ctr < COUNTER_HARD_LIMIT {
                        let seq = ping_base + pings_sent;
                        pings_sent += 1;
                        if encode_control_frame_into(
                            control_packet::Kind::Ping(Ping {
                                seq,
                                timestamp_nanos: inner.now_nanos(),
                            }),
                            tx.peer_sid,
                            ctr,
                            &tx.cipher,
                            &mut plain_buf,
                            &mut wire_buf,
                        ) {
                            tx.last_tx_ms.store(now_ms, Ordering::Relaxed);
                            if needs_confirm_ping {
                                tx.last_confirm_ping_ms.store(now_ms, Ordering::Relaxed);
                            }
                            outbound.push((wire_buf.clone(), addr));
                        }
                    }
                }
            }

            table.next_ping_seq += pings_sent;
            for (_, sid) in &liveness_lost {
                table.sid_to_peer.remove(sid);
            }
            drop(table);

            inner
                .has_pending_reliable_input
                .store(any_reliable_pending, Ordering::Release);

            for (fp, _) in liveness_lost {
                let mod_evs = inner
                    .module_state
                    .lock()
                    .unwrap()
                    .on_peer_disconnected(&fp, "liveness lost");
                for ev in mod_evs {
                    inner.emit(ev);
                }
                inner.emit(NetEvent::PeerLivenessLost { peer: fp });
            }
            for tx in rekey_targets {
                trigger_rekey(inner, &tx);
            }
            let dropped = inner.tx_transient_drops.load(Ordering::Relaxed);
            if dropped > 0 {
                let should_report = {
                    let mut last = inner.last_tx_drop_report.lock().unwrap();
                    let due = last.is_none_or(|prev| {
                        now.saturating_duration_since(prev) >= TRANSIENT_ERROR_REPORT_INTERVAL
                    });
                    if due {
                        *last = Some(now);
                    }
                    due
                };
                if should_report {
                    let count = inner.tx_transient_drops.swap(0, Ordering::AcqRel);
                    if count > 0 {
                        inner.emit(NetEvent::TransientSocketError {
                            op: "send_to",
                            detail: format!("{count} transient datagram send failure(s)"),
                        });
                    }
                }
            }
            let unknown_drops = inner.unknown_sid_drops_pending.load(Ordering::Relaxed);
            if unknown_drops > 0 {
                let should_report = {
                    let mut last = inner.last_unknown_sid_report.lock().unwrap();
                    let due = last.is_none_or(|prev| {
                        now.saturating_duration_since(prev) >= TRANSIENT_ERROR_REPORT_INTERVAL
                    });
                    if due {
                        *last = Some(now);
                    }
                    due
                };
                if should_report {
                    let count = inner.unknown_sid_drops_pending.swap(0, Ordering::AcqRel);
                    let last_sample = *inner
                        .last_unknown_sid_drop
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if count > 0
                        && let Some((last_session_id, last_src_addr)) = last_sample
                    {
                        inner.emit(NetEvent::UnknownSessionPacketsDropped {
                            count,
                            last_session_id,
                            last_src_addr,
                        });
                    }
                }
            }
        }

        for (bytes, addr) in outbound.drain(..) {
            inner.send_bytes(&bytes, addr);
        }

        let module_wait = if !resumed {
            crate::module::drive_module_timer(
                inner,
                now,
                now_ms,
                inner.config.timing.reliable_retransmit_interval,
            )
        } else {
            None
        };

        flush_dirty_trust(inner, false);

        let mut step = inner
            .config
            .timing
            .reliable_retransmit_interval
            .min(TIMER_POLL_CAP)
            .max(Duration::from_millis(2));
        if let Some(wait) = module_wait {
            step = step.min(wait.max(Duration::from_millis(1)));
        }
        let guard = inner.timer_wake_lock.lock().unwrap();
        if !inner.shutdown.load(Ordering::Acquire) {
            let _ = inner.timer_wake_cv.wait_timeout(guard, step);
        }
    }
    panic_guard.disarm();
}

fn configure_udp_socket_buffers(socket: &UdpSocket) {
    let sock_ref = socket2::SockRef::from(socket);
    let _ = sock_ref.set_recv_buffer_size(UDP_RECV_BUF_BYTES);
    let _ = sock_ref.set_send_buffer_size(UDP_SEND_BUF_BYTES);
}

fn normalize_edge_ratio(position: f64) -> f64 {
    if position.is_finite() {
        position.clamp(0.0, 1.0)
    } else {
        0.5
    }
}

fn random_non_zero_u32() -> Result<u32, NetError> {
    let mut bytes = [0u8; 4];
    loop {
        getrandom::fill(&mut bytes).map_err(|err| NetError::Random(err.to_string()))?;
        let val = u32::from_ne_bytes(bytes);
        if val != 0 {
            return Ok(val);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ManualClock, TimingConfig};
    use omniput_proto::{ButtonCode, KeyCode, KeyState};
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::time::Instant;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let s = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "omniput-net-node-test-{tag}-{}-{s}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn fast_config(name: &str) -> NetConfig {
        let mut cfg = NetConfig::loopback(name);
        cfg.timing = TimingConfig {
            handshake_retransmit_interval: Duration::from_millis(25),
            handshake_total_timeout: Duration::from_millis(800),
            pair_confirm_timeout: Duration::from_secs(5),
            reliable_retransmit_interval: Duration::from_millis(15),
            held_snapshot_interval: Duration::from_millis(60),
            keepalive_interval: Duration::from_millis(80),
            liveness_timeout: Duration::from_millis(350),
        };
        cfg
    }

    fn wait_for_event<F>(rx: &mpsc::Receiver<NetEvent>, timeout: Duration, mut pred: F) -> NetEvent
    where
        F: FnMut(&NetEvent) -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(!rem.is_zero(), "timed out waiting for expected NetEvent");
            let ev = rx
                .recv_timeout(rem)
                .expect("event channel closed or timed out");
            if pred(&ev) {
                return ev;
            }
        }
    }

    fn pair_two_nodes(
        node_a: &NetNode,
        rx_a: &mpsc::Receiver<NetEvent>,
        node_b: &NetNode,
        rx_b: &mpsc::Receiver<NetEvent>,
        target_b_addr: SocketAddr,
    ) {
        node_b.open_default_pairing_window();
        let id_a = node_a.start_pairing(target_b_addr).unwrap();

        let (code_a, fp_b) = match wait_for_event(rx_a, Duration::from_secs(3), |e| {
            matches!(e, NetEvent::PairingRequested { .. })
        }) {
            NetEvent::PairingRequested {
                code,
                peer_fingerprint,
                ..
            } => (code, peer_fingerprint),
            _ => unreachable!(),
        };

        let (id_b, code_b, fp_a) = match wait_for_event(rx_b, Duration::from_secs(3), |e| {
            matches!(e, NetEvent::PairingRequested { .. })
        }) {
            NetEvent::PairingRequested {
                id,
                code,
                peer_fingerprint,
                ..
            } => (id, code, peer_fingerprint),
            _ => unreachable!(),
        };

        assert_eq!(code_a, code_b);
        assert_eq!(fp_a, node_a.local_fingerprint());
        assert_eq!(fp_b, node_b.local_fingerprint());

        node_a.respond_pairing(id_a, true).unwrap();
        node_b.respond_pairing(id_b, true).unwrap();

        wait_for_event(rx_a, Duration::from_secs(3), |e| {
            matches!(e, NetEvent::PairingSucceeded { .. })
        });
        wait_for_event(rx_a, Duration::from_secs(3), |e| {
            matches!(e, NetEvent::PeerConnected { .. })
        });
        wait_for_event(rx_b, Duration::from_secs(3), |e| {
            matches!(e, NetEvent::PairingSucceeded { .. })
        });
        wait_for_event(rx_b, Duration::from_secs(3), |e| {
            matches!(e, NetEvent::PeerConnected { .. })
        });
    }

    #[test]
    fn xx_pairing_then_kk_reconnect_over_loopback() {
        let dir = TempDir::new("xx-kk");
        let path_a = dir.0.join("a.ctmt");
        let path_b = dir.0.join("b.ctmt");

        let trust_a = TrustStore::load_or_create(path_a.clone(), "node-a").unwrap();
        let trust_b = TrustStore::load_or_create(path_b.clone(), "node-b").unwrap();

        let (mut node_a, rx_a) = NetNode::bind(fast_config("node-a"), trust_a).unwrap();
        let (mut node_b, rx_b) = NetNode::bind(fast_config("node-b"), trust_b).unwrap();

        let addr_b = node_b.local_addr();
        pair_two_nodes(&node_a, &rx_a, &node_b, &rx_b, addr_b);

        let fp_b = node_b.local_fingerprint();
        let mut scratch = SendScratch::new();
        node_a
            .send_input(
                &fp_b,
                Event::Key {
                    code: KeyCode::A,
                    state: KeyState::Press,
                },
                &mut scratch,
            )
            .unwrap();
        wait_for_event(&rx_b, Duration::from_secs(2), |e| {
            matches!(
                e,
                NetEvent::InputReceived {
                    event: Event::Key {
                        code: KeyCode::A,
                        state: KeyState::Press
                    },
                    ..
                }
            )
        });

        // Restart both nodes from persisted trust stores and reconnect via Noise KK.
        node_a.shutdown();
        node_b.shutdown();

        let trust_a2 = TrustStore::load(path_a).unwrap();
        let trust_b2 = TrustStore::load(path_b).unwrap();
        let (mut node_a2, rx_a2) = NetNode::bind(fast_config("node-a"), trust_a2).unwrap();
        let (mut node_b2, rx_b2) = NetNode::bind(fast_config("node-b"), trust_b2).unwrap();

        node_a2.connect_peer(&fp_b, node_b2.local_addr()).unwrap();
        wait_for_event(&rx_a2, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PeerConnected { .. })
        });
        wait_for_event(&rx_b2, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PeerConnected { .. })
        });

        node_a2
            .send_input(&fp_b, Event::PointerMotion { dx: 12, dy: -7 }, &mut scratch)
            .unwrap();
        wait_for_event(&rx_b2, Duration::from_secs(2), |e| {
            matches!(
                e,
                NetEvent::InputReceived {
                    event: Event::PointerMotion { dx: 12, dy: -7 },
                    ..
                }
            )
        });

        node_a2.shutdown();
        node_b2.shutdown();
    }

    #[test]
    fn pairing_refusal_mismatch_and_closed_window_store_nothing() {
        let dir = TempDir::new("pair-reject");
        let path_a = dir.0.join("a.ctmt");
        let path_b = dir.0.join("b.ctmt");

        let trust_a = TrustStore::load_or_create(path_a.clone(), "node-a").unwrap();
        let trust_b = TrustStore::load_or_create(path_b.clone(), "node-b").unwrap();
        let (mut node_a, rx_a) = NetNode::bind(fast_config("node-a"), trust_a).unwrap();
        let (mut node_b, rx_b) = NetNode::bind(fast_config("node-b"), trust_b).unwrap();

        // 1. Pairing window closed on B -> immediate PairingWindowClosed, nothing stored.
        let _id1 = node_a.start_pairing(node_b.local_addr()).unwrap();
        let ev = wait_for_event(&rx_a, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PairingFailed { .. })
        });
        assert!(matches!(
            ev,
            NetEvent::PairingFailed {
                reason: PairingFailure::PairingWindowClosed,
                ..
            }
        ));
        assert!(node_a.trusted_peers().is_empty());
        assert!(node_b.trusted_peers().is_empty());

        // 2. Open window, complete XX, A accepts while B refuses (e.g. code mismatch) -> neither stores.
        node_b.open_default_pairing_window();
        let id_a = node_a.start_pairing(node_b.local_addr()).unwrap();
        wait_for_event(&rx_a, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PairingRequested { .. })
        });
        let id_b = match wait_for_event(&rx_b, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PairingRequested { .. })
        }) {
            NetEvent::PairingRequested { id, .. } => id,
            _ => unreachable!(),
        };

        node_a.respond_pairing(id_a, true).unwrap();
        node_b.respond_pairing(id_b, false).unwrap();

        let fail_b = wait_for_event(&rx_b, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PairingFailed { .. })
        });
        let fail_a = wait_for_event(&rx_a, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PairingFailed { .. })
        });
        assert!(matches!(
            fail_b,
            NetEvent::PairingFailed {
                reason: PairingFailure::LocalRejected,
                ..
            }
        ));
        assert!(matches!(
            fail_a,
            NetEvent::PairingFailed {
                reason: PairingFailure::RemoteRejected,
                ..
            }
        ));
        assert!(node_a.trusted_peers().is_empty());
        assert!(node_b.trusted_peers().is_empty());

        node_a.shutdown();
        node_b.shutdown();

        assert!(TrustStore::load(path_a).unwrap().peers().is_empty());
        assert!(TrustStore::load(path_b).unwrap().peers().is_empty());
    }

    #[test]
    fn mitm_xx_produces_mismatching_codes_and_stores_nothing() {
        let dir = TempDir::new("mitm-mismatch");
        let path_a = dir.0.join("a.ctmt");
        let path_b = dir.0.join("b.ctmt");
        let path_m1 = dir.0.join("m1.ctmt");
        let path_m2 = dir.0.join("m2.ctmt");

        let (mut node_a, rx_a) = NetNode::bind(
            fast_config("node-a"),
            TrustStore::load_or_create(path_a.clone(), "node-a").unwrap(),
        )
        .unwrap();
        let (mut node_b, rx_b) = NetNode::bind(
            fast_config("node-b"),
            TrustStore::load_or_create(path_b.clone(), "node-b").unwrap(),
        )
        .unwrap();
        let (mut mitm_r, rx_m1) = NetNode::bind(
            fast_config("mitm-r"),
            TrustStore::load_or_create(path_m1, "mitm-r").unwrap(),
        )
        .unwrap();
        let (mut mitm_i, rx_m2) = NetNode::bind(
            fast_config("mitm-i"),
            TrustStore::load_or_create(path_m2, "mitm-i").unwrap(),
        )
        .unwrap();

        mitm_r.open_default_pairing_window();
        node_b.open_default_pairing_window();

        let id_a = node_a.start_pairing(mitm_r.local_addr()).unwrap();
        let id_m2 = mitm_i.start_pairing(node_b.local_addr()).unwrap();

        let code_a = match wait_for_event(&rx_a, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PairingRequested { .. })
        }) {
            NetEvent::PairingRequested { code, .. } => code,
            _ => unreachable!(),
        };
        let _ = wait_for_event(&rx_m1, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PairingRequested { .. })
        });
        let _ = wait_for_event(&rx_m2, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PairingRequested { .. })
        });
        let (id_b, code_b) = match wait_for_event(&rx_b, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PairingRequested { .. })
        }) {
            NetEvent::PairingRequested { id, code, .. } => (id, code),
            _ => unreachable!(),
        };

        assert_ne!(
            code_a, code_b,
            "MITM split handshakes must yield different codes"
        );
        node_a.respond_pairing(id_a, false).unwrap();
        node_b.respond_pairing(id_b, false).unwrap();
        let _ = id_m2;

        wait_for_event(&rx_a, Duration::from_secs(2), |e| {
            matches!(
                e,
                NetEvent::PairingFailed {
                    reason: PairingFailure::LocalRejected,
                    ..
                }
            )
        });
        wait_for_event(&rx_b, Duration::from_secs(2), |e| {
            matches!(
                e,
                NetEvent::PairingFailed {
                    reason: PairingFailure::LocalRejected,
                    ..
                }
            )
        });

        node_a.shutdown();
        node_b.shutdown();
        mitm_r.shutdown();
        mitm_i.shutdown();

        assert!(TrustStore::load(path_a).unwrap().peers().is_empty());
        assert!(TrustStore::load(path_b).unwrap().peers().is_empty());
    }

    #[test]
    fn unknown_key_kk_is_rejected() {
        let dir = TempDir::new("unknown-kk");
        let trust_a = TrustStore::load_or_create(dir.0.join("a.ctmt"), "node-a").unwrap();
        let trust_b = TrustStore::load_or_create(dir.0.join("b.ctmt"), "node-b").unwrap();
        let pk_b = *trust_b.local_public_key();
        let pk_a = *trust_a.local_public_key();

        let (mut node_b, _rx_b) = NetNode::bind(fast_config("node-b"), trust_b).unwrap();

        // Raw rogue initiator pretends to know B's public key and initiates KK without B trusting A.
        let rogue_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        rogue_sock
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let params: snow::params::NoiseParams = NOISE_KK_PATTERN.parse().unwrap();
        let mut hs = snow::Builder::new(params)
            .local_private_key(trust_a.local_private_key())
            .unwrap()
            .remote_public_key(&pk_b)
            .unwrap()
            .prologue(NOISE_PROLOGUE)
            .unwrap()
            .build_initiator()
            .unwrap();
        let mut noise_buf = [0u8; 256];
        let n = hs.write_message(&[], &mut noise_buf).unwrap();
        let pkt = HandshakePacket {
            protocol_version: PROTOCOL_VERSION,
            pattern: HandshakePattern::Kk as i32,
            step: 1,
            sender_session_id: 0xDEAD_BEEF,
            target_session_id: 0,
            sender_static_key: pk_a.to_vec(),
            noise_payload: noise_buf[..n].to_vec(),
        };
        let mut proto_buf = Vec::new();
        let mut wire_buf = Vec::new();
        encode_handshake_into(&pkt, &mut proto_buf).unwrap();
        encode_unencrypted_frame_into(PacketKind::Handshake, &proto_buf, &mut wire_buf).unwrap();
        rogue_sock.send_to(&wire_buf, node_b.local_addr()).unwrap();

        let mut resp = [0u8; 512];
        let (len, _) = rogue_sock.recv_from(&mut resp).unwrap();
        let DecodedDatagram::HandshakeReject(rej_bytes) = parse_datagram(&resp[..len]).unwrap()
        else {
            panic!("expected HandshakeReject");
        };
        let rej = decode_handshake_reject(rej_bytes).unwrap();
        assert_eq!(rej.target_session_id, 0xDEAD_BEEF);
        assert_eq!(rej.reason, RejectReason::UnknownPeer as i32);

        node_b.shutdown();
    }

    #[test]
    fn replay_and_reordering_over_loopback_proxy() {
        let dir = TempDir::new("replay-proxy");
        let trust_a = TrustStore::load_or_create(dir.0.join("a.ctmt"), "node-a").unwrap();
        let trust_b = TrustStore::load_or_create(dir.0.join("b.ctmt"), "node-b").unwrap();

        let (mut node_a, rx_a) = NetNode::bind(fast_config("node-a"), trust_a).unwrap();
        let (mut node_b, rx_b) = NetNode::bind(fast_config("node-b"), trust_b).unwrap();

        // In-process proxy socket on loopback capturing & replaying encrypted packets.
        let proxy_for_a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let proxy_for_b = UdpSocket::bind("127.0.0.1:0").unwrap();
        let proxy_a_addr = proxy_for_a.local_addr().unwrap();
        let b_addr = node_b.local_addr();
        let stop = Arc::new(AtomicBool::new(false));
        let recorded_input = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));

        let stop_ab = Arc::clone(&stop);
        let rec_ab = Arc::clone(&recorded_input);
        let fwd_b = proxy_for_b.try_clone().unwrap();
        let fwd_a = proxy_for_a.try_clone().unwrap();
        let a_peer = Arc::new(Mutex::new(None::<SocketAddr>));
        let a_peer_ab = Arc::clone(&a_peer);

        let t_ab = thread::spawn(move || {
            proxy_for_a
                .set_read_timeout(Some(Duration::from_millis(20)))
                .unwrap();
            let mut buf = [0u8; 4096];
            let mut hold: Option<Vec<u8>> = None;
            while !stop_ab.load(Ordering::Acquire) {
                if let Ok((n, src)) = proxy_for_a.recv_from(&mut buf) {
                    *a_peer_ab.lock().unwrap() = Some(src);
                    let pkt = buf[..n].to_vec();
                    if let Ok(DecodedDatagram::Transport(hdr)) = parse_datagram(&pkt)
                        && hdr.kind == PacketKind::Input
                    {
                        rec_ab.lock().unwrap().push(pkt.clone());
                        // Reorder: hold first input packet, send after second arrives!
                        if let Some(prev) = hold.take() {
                            let _ = fwd_b.send_to(&pkt, b_addr);
                            let _ = fwd_b.send_to(&prev, b_addr);
                            continue;
                        }
                        hold = Some(pkt);
                        continue;
                    }
                    let _ = fwd_b.send_to(&pkt, b_addr);
                }
            }
        });

        let stop_ba = Arc::clone(&stop);
        let a_peer_ba = Arc::clone(&a_peer);
        let t_ba = thread::spawn(move || {
            proxy_for_b
                .set_read_timeout(Some(Duration::from_millis(20)))
                .unwrap();
            let mut buf = [0u8; 4096];
            while !stop_ba.load(Ordering::Acquire) {
                if let Ok((n, _)) = proxy_for_b.recv_from(&mut buf)
                    && let Some(a_addr) = *a_peer_ba.lock().unwrap()
                {
                    let _ = fwd_a.send_to(&buf[..n], a_addr);
                }
            }
        });

        pair_two_nodes(&node_a, &rx_a, &node_b, &rx_b, proxy_a_addr);

        let fp_b = node_b.local_fingerprint();
        let mut scratch = SendScratch::new();
        node_a
            .send_input(&fp_b, Event::PointerMotion { dx: 1, dy: 1 }, &mut scratch)
            .unwrap();
        node_a
            .send_input(&fp_b, Event::PointerMotion { dx: 2, dy: 2 }, &mut scratch)
            .unwrap();

        // Both reordered motions arrive once
        wait_for_event(&rx_b, Duration::from_secs(2), |e| {
            matches!(
                e,
                NetEvent::InputReceived {
                    event: Event::PointerMotion { dx: 2, dy: 2 },
                    ..
                }
            )
        });
        wait_for_event(&rx_b, Duration::from_secs(2), |e| {
            matches!(
                e,
                NetEvent::InputReceived {
                    event: Event::PointerMotion { dx: 1, dy: 1 },
                    ..
                }
            )
        });

        // Replay the exact captured encrypted datagrams; anti-replay window must drop them.
        let captured = recorded_input.lock().unwrap().clone();
        assert_eq!(captured.len(), 2);
        let replay_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        for pkt in &captured {
            replay_sock.send_to(pkt, b_addr).unwrap();
        }
        thread::sleep(Duration::from_millis(40));
        while let Ok(ev) = rx_b.try_recv() {
            assert!(
                !matches!(ev, NetEvent::InputReceived { .. }),
                "replayed encrypted packet was accepted: {ev:?}"
            );
        }

        stop.store(true, Ordering::Release);
        let _ = t_ab.join();
        let _ = t_ba.join();
        node_a.shutdown();
        node_b.shutdown();
    }

    #[test]
    fn reliable_delivery_under_lossy_duplicating_reordering_relay() {
        let dir = TempDir::new("lossy-relay");
        let trust_a = TrustStore::load_or_create(dir.0.join("a.ctmt"), "node-a").unwrap();
        let trust_b = TrustStore::load_or_create(dir.0.join("b.ctmt"), "node-b").unwrap();

        let (mut node_a, rx_a) = NetNode::bind(fast_config("node-a"), trust_a).unwrap();
        let (mut node_b, rx_b) = NetNode::bind(fast_config("node-b"), trust_b).unwrap();

        let relay_a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let relay_b = UdpSocket::bind("127.0.0.1:0").unwrap();
        let relay_a_addr = relay_a.local_addr().unwrap();
        let b_addr = node_b.local_addr();
        let stop = Arc::new(AtomicBool::new(false));
        let a_addr_slot = Arc::new(Mutex::new(None::<SocketAddr>));

        // Deterministic fault injector: drops every 3rd Input packet, duplicates every 4th,
        // and swaps adjacent pairs on a rotating queue.
        let stop_ab = Arc::clone(&stop);
        let a_slot_1 = Arc::clone(&a_addr_slot);
        let tx_to_b = relay_b.try_clone().unwrap();
        let tx_to_a = relay_a.try_clone().unwrap();
        let t_ab = thread::spawn(move || {
            relay_a
                .set_read_timeout(Some(Duration::from_millis(10)))
                .unwrap();
            let mut buf = [0u8; 4096];
            let mut input_idx = 0usize;
            let mut queue: VecDeque<Vec<u8>> = VecDeque::new();
            while !stop_ab.load(Ordering::Acquire) {
                if let Ok((n, src)) = relay_a.recv_from(&mut buf) {
                    *a_slot_1.lock().unwrap() = Some(src);
                    let pkt = buf[..n].to_vec();
                    if let Ok(DecodedDatagram::Transport(hdr)) = parse_datagram(&pkt)
                        && hdr.kind == PacketKind::Input
                    {
                        input_idx += 1;
                        if input_idx.is_multiple_of(3) {
                            continue; // drop
                        }
                        if input_idx.is_multiple_of(4) {
                            queue.push_back(pkt.clone()); // duplicate
                        }
                        if queue.len() == 1 {
                            let prev = queue.pop_front().unwrap();
                            let _ = tx_to_b.send_to(&pkt, b_addr);
                            let _ = tx_to_b.send_to(&prev, b_addr);
                        } else {
                            queue.push_back(pkt);
                            while let Some(item) = queue.pop_front() {
                                let _ = tx_to_b.send_to(&item, b_addr);
                            }
                        }
                        continue;
                    }
                    let _ = tx_to_b.send_to(&pkt, b_addr);
                } else if let Some(item) = queue.pop_front() {
                    let _ = tx_to_b.send_to(&item, b_addr);
                }
            }
        });

        let stop_ba = Arc::clone(&stop);
        let a_slot_2 = Arc::clone(&a_addr_slot);
        let t_ba = thread::spawn(move || {
            relay_b
                .set_read_timeout(Some(Duration::from_millis(10)))
                .unwrap();
            let mut buf = [0u8; 4096];
            let mut ack_idx = 0usize;
            while !stop_ba.load(Ordering::Acquire) {
                if let Ok((n, _)) = relay_b.recv_from(&mut buf)
                    && let Some(a_addr) = *a_slot_2.lock().unwrap()
                {
                    ack_idx += 1;
                    // Also drop every 5th return packet to test Ack loss recovery.
                    if ack_idx.is_multiple_of(5)
                        && matches!(
                            parse_datagram(&buf[..n]),
                            Ok(DecodedDatagram::Transport(hdr)) if hdr.kind == PacketKind::Input
                        )
                    {
                        continue;
                    }
                    let _ = tx_to_a.send_to(&buf[..n], a_addr);
                }
            }
        });

        pair_two_nodes(&node_a, &rx_a, &node_b, &rx_b, relay_a_addr);

        let expected = vec![
            Event::Key {
                code: KeyCode::LEFT_CTRL,
                state: KeyState::Press,
            },
            Event::Key {
                code: KeyCode::A,
                state: KeyState::Press,
            },
            Event::Key {
                code: KeyCode::A,
                state: KeyState::Release,
            },
            Event::Button {
                code: ButtonCode::LEFT,
                state: KeyState::Press,
            },
            Event::Button {
                code: ButtonCode::LEFT,
                state: KeyState::Release,
            },
            Event::Key {
                code: KeyCode::LEFT_CTRL,
                state: KeyState::Release,
            },
        ];

        let fp_b = node_b.local_fingerprint();
        let mut scratch = SendScratch::new();
        for &ev in &expected {
            node_a.send_input(&fp_b, ev, &mut scratch).unwrap();
        }

        let mut received = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while received.len() < expected.len() && Instant::now() < deadline {
            if let Ok(NetEvent::InputReceived { event, .. }) =
                rx_b.recv_timeout(Duration::from_millis(50))
            {
                received.push(event);
            }
        }
        assert_eq!(received, expected);

        // Wait past snapshot interval and verify zero spurious extra events arrive.
        thread::sleep(Duration::from_millis(120));
        while let Ok(ev) = rx_b.try_recv() {
            assert!(
                !matches!(ev, NetEvent::InputReceived { .. }),
                "unexpected extra event after convergence: {ev:?}"
            );
        }

        stop.store(true, Ordering::Release);
        let _ = t_ab.join();
        let _ = t_ba.join();
        node_a.shutdown();
        node_b.shutdown();
    }

    #[test]
    fn liveness_timeout_and_counter_exhaustion_rehandshake() {
        let dir = TempDir::new("liveness-rekey");
        let trust_a = TrustStore::load_or_create(dir.0.join("a.ctmt"), "node-a").unwrap();
        let trust_b = TrustStore::load_or_create(dir.0.join("b.ctmt"), "node-b").unwrap();

        let mut cfg_a = fast_config("node-a");
        cfg_a.rekey_counter_limit = 4; // low threshold to test automatic KK re-handshake

        let (mut node_a, rx_a) = NetNode::bind(cfg_a, trust_a).unwrap();
        let (mut node_b, rx_b) = NetNode::bind(fast_config("node-b"), trust_b).unwrap();

        pair_two_nodes(&node_a, &rx_a, &node_b, &rx_b, node_b.local_addr());

        // Drain initial PeerConnected events.
        while rx_a.try_recv().is_ok() {}
        while rx_b.try_recv().is_ok() {}

        let fp_b = node_b.local_fingerprint();
        let mut scratch = SendScratch::new();
        for i in 0..6 {
            node_a
                .send_input(&fp_b, Event::PointerMotion { dx: i, dy: i }, &mut scratch)
                .unwrap();
        }

        // Reaching rekey_counter_limit triggers automatic KK re-handshake -> new PeerConnected.
        wait_for_event(&rx_a, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PeerConnected { .. })
        });
        wait_for_event(&rx_b, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PeerConnected { .. })
        });

        // Traffic keeps flowing after re-handshake.
        node_a
            .send_input(
                &fp_b,
                Event::Key {
                    code: KeyCode::B,
                    state: KeyState::Press,
                },
                &mut scratch,
            )
            .unwrap();
        wait_for_event(&rx_b, Duration::from_secs(2), |e| {
            matches!(
                e,
                NetEvent::InputReceived {
                    event: Event::Key {
                        code: KeyCode::B,
                        state: KeyState::Press
                    },
                    ..
                }
            )
        });

        // Simulate silent peer loss (no Disconnect packet) -> B must emit PeerLivenessLost within liveness_timeout.
        node_a.shutdown_silent();
        wait_for_event(&rx_b, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PeerLivenessLost { .. })
        });

        node_b.shutdown();
    }

    #[test]
    fn graceful_shutdown_notifies_peer_immediately_without_liveness_loss() {
        let dir = TempDir::new("graceful-disconnect");
        let trust_a = TrustStore::load_or_create(dir.0.join("a.ctmt"), "node-a").unwrap();
        let trust_b = TrustStore::load_or_create(dir.0.join("b.ctmt"), "node-b").unwrap();

        let (mut node_a, rx_a) = NetNode::bind(fast_config("node-a"), trust_a).unwrap();
        let (mut node_b, rx_b) = NetNode::bind(fast_config("node-b"), trust_b).unwrap();

        pair_two_nodes(&node_a, &rx_a, &node_b, &rx_b, node_b.local_addr());
        let fp_a = node_a.local_fingerprint();
        assert!(node_b.is_peer_connected(&fp_a));

        while rx_b.try_recv().is_ok() {}

        node_a.shutdown();

        let ev = wait_for_event(&rx_b, Duration::from_secs(1), |e| {
            matches!(e, NetEvent::PeerDisconnected { .. })
        });
        assert!(matches!(
            ev,
            NetEvent::PeerDisconnected {
                peer,
                kind: DisconnectKind::Shutdown,
                ..
            } if peer == fp_a
        ));
        assert!(!node_b.is_peer_connected(&fp_a));
        drain_and_assert_no_liveness_lost(&rx_b, "graceful-shutdown");

        node_b.shutdown();
    }

    fn drain_and_assert_no_liveness_lost(rx: &mpsc::Receiver<NetEvent>, label: &str) {
        while let Ok(ev) = rx.try_recv() {
            assert!(
                !matches!(ev, NetEvent::PeerLivenessLost { .. }),
                "unexpected PeerLivenessLost on {label}: {ev:?}"
            );
            assert!(
                !matches!(ev, NetEvent::PairingFailed { .. }),
                "unexpected PairingFailed on {label}: {ev:?}"
            );
        }
    }

    fn assert_delayed_confirmation(initiator_first: bool) {
        let tag = if initiator_first {
            "delay-init-first"
        } else {
            "delay-resp-first"
        };
        let dir = TempDir::new(tag);
        let path_a = dir.0.join("a.ctmt");
        let path_b = dir.0.join("b.ctmt");

        let cfg_a = fast_config("node-a");
        let cfg_b = fast_config("node-b");
        // Delay strictly longer than handshake_retransmit_interval (25ms),
        // keepalive_interval (80ms), and liveness_timeout (350ms), but well
        // within pair_confirm_timeout (5s).
        let delay = Duration::from_millis(600);
        assert!(delay > cfg_a.timing.handshake_retransmit_interval);
        assert!(delay > cfg_a.timing.keepalive_interval);
        assert!(delay > cfg_a.timing.liveness_timeout);

        let (mut node_a, rx_a) = NetNode::bind(
            cfg_a,
            TrustStore::load_or_create(path_a.clone(), "node-a").unwrap(),
        )
        .unwrap();
        let (mut node_b, rx_b) = NetNode::bind(
            cfg_b,
            TrustStore::load_or_create(path_b.clone(), "node-b").unwrap(),
        )
        .unwrap();

        node_b.open_default_pairing_window();
        let id_a = node_a.start_pairing(node_b.local_addr()).unwrap();

        let (code_a, fp_b) = match wait_for_event(&rx_a, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PairingRequested { .. })
        }) {
            NetEvent::PairingRequested {
                code,
                peer_fingerprint,
                ..
            } => (code, peer_fingerprint),
            _ => unreachable!(),
        };
        let (id_b, code_b, fp_a) = match wait_for_event(&rx_b, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PairingRequested { .. })
        }) {
            NetEvent::PairingRequested {
                id,
                code,
                peer_fingerprint,
                ..
            } => (id, code, peer_fingerprint),
            _ => unreachable!(),
        };
        assert_eq!(code_a, code_b);

        if initiator_first {
            node_a.respond_pairing(id_a, true).unwrap();
            thread::sleep(delay);
            drain_and_assert_no_liveness_lost(&rx_a, "initiator-waiting");
            drain_and_assert_no_liveness_lost(&rx_b, "responder-waiting");
            node_b.respond_pairing(id_b, true).unwrap();
        } else {
            node_b.respond_pairing(id_b, true).unwrap();
            thread::sleep(delay);
            drain_and_assert_no_liveness_lost(&rx_a, "initiator-waiting");
            drain_and_assert_no_liveness_lost(&rx_b, "responder-waiting");
            node_a.respond_pairing(id_a, true).unwrap();
        }

        wait_for_event(&rx_a, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PairingSucceeded { .. })
        });
        wait_for_event(&rx_a, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PeerConnected { .. })
        });
        wait_for_event(&rx_b, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PairingSucceeded { .. })
        });
        wait_for_event(&rx_b, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PeerConnected { .. })
        });

        // Remain idle past liveness_timeout right after confirmation; keepalives
        // must keep both sessions healthy with zero PeerLivenessLost events.
        thread::sleep(Duration::from_millis(500));
        drain_and_assert_no_liveness_lost(&rx_a, "initiator-post-confirm");
        drain_and_assert_no_liveness_lost(&rx_b, "responder-post-confirm");

        // Bidirectional input must flow immediately in both directions.
        let mut scratch = SendScratch::new();
        node_a
            .send_input(
                &fp_b,
                Event::Key {
                    code: KeyCode::C,
                    state: KeyState::Press,
                },
                &mut scratch,
            )
            .unwrap();
        wait_for_event(&rx_b, Duration::from_secs(2), |e| {
            matches!(
                e,
                NetEvent::InputReceived {
                    event: Event::Key {
                        code: KeyCode::C,
                        state: KeyState::Press
                    },
                    ..
                }
            )
        });

        node_b
            .send_input(&fp_a, Event::PointerMotion { dx: 9, dy: -4 }, &mut scratch)
            .unwrap();
        wait_for_event(&rx_a, Duration::from_secs(2), |e| {
            matches!(
                e,
                NetEvent::InputReceived {
                    event: Event::PointerMotion { dx: 9, dy: -4 },
                    ..
                }
            )
        });

        node_a.shutdown();
        node_b.shutdown();
        assert_eq!(TrustStore::load(path_a).unwrap().peers().len(), 1);
        assert_eq!(TrustStore::load(path_b).unwrap().peers().len(), 1);
    }

    #[test]
    fn xx_pairing_initiator_first_with_confirmation_delay() {
        assert_delayed_confirmation(true);
    }

    #[test]
    fn xx_pairing_responder_first_with_confirmation_delay() {
        assert_delayed_confirmation(false);
    }

    #[test]
    fn xx_pairing_lossy_confirm_exchange_converges_without_split_brain() {
        let dir = TempDir::new("lossy-confirm");
        let path_a = dir.0.join("a.ctmt");
        let path_b = dir.0.join("b.ctmt");

        let (mut node_a, rx_a) = NetNode::bind(
            fast_config("node-a"),
            TrustStore::load_or_create(path_a.clone(), "node-a").unwrap(),
        )
        .unwrap();
        let (mut node_b, rx_b) = NetNode::bind(
            fast_config("node-b"),
            TrustStore::load_or_create(path_b.clone(), "node-b").unwrap(),
        )
        .unwrap();

        // Loopback relay that drops the first Control packet from B->A after the
        // initial PairDecisionAck (i.e. B's PairDecision), and the first Control
        // packet from A->B after B confirms (A's final PairDecisionAck).
        let relay_a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let relay_b = UdpSocket::bind("127.0.0.1:0").unwrap();
        let relay_a_addr = relay_a.local_addr().unwrap();
        let b_addr = node_b.local_addr();
        let stop = Arc::new(AtomicBool::new(false));
        let a_addr_slot = Arc::new(Mutex::new(None::<SocketAddr>));
        let drop_next_ab = Arc::new(AtomicBool::new(false));

        let stop_ab = Arc::clone(&stop);
        let a_slot_1 = Arc::clone(&a_addr_slot);
        let drop_ab = Arc::clone(&drop_next_ab);
        let tx_to_b = relay_b.try_clone().unwrap();
        let tx_to_a = relay_a.try_clone().unwrap();
        let t_ab = thread::spawn(move || {
            relay_a
                .set_read_timeout(Some(Duration::from_millis(10)))
                .unwrap();
            let mut buf = [0u8; 4096];
            while !stop_ab.load(Ordering::Acquire) {
                if let Ok((n, src)) = relay_a.recv_from(&mut buf) {
                    *a_slot_1.lock().unwrap() = Some(src);
                    let pkt = &buf[..n];
                    if matches!(
                        parse_datagram(pkt),
                        Ok(DecodedDatagram::Transport(hdr)) if hdr.kind == PacketKind::Control
                    ) && drop_ab.swap(false, Ordering::AcqRel)
                    {
                        continue;
                    }
                    let _ = tx_to_b.send_to(pkt, b_addr);
                }
            }
        });

        let stop_ba = Arc::clone(&stop);
        let a_slot_2 = Arc::clone(&a_addr_slot);
        let drop_ba_armed = Arc::new(AtomicBool::new(false));
        let drop_ba = Arc::clone(&drop_ba_armed);
        let t_ba = thread::spawn(move || {
            relay_b
                .set_read_timeout(Some(Duration::from_millis(10)))
                .unwrap();
            let mut buf = [0u8; 4096];
            while !stop_ba.load(Ordering::Acquire) {
                if let Ok((n, _)) = relay_b.recv_from(&mut buf)
                    && let Some(a_addr) = *a_slot_2.lock().unwrap()
                {
                    let pkt = &buf[..n];
                    if matches!(
                        parse_datagram(pkt),
                        Ok(DecodedDatagram::Transport(hdr)) if hdr.kind == PacketKind::Control
                    ) && drop_ba.swap(false, Ordering::AcqRel)
                    {
                        continue;
                    }
                    let _ = tx_to_a.send_to(pkt, a_addr);
                }
            }
        });

        node_b.open_default_pairing_window();
        let id_a = node_a.start_pairing(relay_a_addr).unwrap();
        wait_for_event(&rx_a, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PairingRequested { .. })
        });
        let id_b = match wait_for_event(&rx_b, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PairingRequested { .. })
        }) {
            NetEvent::PairingRequested { id, .. } => id,
            _ => unreachable!(),
        };

        // Initiator confirms first; wait until B acks it (so B has remote_decision=Some(true)),
        // then arm drops for BOTH B's PairDecision(true) and A's final PairDecisionAck(true).
        node_a.respond_pairing(id_a, true).unwrap();
        thread::sleep(Duration::from_millis(100));
        drop_ba_armed.store(true, Ordering::Release);
        drop_next_ab.store(true, Ordering::Release);
        thread::sleep(Duration::from_millis(350));

        node_b.respond_pairing(id_b, true).unwrap();

        wait_for_event(&rx_a, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PairingSucceeded { .. })
        });
        wait_for_event(&rx_b, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PairingSucceeded { .. })
        });

        let fp_b = node_b.local_fingerprint();
        let mut scratch = SendScratch::new();
        node_a
            .send_input(&fp_b, Event::PointerMotion { dx: 5, dy: 5 }, &mut scratch)
            .unwrap();
        wait_for_event(&rx_b, Duration::from_secs(2), |e| {
            matches!(
                e,
                NetEvent::InputReceived {
                    event: Event::PointerMotion { dx: 5, dy: 5 },
                    ..
                }
            )
        });

        stop.store(true, Ordering::Release);
        let _ = t_ab.join();
        let _ = t_ba.join();
        node_a.shutdown();
        node_b.shutdown();
        assert_eq!(TrustStore::load(path_a).unwrap().peers().len(), 1);
        assert_eq!(TrustStore::load(path_b).unwrap().peers().len(), 1);
    }

    #[test]
    fn xx_pairing_delayed_refusal_after_peer_accepted_stores_nothing() {
        for initiator_accepts_first in [true, false] {
            let dir = TempDir::new("delayed-refuse");
            let path_a = dir.0.join("a.ctmt");
            let path_b = dir.0.join("b.ctmt");

            let (mut node_a, rx_a) = NetNode::bind(
                fast_config("node-a"),
                TrustStore::load_or_create(path_a.clone(), "node-a").unwrap(),
            )
            .unwrap();
            let (mut node_b, rx_b) = NetNode::bind(
                fast_config("node-b"),
                TrustStore::load_or_create(path_b.clone(), "node-b").unwrap(),
            )
            .unwrap();

            node_b.open_default_pairing_window();
            let id_a = node_a.start_pairing(node_b.local_addr()).unwrap();
            wait_for_event(&rx_a, Duration::from_secs(2), |e| {
                matches!(e, NetEvent::PairingRequested { .. })
            });
            let id_b = match wait_for_event(&rx_b, Duration::from_secs(2), |e| {
                matches!(e, NetEvent::PairingRequested { .. })
            }) {
                NetEvent::PairingRequested { id, .. } => id,
                _ => unreachable!(),
            };

            if initiator_accepts_first {
                node_a.respond_pairing(id_a, true).unwrap();
                thread::sleep(Duration::from_millis(450));
                node_b.respond_pairing(id_b, false).unwrap();

                let fail_b = wait_for_event(&rx_b, Duration::from_secs(2), |e| {
                    matches!(e, NetEvent::PairingFailed { .. })
                });
                let fail_a = wait_for_event(&rx_a, Duration::from_secs(2), |e| {
                    matches!(e, NetEvent::PairingFailed { .. })
                });
                assert!(matches!(
                    fail_b,
                    NetEvent::PairingFailed {
                        reason: PairingFailure::LocalRejected,
                        ..
                    }
                ));
                assert!(matches!(
                    fail_a,
                    NetEvent::PairingFailed {
                        reason: PairingFailure::RemoteRejected,
                        ..
                    }
                ));
            } else {
                node_b.respond_pairing(id_b, true).unwrap();
                thread::sleep(Duration::from_millis(450));
                node_a.respond_pairing(id_a, false).unwrap();

                let fail_a = wait_for_event(&rx_a, Duration::from_secs(2), |e| {
                    matches!(e, NetEvent::PairingFailed { .. })
                });
                let fail_b = wait_for_event(&rx_b, Duration::from_secs(2), |e| {
                    matches!(e, NetEvent::PairingFailed { .. })
                });
                assert!(matches!(
                    fail_a,
                    NetEvent::PairingFailed {
                        reason: PairingFailure::LocalRejected,
                        ..
                    }
                ));
                assert!(matches!(
                    fail_b,
                    NetEvent::PairingFailed {
                        reason: PairingFailure::RemoteRejected,
                        ..
                    }
                ));
            }

            assert!(node_a.trusted_peers().is_empty());
            assert!(node_b.trusted_peers().is_empty());
            node_a.shutdown();
            node_b.shutdown();
            assert!(TrustStore::load(path_a).unwrap().peers().is_empty());
            assert!(TrustStore::load(path_b).unwrap().peers().is_empty());
        }
    }

    #[test]
    fn xx_pairing_confirmation_after_timeout_fails_and_stores_nothing() {
        for accept_one_early in [false, true] {
            let dir = TempDir::new("confirm-timeout");
            let path_a = dir.0.join("a.ctmt");
            let path_b = dir.0.join("b.ctmt");

            let mut cfg_a = fast_config("node-a");
            cfg_a.timing.pair_confirm_timeout = Duration::from_millis(200);
            cfg_a.timing.liveness_timeout = Duration::from_millis(100);
            let mut cfg_b = fast_config("node-b");
            cfg_b.timing.pair_confirm_timeout = Duration::from_millis(200);
            cfg_b.timing.liveness_timeout = Duration::from_millis(100);

            let (mut node_a, rx_a) = NetNode::bind(
                cfg_a,
                TrustStore::load_or_create(path_a.clone(), "node-a").unwrap(),
            )
            .unwrap();
            let (mut node_b, rx_b) = NetNode::bind(
                cfg_b,
                TrustStore::load_or_create(path_b.clone(), "node-b").unwrap(),
            )
            .unwrap();

            node_b.open_default_pairing_window();
            let id_a = node_a.start_pairing(node_b.local_addr()).unwrap();
            wait_for_event(&rx_a, Duration::from_secs(2), |e| {
                matches!(e, NetEvent::PairingRequested { .. })
            });
            let id_b = match wait_for_event(&rx_b, Duration::from_secs(2), |e| {
                matches!(e, NetEvent::PairingRequested { .. })
            }) {
                NetEvent::PairingRequested { id, .. } => id,
                _ => unreachable!(),
            };

            if accept_one_early {
                node_a.respond_pairing(id_a, true).unwrap();
            }

            let fail_a = wait_for_event(&rx_a, Duration::from_secs(2), |e| {
                matches!(e, NetEvent::PairingFailed { .. })
            });
            let fail_b = wait_for_event(&rx_b, Duration::from_secs(2), |e| {
                matches!(e, NetEvent::PairingFailed { .. })
            });
            assert!(matches!(
                fail_a,
                NetEvent::PairingFailed {
                    reason: PairingFailure::TimedOut,
                    ..
                }
            ));
            assert!(matches!(
                fail_b,
                NetEvent::PairingFailed {
                    reason: PairingFailure::TimedOut,
                    ..
                }
            ));

            // Late confirmation arriving after timeout must be rejected as UnknownPairing.
            if !accept_one_early {
                assert!(matches!(
                    node_a.respond_pairing(id_a, true),
                    Err(NetError::UnknownPairing(_))
                ));
            }
            assert!(matches!(
                node_b.respond_pairing(id_b, true),
                Err(NetError::UnknownPairing(_))
            ));

            drain_and_assert_no_liveness_lost(&rx_a, "timeout-a");
            drain_and_assert_no_liveness_lost(&rx_b, "timeout-b");
            assert!(node_a.trusted_peers().is_empty());
            assert!(node_b.trusted_peers().is_empty());

            node_a.shutdown();
            node_b.shutdown();
            assert!(TrustStore::load(path_a).unwrap().peers().is_empty());
            assert!(TrustStore::load(path_b).unwrap().peers().is_empty());
        }
    }

    #[test]
    fn simultaneous_kk_initiation_converges_cleanly() {
        let dir = TempDir::new("simul-kk");
        let path_a = dir.0.join("a.ctmt");
        let path_b = dir.0.join("b.ctmt");

        let trust_a = TrustStore::load_or_create(path_a.clone(), "node-a").unwrap();
        let trust_b = TrustStore::load_or_create(path_b.clone(), "node-b").unwrap();
        let (mut node_a, rx_a) = NetNode::bind(fast_config("node-a"), trust_a).unwrap();
        let (mut node_b, rx_b) = NetNode::bind(fast_config("node-b"), trust_b).unwrap();

        let b_addr = node_b.local_addr();
        pair_two_nodes(&node_a, &rx_a, &node_b, &rx_b, b_addr);

        let fp_a = node_a.local_fingerprint();
        let fp_b = node_b.local_fingerprint();
        node_a.shutdown();
        node_b.shutdown();

        let (mut node_a2, rx_a2) =
            NetNode::bind(fast_config("node-a"), TrustStore::load(path_a).unwrap()).unwrap();
        let (mut node_b2, rx_b2) =
            NetNode::bind(fast_config("node-b"), TrustStore::load(path_b).unwrap()).unwrap();

        let addr_a2 = node_a2.local_addr();
        let addr_b2 = node_b2.local_addr();
        node_a2.connect_peer(&fp_b, addr_b2).unwrap();
        node_b2.connect_peer(&fp_a, addr_a2).unwrap();

        wait_for_event(
            &rx_a2,
            Duration::from_secs(2),
            |e| matches!(e, NetEvent::PeerConnected { peer, .. } if *peer == fp_b),
        );
        wait_for_event(
            &rx_b2,
            Duration::from_secs(2),
            |e| matches!(e, NetEvent::PeerConnected { peer, .. } if *peer == fp_a),
        );

        let mut scratch = SendScratch::new();
        node_a2
            .send_input(&fp_b, Event::PointerMotion { dx: 9, dy: -3 }, &mut scratch)
            .unwrap();
        node_b2
            .send_input(&fp_a, Event::PointerMotion { dx: -4, dy: 7 }, &mut scratch)
            .unwrap();

        wait_for_event(&rx_b2, Duration::from_secs(2), |e| {
            matches!(
                e,
                NetEvent::InputReceived {
                    event: Event::PointerMotion { dx: 9, dy: -3 },
                    ..
                }
            )
        });
        wait_for_event(&rx_a2, Duration::from_secs(2), |e| {
            matches!(
                e,
                NetEvent::InputReceived {
                    event: Event::PointerMotion { dx: -4, dy: 7 },
                    ..
                }
            )
        });

        node_a2.shutdown();
        node_b2.shutdown();
    }

    #[test]
    fn group_state_sync_retransmits_under_packet_loss_and_acks() {
        use omniput_proto::net_wire::net::{NetGroupInfo, NetSyncStamp};

        let dir = TempDir::new("sync-loss");
        let trust_a = TrustStore::load_or_create(dir.0.join("a.ctmt"), "node-a").unwrap();
        let trust_b = TrustStore::load_or_create(dir.0.join("b.ctmt"), "node-b").unwrap();

        let (mut node_a, rx_a) = NetNode::bind(fast_config("node-a"), trust_a).unwrap();
        let (mut node_b, rx_b) = NetNode::bind(fast_config("node-b"), trust_b).unwrap();

        let relay_a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let relay_b = UdpSocket::bind("127.0.0.1:0").unwrap();
        let relay_a_addr = relay_a.local_addr().unwrap();
        let b_addr = node_b.local_addr();
        let stop = Arc::new(AtomicBool::new(false));
        let drop_first_ctrl = Arc::new(AtomicBool::new(false));
        let a_slot = Arc::new(Mutex::new(None::<SocketAddr>));

        let tx_to_b = relay_b.try_clone().unwrap();
        let tx_to_a = relay_a.try_clone().unwrap();
        let t_ab = {
            let stop = Arc::clone(&stop);
            let drop_first = Arc::clone(&drop_first_ctrl);
            let a_slot = Arc::clone(&a_slot);
            thread::spawn(move || {
                relay_a
                    .set_read_timeout(Some(Duration::from_millis(10)))
                    .unwrap();
                let mut buf = [0u8; 4096];
                while !stop.load(Ordering::Acquire) {
                    if let Ok((n, src)) = relay_a.recv_from(&mut buf) {
                        *a_slot.lock().unwrap() = Some(src);
                        let pkt = &buf[..n];
                        if matches!(
                            parse_datagram(pkt),
                            Ok(DecodedDatagram::Transport(hdr)) if hdr.kind == PacketKind::Control
                        ) && drop_first.swap(false, Ordering::AcqRel)
                        {
                            continue;
                        }
                        let _ = tx_to_b.send_to(pkt, b_addr);
                    }
                }
            })
        };
        let t_ba = {
            let stop = Arc::clone(&stop);
            let a_slot = Arc::clone(&a_slot);
            thread::spawn(move || {
                relay_b
                    .set_read_timeout(Some(Duration::from_millis(10)))
                    .unwrap();
                let mut buf = [0u8; 4096];
                while !stop.load(Ordering::Acquire) {
                    if let Ok((n, _)) = relay_b.recv_from(&mut buf)
                        && let Some(a_addr) = *a_slot.lock().unwrap()
                    {
                        let _ = tx_to_a.send_to(&buf[..n], a_addr);
                    }
                }
            })
        };

        pair_two_nodes(&node_a, &rx_a, &node_b, &rx_b, relay_a_addr);
        let fp_b = node_b.local_fingerprint();

        drop_first_ctrl.store(true, Ordering::Release);
        node_a
            .send_group_sync(
                &fp_b,
                GroupStateSync {
                    sync_seq: 0,
                    group: Some(NetGroupInfo {
                        id: "grp-test".to_string(),
                        name: "default".to_string(),
                    }),
                    lamport: 7,
                    members: Vec::new(),
                    layout_entries: vec![omniput_proto::net_wire::net::NetLayoutEntry {
                        first: "node-a".to_string(),
                        axis: omniput_proto::net_wire::net::NetLayoutAxis::Horizontal as i32,
                        second: "node-b".to_string(),
                        active: true,
                        stamp: Some(NetSyncStamp {
                            seq: 7,
                            actor: node_a.local_fingerprint().to_hex(),
                        }),
                    }],
                },
            )
            .unwrap();

        let ev = wait_for_event(&rx_b, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::GroupStateSyncReceived { .. })
        });
        assert!(matches!(
            ev,
            NetEvent::GroupStateSyncReceived { sync, .. } if sync.lamport == 7 && sync.layout_entries.len() == 1
        ));

        // Give A time to receive StateSyncAck and clear pending_sync.
        thread::sleep(Duration::from_millis(80));
        assert!(
            node_a
                .inner
                .sessions
                .lock()
                .unwrap()
                .peers
                .get(&fp_b)
                .is_some_and(|slot| slot.pending_sync.is_none())
        );

        stop.store(true, Ordering::Release);
        let _ = t_ab.join();
        let _ = t_ba.join();
        node_a.shutdown();
        node_b.shutdown();
    }

    #[test]
    fn focus_control_and_edge_reached_retransmit_and_dedup_over_lossy_udp() {
        let dir = TempDir::new("focus-ctrl-retrans");
        let mut trust_a = TrustStore::load_or_create(dir.0.join("a.ctmt"), "node-a").unwrap();
        let mut trust_b = TrustStore::load_or_create(dir.0.join("b.ctmt"), "node-b").unwrap();
        trust_a.set_group(TrustMode::Pairwise, None);
        trust_b.set_group(TrustMode::Pairwise, None);

        let (mut node_a, rx_a) = NetNode::bind(fast_config("node-a"), trust_a).unwrap();
        let (mut node_b, rx_b) = NetNode::bind(fast_config("node-b"), trust_b).unwrap();

        let relay_a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let relay_b = UdpSocket::bind("127.0.0.1:0").unwrap();
        let relay_a_addr = relay_a.local_addr().unwrap();
        let b_addr = node_b.local_addr();
        let drop_first_ctrl = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let a_slot = Arc::new(Mutex::new(None::<SocketAddr>));
        let tx_to_b = relay_b.try_clone().unwrap();
        let tx_to_a = relay_a.try_clone().unwrap();

        let t_ab = {
            let drop_first = Arc::clone(&drop_first_ctrl);
            let stop = Arc::clone(&stop);
            let a_slot = Arc::clone(&a_slot);
            thread::spawn(move || {
                relay_a
                    .set_read_timeout(Some(Duration::from_millis(10)))
                    .unwrap();
                let mut buf = [0u8; 4096];
                while !stop.load(Ordering::Acquire) {
                    if let Ok((n, src)) = relay_a.recv_from(&mut buf) {
                        *a_slot.lock().unwrap() = Some(src);
                        let pkt = &buf[..n];
                        if matches!(
                            parse_datagram(pkt),
                            Ok(DecodedDatagram::Transport(hdr)) if hdr.kind == PacketKind::Control
                        ) && drop_first.swap(false, Ordering::AcqRel)
                        {
                            continue;
                        }
                        let _ = tx_to_b.send_to(pkt, b_addr);
                    }
                }
            })
        };
        let t_ba = {
            let stop = Arc::clone(&stop);
            let a_slot = Arc::clone(&a_slot);
            thread::spawn(move || {
                relay_b
                    .set_read_timeout(Some(Duration::from_millis(10)))
                    .unwrap();
                let mut buf = [0u8; 4096];
                while !stop.load(Ordering::Acquire) {
                    if let Ok((n, _)) = relay_b.recv_from(&mut buf)
                        && let Some(a_addr) = *a_slot.lock().unwrap()
                    {
                        let _ = tx_to_a.send_to(&buf[..n], a_addr);
                    }
                }
            })
        };

        pair_two_nodes(&node_a, &rx_a, &node_b, &rx_b, relay_a_addr);
        let fp_a = node_a.local_fingerprint();
        let fp_b = node_b.local_fingerprint();

        drop_first_ctrl.store(true, Ordering::Release);
        node_a
            .send_focus_enter(&fp_b, Some(NetEdge::Right), 0.42)
            .unwrap();
        let ev = wait_for_event(&rx_b, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::FocusEnterReceived { .. })
        });
        assert!(matches!(
            ev,
            NetEvent::FocusEnterReceived {
                peer,
                exit_edge: Some(NetEdge::Right),
                position,
                ..
            } if peer == fp_a && (position - 0.42).abs() < 1e-9
        ));

        node_b
            .send_edge_reached(&fp_a, NetEdge::Left, 0.75)
            .unwrap();
        let ev = wait_for_event(&rx_a, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::EdgeReachedReceived { .. })
        });
        assert!(matches!(
            ev,
            NetEvent::EdgeReachedReceived {
                peer,
                edge: NetEdge::Left,
                position,
            } if peer == fp_b && (position - 0.75).abs() < 1e-9
        ));

        node_a.send_focus_leave(&fp_b).unwrap();
        let ev = wait_for_event(&rx_b, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::FocusLeaveReceived { .. })
        });
        assert!(matches!(ev, NetEvent::FocusLeaveReceived { peer, .. } if peer == fp_a));

        drop_first_ctrl.store(true, Ordering::Release);
        node_b
            .send_focus_return(&fp_a, FocusReturnReason::HigherIntegrityForeground)
            .unwrap();
        let ev = wait_for_event(&rx_a, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::FocusReturnReceived { .. })
        });
        assert!(matches!(
            ev,
            NetEvent::FocusReturnReceived {
                peer,
                reason: FocusReturnReason::HigherIntegrityForeground,
            } if peer == fp_b
        ));

        thread::sleep(Duration::from_millis(60));
        assert!(
            node_a
                .inner
                .sessions
                .lock()
                .unwrap()
                .peers
                .get(&fp_b)
                .is_some_and(|slot| slot.pending_focus.is_none())
        );
        assert!(
            node_b
                .inner
                .sessions
                .lock()
                .unwrap()
                .peers
                .get(&fp_a)
                .is_some_and(|slot| slot.pending_focus_return.is_none())
        );

        stop.store(true, Ordering::Release);
        let _ = t_ab.join();
        let _ = t_ba.join();
        node_a.shutdown();
        node_b.shutdown();
    }

    #[test]
    fn pairing_refuses_online_duplicate_and_replaces_offline_duplicate() {
        let dir = TempDir::new("pair-dup-name");
        let path_a = dir.0.join("a.ctmt");
        let path_old = dir.0.join("old_win.ctmt");
        let path_new = dir.0.join("new_win.ctmt");

        let (mut node_a, rx_a) = NetNode::bind(
            fast_config("laptop"),
            TrustStore::load_or_create(path_a.clone(), "laptop").unwrap(),
        )
        .unwrap();
        let (mut node_old, rx_old) = NetNode::bind(
            fast_config("windows"),
            TrustStore::load_or_create(path_old.clone(), "windows").unwrap(),
        )
        .unwrap();
        let (mut node_new, rx_new) = NetNode::bind(
            fast_config("windows"),
            TrustStore::load_or_create(path_new.clone(), "windows").unwrap(),
        )
        .unwrap();

        // Pair laptop <-> windows(old) so windows(old) is ONLINE.
        let old_addr = node_old.local_addr();
        pair_two_nodes(&node_a, &rx_a, &node_old, &rx_old, old_addr);
        let old_fp = node_old.local_fingerprint();

        // Attempt pairing laptop <-> windows(new) while windows(old) is ONLINE -> refused on both sides!
        node_a.open_default_pairing_window();
        let _id = node_new.start_pairing(node_a.local_addr()).unwrap();
        let fail_a = wait_for_event(&rx_a, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PairingFailed { .. })
        });
        let fail_new = wait_for_event(&rx_new, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PairingFailed { .. })
        });
        assert!(matches!(
            fail_a,
            NetEvent::PairingFailed {
                reason: PairingFailure::DuplicateOnlineName(_),
                ..
            }
        ));
        assert!(matches!(
            fail_new,
            NetEvent::PairingFailed {
                reason: PairingFailure::DuplicateOnlineName(_),
                ..
            }
        ));

        // Shut down windows(old) so it becomes OFFLINE.
        node_old.shutdown();
        wait_for_event(
            &rx_a,
            Duration::from_secs(2),
            |e| matches!(e, NetEvent::PeerDisconnected { peer, .. } if *peer == old_fp),
        );

        // Pair laptop <-> windows(new) now -> both sides get `replaces` warning and replace old_fp.
        node_a.open_default_pairing_window();
        let id_new = node_new.start_pairing(node_a.local_addr()).unwrap();
        let (id_a, replaces_a) = match wait_for_event(&rx_a, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PairingRequested { .. })
        }) {
            NetEvent::PairingRequested { id, replaces, .. } => (id, replaces),
            _ => unreachable!(),
        };
        let replaces_new = match wait_for_event(&rx_new, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PairingRequested { .. })
        }) {
            NetEvent::PairingRequested { replaces, .. } => replaces,
            _ => unreachable!(),
        };
        assert_eq!(replaces_a.len(), 1);
        assert_eq!(replaces_a[0].fingerprint, old_fp);
        assert!(!replaces_a[0].online);
        assert_eq!(replaces_new, replaces_a);

        node_a.respond_pairing(id_a, true).unwrap();
        node_new.respond_pairing(id_new, true).unwrap();

        let replaced_on_a = match wait_for_event(&rx_a, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PairingSucceeded { .. })
        }) {
            NetEvent::PairingSucceeded { replaced_peers, .. } => replaced_peers,
            _ => unreachable!(),
        };
        assert_eq!(replaced_on_a.len(), 1);
        assert_eq!(replaced_on_a[0].fingerprint, old_fp);

        wait_for_event(&rx_new, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PairingSucceeded { .. })
        });

        // TrustStore on laptop now contains ONLY windows(new), not windows(old).
        let peers_a = node_a.trusted_peers();
        assert_eq!(peers_a.len(), 1);
        assert_eq!(peers_a[0].fingerprint, node_new.local_fingerprint());

        node_a.shutdown();
        node_new.shutdown();
    }

    #[test]
    fn liveness_loss_tears_down_session_stops_retransmit_and_reconnects_after_old_budget() {
        use std::net::UdpSocket;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let dir = TempDir::new("liveness-teardown");
        let trust_a = TrustStore::load_or_create(dir.0.join("a.ctmt"), "node-a").unwrap();
        let trust_b = TrustStore::load_or_create(dir.0.join("b.ctmt"), "node-b").unwrap();

        let clock_a = Arc::new(ManualClock::new());
        let clock_b = Arc::new(ManualClock::new());

        let mut cfg_a = fast_config("node-a");
        cfg_a.timing.liveness_timeout = Duration::from_millis(250);
        cfg_a.timing.keepalive_interval = Duration::from_millis(80);
        cfg_a.timing.reliable_retransmit_interval = Duration::from_millis(40);

        let mut cfg_b = fast_config("node-b");
        cfg_b.timing.liveness_timeout = Duration::from_secs(60);

        let (mut node_a, rx_a) = NetNode::bind_with_clock(cfg_a, trust_a, clock_a.clone()).unwrap();
        let (mut node_b, rx_b) = NetNode::bind_with_clock(cfg_b, trust_b, clock_b).unwrap();

        // UDP proxy between node_a and node_b so we can blackhole traffic and count packets.
        let proxy_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        proxy_sock
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let proxy_addr = proxy_sock.local_addr().unwrap();
        let addr_a = node_a.local_addr();
        let addr_b = node_b.local_addr();

        let drop_all = Arc::new(AtomicBool::new(false));
        let stop_proxy = Arc::new(AtomicBool::new(false));
        let a_to_b_packets = Arc::new(AtomicUsize::new(0));

        let drop_c = Arc::clone(&drop_all);
        let stop_c = Arc::clone(&stop_proxy);
        let count_c = Arc::clone(&a_to_b_packets);
        let proxy_handle = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while !stop_c.load(Ordering::Acquire) {
                match proxy_sock.recv_from(&mut buf) {
                    Ok((n, src)) => {
                        if src == addr_a {
                            count_c.fetch_add(1, Ordering::AcqRel);
                        }
                        if drop_c.load(Ordering::Acquire) {
                            continue;
                        }
                        let dst = if src == addr_a { addr_b } else { addr_a };
                        let _ = proxy_sock.send_to(&buf[..n], dst);
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(_) => break,
                }
            }
        });

        pair_two_nodes(&node_a, &rx_a, &node_b, &rx_b, proxy_addr);
        let fp_b = node_b.local_fingerprint();
        while rx_a.try_recv().is_ok() {}
        while rx_b.try_recv().is_ok() {}

        // Blackhole traffic and send a reliable message so node_a starts retransmitting.
        drop_all.store(true, Ordering::Release);
        node_a
            .send_focus_enter(&fp_b, Some(NetEdge::Right), 0.5)
            .unwrap();

        clock_a.advance(Duration::from_millis(60));
        node_a.wake_timer();
        std::thread::sleep(Duration::from_millis(20));
        let pkts_before_timeout = a_to_b_packets.load(Ordering::Acquire);
        assert!(pkts_before_timeout > 0);

        // Advance ManualClock past liveness_timeout -> PeerLivenessLost tears down session.
        clock_a.advance(Duration::from_millis(300));
        node_a.wake_timer();
        wait_for_event(
            &rx_a,
            Duration::from_secs(2),
            |e| matches!(e, NetEvent::PeerLivenessLost { peer } if *peer == fp_b),
        );

        assert!(!node_a.is_peer_connected(&fp_b));
        assert_eq!(node_a.peer_addr(&fp_b), Some(proxy_addr));
        assert!(node_a.send_focus_enter(&fp_b, None, 0.5).is_err());

        // Reliable retransmission must have stopped completely after session teardown.
        std::thread::sleep(Duration::from_millis(30));
        let count_at_teardown = a_to_b_packets.load(Ordering::Acquire);
        for _ in 0..5 {
            clock_a.advance(Duration::from_millis(100));
            node_a.wake_timer();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            a_to_b_packets.load(Ordering::Acquire),
            count_at_teardown,
            "retransmissions continued after PeerLivenessLost"
        );

        // Restore connectivity well past the old 3.8s reconnect cutoff and initiate KK.
        clock_a.advance(Duration::from_secs(10));
        drop_all.store(false, Ordering::Release);
        node_a.connect_peer(&fp_b, proxy_addr).unwrap();
        wait_for_event(
            &rx_a,
            Duration::from_secs(2),
            |e| matches!(e, NetEvent::PeerConnected { peer, .. } if *peer == fp_b),
        );
        assert!(node_a.is_peer_connected(&fp_b));

        stop_proxy.store(true, Ordering::Release);
        let _ = proxy_handle.join();
        node_a.shutdown();
        node_b.shutdown();
    }

    #[test]
    fn manual_clock_suspend_jump_tears_down_session_and_emits_system_resumed() {
        let dir = TempDir::new("clock-resume");
        let trust_a = TrustStore::load_or_create(dir.0.join("a.ctmt"), "node-a").unwrap();
        let trust_b = TrustStore::load_or_create(dir.0.join("b.ctmt"), "node-b").unwrap();

        let clock_a = Arc::new(ManualClock::new());
        let clock_b = Arc::new(ManualClock::new());

        let (mut node_a, rx_a) =
            NetNode::bind_with_clock(fast_config("node-a"), trust_a, clock_a.clone()).unwrap();
        let (mut node_b, rx_b) =
            NetNode::bind_with_clock(fast_config("node-b"), trust_b, clock_b).unwrap();

        let addr_b = node_b.local_addr();
        pair_two_nodes(&node_a, &rx_a, &node_b, &rx_b, addr_b);
        let fp_b = node_b.local_fingerprint();
        let fp_a = node_a.local_fingerprint();
        assert!(node_a.is_peer_connected(&fp_b));
        while rx_a.try_recv().is_ok() {}
        while rx_b.try_recv().is_ok() {}

        clock_a.advance_suspend(Duration::from_secs(5));
        node_a.wake_timer();

        wait_for_event(&rx_a, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::SystemResumed)
        });

        assert!(!node_a.is_peer_connected(&fp_b));
        assert_eq!(node_a.peer_addr(&fp_b), Some(addr_b));

        // Immediate reconnect after SystemResumed must still deliver Disconnect(Shutdown) first.
        node_a.connect_peer(&fp_b, addr_b).unwrap();
        wait_for_event(&rx_b, Duration::from_secs(2), |e| {
            matches!(
                e,
                NetEvent::PeerDisconnected {
                    peer,
                    kind: DisconnectKind::Shutdown,
                    ..
                } if *peer == fp_a
            )
        });
        wait_for_event(
            &rx_a,
            Duration::from_secs(2),
            |e| matches!(e, NetEvent::PeerConnected { peer, .. } if *peer == fp_b),
        );

        node_a.shutdown();
        node_b.shutdown();
    }

    #[test]
    fn udp_error_classification_table() {
        use std::io::{Error, ErrorKind};

        let intr = Error::from(ErrorKind::Interrupted);
        assert_eq!(
            classify_udp_recv_error(&intr),
            UdpErrorClass::RetryImmediate
        );
        assert_eq!(
            classify_udp_send_error(&intr),
            UdpErrorClass::RetryImmediate
        );

        for kind in [ErrorKind::WouldBlock, ErrorKind::TimedOut] {
            let err = Error::from(kind);
            assert_eq!(
                classify_udp_recv_error(&err),
                UdpErrorClass::TransientSilent,
                "recv {kind:?}"
            );
            assert_eq!(
                classify_udp_send_error(&err),
                UdpErrorClass::TransientSilent,
                "send {kind:?}"
            );
        }

        for kind in [
            ErrorKind::ConnectionReset,
            ErrorKind::ConnectionAborted,
            ErrorKind::ConnectionRefused,
            ErrorKind::NetworkUnreachable,
            ErrorKind::HostUnreachable,
            ErrorKind::NetworkDown,
            ErrorKind::AddrNotAvailable,
            ErrorKind::OutOfMemory,
        ] {
            let err = Error::from(kind);
            assert_eq!(
                classify_udp_recv_error(&err),
                UdpErrorClass::TransientNetwork,
                "recv {kind:?}"
            );
            assert_eq!(
                classify_udp_send_error(&err),
                UdpErrorClass::TransientNetwork,
                "send {kind:?}"
            );
        }

        // PermissionDenied is transient on send (firewall/policy drop) but fatal on recv.
        let perm = Error::from(ErrorKind::PermissionDenied);
        assert_eq!(classify_udp_recv_error(&perm), UdpErrorClass::Fatal);
        assert_eq!(
            classify_udp_send_error(&perm),
            UdpErrorClass::TransientNetwork
        );

        for kind in [ErrorKind::BrokenPipe, ErrorKind::InvalidInput] {
            let err = Error::from(kind);
            assert_eq!(
                classify_udp_recv_error(&err),
                UdpErrorClass::Fatal,
                "recv {kind:?}"
            );
            assert_eq!(
                classify_udp_send_error(&err),
                UdpErrorClass::Fatal,
                "send {kind:?}"
            );
        }

        for code in [
            100,   // ENETDOWN
            101,   // ENETUNREACH
            104,   // ECONNRESET
            113,   // EHOSTUNREACH
            10050, // WSAENETDOWN
            10051, // WSAENETUNREACH
            10054, // WSAECONNRESET
            10065, // WSAEHOSTUNREACH
        ] {
            let err = Error::from_raw_os_error(code);
            assert_eq!(
                classify_udp_recv_error(&err),
                UdpErrorClass::TransientNetwork,
                "recv raw {code}"
            );
            assert_eq!(
                classify_udp_send_error(&err),
                UdpErrorClass::TransientNetwork,
                "send raw {code}"
            );
        }

        #[cfg(unix)]
        {
            // EBADF must remain fatal on both recv and send.
            let ebadf = Error::from_raw_os_error(9);
            assert_eq!(classify_udp_recv_error(&ebadf), UdpErrorClass::Fatal);
            assert_eq!(classify_udp_send_error(&ebadf), UdpErrorClass::Fatal);
        }
    }

    #[test]
    fn connect_peer_candidates_reaches_peer_when_first_candidate_is_dead() {
        let dir = TempDir::new("cand-probe");
        let path_a = dir.0.join("a.ctmt");
        let path_b = dir.0.join("b.ctmt");
        let trust_a = TrustStore::load_or_create(path_a.clone(), "node-a").unwrap();
        let trust_b = TrustStore::load_or_create(path_b, "node-b").unwrap();

        let (mut node_a, rx_a) = NetNode::bind(fast_config("node-a"), trust_a).unwrap();
        let (mut node_b, rx_b) = NetNode::bind(fast_config("node-b"), trust_b).unwrap();
        let addr_b = node_b.local_addr();
        pair_two_nodes(&node_a, &rx_a, &node_b, &rx_b, addr_b);
        let fp_b = node_b.local_fingerprint();

        node_a.shutdown();
        while rx_b.try_recv().is_ok() {}
        while rx_a.try_recv().is_ok() {}

        // Reserve an unreachable local UDP port by binding then closing immediately.
        let dead_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let dead_addr = dead_sock.local_addr().unwrap();
        drop(dead_sock);

        let trust_a2 = TrustStore::load_or_create(path_a, "node-a").unwrap();
        let (mut node_a2, rx_a2) = NetNode::bind(fast_config("node-a"), trust_a2).unwrap();
        node_a2
            .connect_peer_candidates(&fp_b, &[dead_addr, addr_b])
            .unwrap();

        let ev = wait_for_event(
            &rx_a2,
            Duration::from_secs(2),
            |e| matches!(e, NetEvent::PeerConnected { peer, .. } if *peer == fp_b),
        );
        assert!(matches!(ev, NetEvent::PeerConnected { addr, .. } if addr == addr_b));
        assert!(node_a2.is_peer_connected(&fp_b));

        // Verify probing dead_addr did not spuriously emit PeerDisconnected after conn succeeded.
        thread::sleep(Duration::from_millis(80));
        while let Ok(ev) = rx_a2.try_recv() {
            assert!(
                !matches!(ev, NetEvent::PeerDisconnected { .. }),
                "unexpected PeerDisconnected after sibling candidate succeeded: {ev:?}"
            );
        }

        node_a2.shutdown();
        node_b.shutdown();
    }

    #[test]
    fn working_address_persisted_on_handshake_and_roam_with_rate_limiting() {
        let dir = TempDir::new("working-addr-rate");
        let path_a = dir.0.join("a.ctmt");
        let path_b = dir.0.join("b.ctmt");
        let trust_a = TrustStore::load_or_create(path_a.clone(), "node-a").unwrap();
        let trust_b = TrustStore::load_or_create(path_b, "node-b").unwrap();

        let clock_a = Arc::new(ManualClock::new());
        let clock_b = Arc::new(ManualClock::new());

        let (mut node_a, rx_a) =
            NetNode::bind_with_clock(fast_config("node-a"), trust_a, clock_a.clone()).unwrap();
        let (mut node_b, rx_b) =
            NetNode::bind_with_clock(fast_config("node-b"), trust_b, clock_b).unwrap();

        let addr_b = node_b.local_addr();
        pair_two_nodes(&node_a, &rx_a, &node_b, &rx_b, addr_b);
        let fp_a = node_a.local_fingerprint();
        let fp_b = node_b.local_fingerprint();

        node_a.shutdown();
        while rx_a.try_recv().is_ok() {}
        while rx_b.try_recv().is_ok() {}

        let trust_a2 = TrustStore::load_or_create(path_a.clone(), "node-a").unwrap();
        let (mut node_a2, rx_a2) =
            NetNode::bind_with_clock(fast_config("node-a"), trust_a2, clock_a.clone()).unwrap();
        let addr_a2 = node_a2.local_addr();

        let r1b = UdpSocket::bind("127.0.0.1:0").unwrap();
        let r1b_addr = r1b.local_addr().unwrap();
        let r2b = UdpSocket::bind("127.0.0.1:0").unwrap();
        let r2b_addr = r2b.local_addr().unwrap();
        r1b.set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        r2b.set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let stop2 = Arc::new(AtomicBool::new(false));
        let stop2_c = Arc::clone(&stop2);
        let fwd2 = thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while !stop2_c.load(Ordering::Acquire) {
                if let Ok((n, src)) = r1b.recv_from(&mut buf) {
                    let dst = if src == addr_a2 { addr_b } else { addr_a2 };
                    let _ = r1b.send_to(&buf[..n], dst);
                }
                if let Ok((n, src)) = r2b.recv_from(&mut buf) {
                    let dst = if src == addr_a2 { addr_b } else { addr_a2 };
                    let _ = r2b.send_to(&buf[..n], dst);
                }
            }
        });

        // Handshake via r1b -> initial flush should persist r1b_addr immediately.
        node_a2.connect_peer(&fp_b, r1b_addr).unwrap();
        wait_for_event(
            &rx_a2,
            Duration::from_secs(2),
            |e| matches!(e, NetEvent::PeerConnected { peer, .. } if *peer == fp_b),
        );
        wait_for_event(
            &rx_b,
            Duration::from_secs(2),
            |e| matches!(e, NetEvent::PeerConnected { peer, .. } if *peer == fp_a),
        );
        let disk_deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let loaded = TrustStore::load_or_create(path_a.clone(), "node-a").unwrap();
            if loaded.get_peer(&fp_b).and_then(|p| p.last_addr) == Some(r1b_addr) {
                break;
            }
            assert!(
                Instant::now() < disk_deadline,
                "handshake working addr not persisted"
            );
            thread::sleep(Duration::from_millis(10));
        }

        // Reconnect from B via r2b within DEFAULT_TRUST_PERSIST_INTERVAL: updated in memory,
        // rate-limited on disk until clock advances.
        node_b.connect_peer(&fp_a, r2b_addr).unwrap();
        wait_for_event(
            &rx_a2,
            Duration::from_secs(2),
            |e| matches!(e, NetEvent::PeerConnected { peer, addr } if *peer == fp_b && *addr == r2b_addr),
        );
        thread::sleep(Duration::from_millis(80));
        let disk_before = TrustStore::load_or_create(path_a.clone(), "node-a").unwrap();
        assert_eq!(
            disk_before.get_peer(&fp_b).and_then(|p| p.last_addr),
            Some(r1b_addr),
            "trust persistence should be rate-limited within DEFAULT_TRUST_PERSIST_INTERVAL"
        );

        // Advance clock past DEFAULT_TRUST_PERSIST_INTERVAL and wake timer -> disk updated.
        clock_a.advance(DEFAULT_TRUST_PERSIST_INTERVAL + Duration::from_millis(10));
        node_a2.wake_timer();
        let disk_deadline2 = Instant::now() + Duration::from_secs(1);
        loop {
            let loaded = TrustStore::load_or_create(path_a.clone(), "node-a").unwrap();
            if loaded.get_peer(&fp_b).and_then(|p| p.last_addr) == Some(r2b_addr) {
                break;
            }
            assert!(
                Instant::now() < disk_deadline2,
                "rate-limited trust update never flushed"
            );
            thread::sleep(Duration::from_millis(10));
        }

        stop2.store(true, Ordering::Release);
        let _ = fwd2.join();
        node_a2.shutdown();
        node_b.shutdown();
    }

    struct DualPathRelay {
        a_addrs: [SocketAddr; 2],
        b_addrs: [SocketAddr; 2],
        stop: Arc<AtomicBool>,
        handles: Vec<JoinHandle<()>>,
    }

    impl DualPathRelay {
        fn start(addr_a: SocketAddr, addr_b: SocketAddr, path2_delay: Duration) -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let mut a_addrs = Vec::with_capacity(2);
            let mut b_addrs = Vec::with_capacity(2);
            let mut handles = Vec::with_capacity(4);

            for path_idx in 0..2 {
                let ep_a = UdpSocket::bind("127.0.0.1:0").unwrap();
                let ep_b = UdpSocket::bind("127.0.0.1:0").unwrap();
                ep_a.set_read_timeout(Some(Duration::from_millis(10)))
                    .unwrap();
                ep_b.set_read_timeout(Some(Duration::from_millis(10)))
                    .unwrap();
                a_addrs.push(ep_a.local_addr().unwrap());
                b_addrs.push(ep_b.local_addr().unwrap());

                let delay = if path_idx == 1 {
                    path2_delay
                } else {
                    Duration::ZERO
                };

                let tx_from_a_side = ep_a.try_clone().unwrap();
                let tx_from_b_side = ep_b.try_clone().unwrap();
                let stop_ab = Arc::clone(&stop);
                handles.push(thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    while !stop_ab.load(Ordering::Acquire) {
                        if let Ok((n, src)) = ep_b.recv_from(&mut buf)
                            && src == addr_a
                        {
                            if !delay.is_zero() {
                                thread::sleep(delay);
                            }
                            let _ = tx_from_a_side.send_to(&buf[..n], addr_b);
                        }
                    }
                }));

                let stop_ba = Arc::clone(&stop);
                handles.push(thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    while !stop_ba.load(Ordering::Acquire) {
                        if let Ok((n, src)) = ep_a.recv_from(&mut buf)
                            && src == addr_b
                        {
                            if !delay.is_zero() {
                                thread::sleep(delay);
                            }
                            let _ = tx_from_b_side.send_to(&buf[..n], addr_a);
                        }
                    }
                }));
            }

            Self {
                a_addrs: [a_addrs[0], a_addrs[1]],
                b_addrs: [b_addrs[0], b_addrs[1]],
                stop,
                handles,
            }
        }

        fn stop(mut self) {
            self.stop.store(true, Ordering::Release);
            for h in self.handles.drain(..) {
                let _ = h.join();
            }
        }
    }

    #[test]
    fn dual_address_simultaneous_kk_reconnect_does_not_flap_when_idle() {
        let dir = TempDir::new("dual-addr-flap");
        let path_a = dir.0.join("a.ctmt");
        let path_b = dir.0.join("b.ctmt");

        let trust_a = TrustStore::load_or_create(path_a.clone(), "node-a").unwrap();
        let trust_b = TrustStore::load_or_create(path_b.clone(), "node-b").unwrap();
        let (mut node_a, rx_a) = NetNode::bind(fast_config("node-a"), trust_a).unwrap();
        let (mut node_b, rx_b) = NetNode::bind(fast_config("node-b"), trust_b).unwrap();

        let b_addr = node_b.local_addr();
        pair_two_nodes(&node_a, &rx_a, &node_b, &rx_b, b_addr);

        let fp_a = node_a.local_fingerprint();
        let fp_b = node_b.local_fingerprint();
        node_a.shutdown();
        node_b.shutdown();

        let clock_a = Arc::new(ManualClock::new());
        let clock_b = Arc::new(ManualClock::new());
        let (mut node_a2, rx_a2) = NetNode::bind_with_clock(
            fast_config("node-a"),
            TrustStore::load(path_a).unwrap(),
            clock_a.clone(),
        )
        .unwrap();
        let (mut node_b2, rx_b2) = NetNode::bind_with_clock(
            fast_config("node-b"),
            TrustStore::load(path_b).unwrap(),
            clock_b.clone(),
        )
        .unwrap();

        let relay = DualPathRelay::start(
            node_a2.local_addr(),
            node_b2.local_addr(),
            Duration::from_millis(8),
        );

        node_a2
            .connect_peer_candidates(&fp_b, &relay.b_addrs)
            .unwrap();
        node_b2
            .connect_peer_candidates(&fp_a, &relay.a_addrs)
            .unwrap();

        wait_for_event(
            &rx_a2,
            Duration::from_secs(2),
            |e| matches!(e, NetEvent::PeerConnected { peer, .. } if *peer == fp_b),
        );
        wait_for_event(
            &rx_b2,
            Duration::from_secs(2),
            |e| matches!(e, NetEvent::PeerConnected { peer, .. } if *peer == fp_a),
        );

        // Stay completely idle across 10x liveness_timeout (3.5s at 50ms steps):
        // both sides must keep exchanging keepalive Ping/Pong without flapping.
        for step in 0..70 {
            clock_a.advance(Duration::from_millis(50));
            clock_b.advance(Duration::from_millis(50));
            node_a2.wake_timer();
            node_b2.wake_timer();
            thread::sleep(Duration::from_millis(12));

            while let Ok(ev) = rx_a2.try_recv() {
                assert!(
                    !matches!(
                        ev,
                        NetEvent::PeerLivenessLost { .. } | NetEvent::PeerDisconnected { .. }
                    ),
                    "node_a2 flapped at idle step {step}: {ev:?}"
                );
            }
            while let Ok(ev) = rx_b2.try_recv() {
                assert!(
                    !matches!(
                        ev,
                        NetEvent::PeerLivenessLost { .. } | NetEvent::PeerDisconnected { .. }
                    ),
                    "node_b2 flapped at idle step {step}: {ev:?}"
                );
            }
        }

        // Input must still flow in both directions after the long idle period.
        let mut scratch = SendScratch::new();
        node_a2
            .send_input(&fp_b, Event::PointerMotion { dx: 11, dy: -5 }, &mut scratch)
            .unwrap();
        wait_for_event(&rx_b2, Duration::from_secs(2), |e| {
            matches!(
                e,
                NetEvent::InputReceived {
                    event: Event::PointerMotion { dx: 11, dy: -5 },
                    ..
                }
            )
        });

        node_b2
            .send_input(&fp_a, Event::PointerMotion { dx: -3, dy: 9 }, &mut scratch)
            .unwrap();
        wait_for_event(&rx_a2, Duration::from_secs(2), |e| {
            matches!(
                e,
                NetEvent::InputReceived {
                    event: Event::PointerMotion { dx: -3, dy: 9 },
                    ..
                }
            )
        });

        assert_eq!(node_a2.unknown_session_drops(), 0);
        assert_eq!(node_b2.unknown_session_drops(), 0);

        relay.stop();
        node_a2.shutdown();
        node_b2.shutdown();
    }

    #[test]
    fn multi_candidate_probing_stops_other_candidates_upon_completion() {
        use std::sync::atomic::AtomicUsize;

        let dir = TempDir::new("stop-probes");
        let path_a = dir.0.join("a.ctmt");
        let path_b = dir.0.join("b.ctmt");

        let (mut node_a, rx_a) = NetNode::bind(
            fast_config("node-a"),
            TrustStore::load_or_create(path_a.clone(), "node-a").unwrap(),
        )
        .unwrap();
        let (mut node_b, rx_b) = NetNode::bind(
            fast_config("node-b"),
            TrustStore::load_or_create(path_b, "node-b").unwrap(),
        )
        .unwrap();
        let addr_b = node_b.local_addr();
        pair_two_nodes(&node_a, &rx_a, &node_b, &rx_b, addr_b);
        let fp_b = node_b.local_fingerprint();
        node_a.shutdown();
        while rx_b.try_recv().is_ok() {}

        let clock_a = Arc::new(ManualClock::new());
        let (mut node_a2, rx_a2) = NetNode::bind_with_clock(
            fast_config("node-a"),
            TrustStore::load(path_a).unwrap(),
            clock_a.clone(),
        )
        .unwrap();

        // Blackhole socket acting as a dead second candidate so we can count M1 probes sent to it.
        let sink = UdpSocket::bind("127.0.0.1:0").unwrap();
        sink.set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        let sink_addr = sink.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let sink_count = Arc::new(AtomicUsize::new(0));
        let stop_c = Arc::clone(&stop);
        let count_c = Arc::clone(&sink_count);
        let sink_thread = thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while !stop_c.load(Ordering::Acquire) {
                if sink.recv_from(&mut buf).is_ok() {
                    count_c.fetch_add(1, Ordering::AcqRel);
                }
            }
        });

        node_a2
            .connect_peer_candidates(&fp_b, &[sink_addr, addr_b])
            .unwrap();
        wait_for_event(
            &rx_a2,
            Duration::from_secs(2),
            |e| matches!(e, NetEvent::PeerConnected { peer, addr } if *peer == fp_b && *addr == addr_b),
        );
        wait_for_event(&rx_b, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::PeerConnected { .. })
        });

        thread::sleep(Duration::from_millis(30));
        let count_after_connect = sink_count.load(Ordering::Acquire);
        assert_eq!(count_after_connect, 1, "expected initial M1 to sink_addr");

        // Advance past several handshake_retransmit_interval ticks: no more probes may go to sink_addr.
        for _ in 0..5 {
            clock_a.advance(Duration::from_millis(30));
            node_a2.wake_timer();
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            sink_count.load(Ordering::Acquire),
            count_after_connect,
            "probing continued to dead candidate after handshake completed"
        );

        stop.store(true, Ordering::Release);
        let _ = sink_thread.join();
        node_a2.shutdown();
        node_b.shutdown();
    }

    #[test]
    fn simultaneous_kk_initiation_with_one_sided_dead_candidate_converges() {
        let dir = TempDir::new("simul-dead-cand");
        let path_a = dir.0.join("a.ctmt");
        let path_b = dir.0.join("b.ctmt");

        let (mut node_a, rx_a) = NetNode::bind(
            fast_config("node-a"),
            TrustStore::load_or_create(path_a.clone(), "node-a").unwrap(),
        )
        .unwrap();
        let (mut node_b, rx_b) = NetNode::bind(
            fast_config("node-b"),
            TrustStore::load_or_create(path_b.clone(), "node-b").unwrap(),
        )
        .unwrap();
        let b_addr = node_b.local_addr();
        pair_two_nodes(&node_a, &rx_a, &node_b, &rx_b, b_addr);
        let fp_a = node_a.local_fingerprint();
        let fp_b = node_b.local_fingerprint();
        node_a.shutdown();
        node_b.shutdown();

        let (mut node_a2, rx_a2) =
            NetNode::bind(fast_config("node-a"), TrustStore::load(path_a).unwrap()).unwrap();
        let (mut node_b2, rx_b2) =
            NetNode::bind(fast_config("node-b"), TrustStore::load(path_b).unwrap()).unwrap();

        let dead_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let dead_addr = dead_sock.local_addr().unwrap();
        drop(dead_sock);

        // Regardless of which fingerprint is smaller, one side has only a dead candidate
        // while the other initiates to its live address -> both must converge cleanly.
        let addr_a2 = node_a2.local_addr();
        node_a2
            .connect_peer_candidates(&fp_b, &[dead_addr])
            .unwrap();
        node_b2.connect_peer_candidates(&fp_a, &[addr_a2]).unwrap();

        wait_for_event(
            &rx_a2,
            Duration::from_secs(2),
            |e| matches!(e, NetEvent::PeerConnected { peer, .. } if *peer == fp_b),
        );
        wait_for_event(
            &rx_b2,
            Duration::from_secs(2),
            |e| matches!(e, NetEvent::PeerConnected { peer, .. } if *peer == fp_a),
        );

        let mut scratch = SendScratch::new();
        node_a2
            .send_input(&fp_b, Event::PointerMotion { dx: 4, dy: -2 }, &mut scratch)
            .unwrap();
        wait_for_event(&rx_b2, Duration::from_secs(2), |e| {
            matches!(
                e,
                NetEvent::InputReceived {
                    event: Event::PointerMotion { dx: 4, dy: -2 },
                    ..
                }
            )
        });

        node_a2.shutdown();
        node_b2.shutdown();
    }

    #[test]
    fn late_m1_and_late_m2_after_completion_do_not_disrupt_active_session() {
        let dir = TempDir::new("late-hs-pkts");
        let path_a = dir.0.join("a.ctmt");
        let path_b = dir.0.join("b.ctmt");

        let (mut node_a, rx_a) = NetNode::bind(
            fast_config("node-a"),
            TrustStore::load_or_create(path_a.clone(), "node-a").unwrap(),
        )
        .unwrap();
        let (mut node_b, rx_b) = NetNode::bind(
            fast_config("node-b"),
            TrustStore::load_or_create(path_b.clone(), "node-b").unwrap(),
        )
        .unwrap();
        let b_addr = node_b.local_addr();
        pair_two_nodes(&node_a, &rx_a, &node_b, &rx_b, b_addr);
        let fp_a = node_a.local_fingerprint();
        let fp_b = node_b.local_fingerprint();
        node_a.shutdown();
        node_b.shutdown();

        let clock_a = Arc::new(ManualClock::new());
        let clock_b = Arc::new(ManualClock::new());
        let (mut node_a2, rx_a2) = NetNode::bind_with_clock(
            fast_config("node-a"),
            TrustStore::load(path_a).unwrap(),
            clock_a.clone(),
        )
        .unwrap();
        let (mut node_b2, rx_b2) = NetNode::bind_with_clock(
            fast_config("node-b"),
            TrustStore::load(path_b).unwrap(),
            clock_b.clone(),
        )
        .unwrap();

        let addr_a2 = node_a2.local_addr();
        let addr_b2 = node_b2.local_addr();

        // Capture a real KK M1 (from A) and KK M2 (from B) on a proxy, then replay
        // them late after a fresh active session is already established.
        let proxy = UdpSocket::bind("127.0.0.1:0").unwrap();
        proxy
            .set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        let proxy_addr = proxy.local_addr().unwrap();
        let captured_m1: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
        let captured_m2: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let cap_m1 = Arc::clone(&captured_m1);
        let cap_m2 = Arc::clone(&captured_m2);
        let stop_c = Arc::clone(&stop);
        let proxy_thread = thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while !stop_c.load(Ordering::Acquire) {
                if let Ok((n, src)) = proxy.recv_from(&mut buf) {
                    let pkt = &buf[..n];
                    if let Ok(DecodedDatagram::Handshake(body)) = parse_datagram(pkt)
                        && let Ok(hs) = decode_handshake(body)
                        && hs.pattern == HandshakePattern::Kk as i32
                    {
                        if hs.step == 1 {
                            let mut guard = cap_m1.lock().unwrap();
                            if guard.is_none() {
                                *guard = Some(pkt.to_vec());
                            }
                        } else if hs.step == 2 {
                            let mut guard = cap_m2.lock().unwrap();
                            if guard.is_none() {
                                *guard = Some(pkt.to_vec());
                            }
                        }
                    }
                    let dst = if src == addr_a2 { addr_b2 } else { addr_a2 };
                    let _ = proxy.send_to(pkt, dst);
                }
            }
        });

        node_a2.connect_peer(&fp_b, proxy_addr).unwrap();
        wait_for_event(
            &rx_a2,
            Duration::from_secs(2),
            |e| matches!(e, NetEvent::PeerConnected { peer, .. } if *peer == fp_b),
        );
        wait_for_event(
            &rx_b2,
            Duration::from_secs(2),
            |e| matches!(e, NetEvent::PeerConnected { peer, .. } if *peer == fp_a),
        );

        let m1_bytes = captured_m1.lock().unwrap().clone().expect("captured M1");
        let m2_bytes = captured_m2.lock().unwrap().clone().expect("captured M2");

        // Craft a genuine, uncached late M1 from B's static key with a fresh
        // sender_session_id (as produced by simultaneous initiation arriving
        // late over a slower interface after S1 already completed).
        let stale_m1_from_b = {
            let params: snow::params::NoiseParams = NOISE_KK_PATTERN.parse().unwrap();
            let mut hs = snow::Builder::new(params)
                .local_private_key(&node_b2.inner.local_private_key)
                .unwrap()
                .remote_public_key(&node_a2.local_public_key())
                .unwrap()
                .prologue(NOISE_PROLOGUE)
                .unwrap()
                .build_initiator()
                .unwrap();
            let mut nbuf = [0u8; 256];
            let n = hs.write_message(&[], &mut nbuf).unwrap();
            let pkt = HandshakePacket {
                protocol_version: PROTOCOL_VERSION,
                pattern: HandshakePattern::Kk as i32,
                step: 1,
                sender_session_id: 0xDEAD_1234,
                target_session_id: 0,
                sender_static_key: node_b2.local_public_key().to_vec(),
                noise_payload: nbuf[..n].to_vec(),
            };
            let mut pbuf = Vec::new();
            encode_handshake_into(&pkt, &mut pbuf).unwrap();
            let mut wbuf = Vec::new();
            encode_unencrypted_frame_into(PacketKind::Handshake, &pbuf, &mut wbuf).unwrap();
            wbuf
        };

        // Inject the late M2 to A, the cached M1 to B, and the uncached stale
        // M1 to A (sent from B's address so any M2 reply goes back to B, where
        // B must drop it cleanly).
        let inject_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        inject_sock.send_to(&m2_bytes, addr_a2).unwrap();
        inject_sock.send_to(&m1_bytes, addr_b2).unwrap();
        node_b2.inner.send_bytes(&stale_m1_from_b, addr_a2);

        // Advance idle clock across 5x liveness_timeout; neither late packet may
        // replace/clear the active session or cause liveness loss.
        for _ in 0..40 {
            clock_a.advance(Duration::from_millis(50));
            clock_b.advance(Duration::from_millis(50));
            node_a2.wake_timer();
            node_b2.wake_timer();
            thread::sleep(Duration::from_millis(8));
            while let Ok(ev) = rx_a2.try_recv() {
                assert!(
                    !matches!(
                        ev,
                        NetEvent::PeerLivenessLost { .. } | NetEvent::PeerDisconnected { .. }
                    ),
                    "node_a2 disrupted by late M2: {ev:?}"
                );
            }
            while let Ok(ev) = rx_b2.try_recv() {
                assert!(
                    !matches!(
                        ev,
                        NetEvent::PeerLivenessLost { .. } | NetEvent::PeerDisconnected { .. }
                    ),
                    "node_b2 disrupted by late M1: {ev:?}"
                );
            }
        }

        assert!(node_a2.is_peer_connected(&fp_b));
        assert!(node_b2.is_peer_connected(&fp_a));
        let mut scratch = SendScratch::new();
        node_a2
            .send_input(&fp_b, Event::PointerMotion { dx: 7, dy: 3 }, &mut scratch)
            .unwrap();
        wait_for_event(&rx_b2, Duration::from_secs(2), |e| {
            matches!(
                e,
                NetEvent::InputReceived {
                    event: Event::PointerMotion { dx: 7, dy: 3 },
                    ..
                }
            )
        });

        stop.store(true, Ordering::Release);
        let _ = proxy_thread.join();
        node_a2.shutdown();
        node_b2.shutdown();
    }

    #[test]
    fn old_session_disconnect_does_not_clear_new_session() {
        let dir = TempDir::new("old-disc");
        let path_a = dir.0.join("a.ctmt");
        let path_b = dir.0.join("b.ctmt");

        let (mut node_a, rx_a) = NetNode::bind(
            fast_config("node-a"),
            TrustStore::load_or_create(path_a, "node-a").unwrap(),
        )
        .unwrap();
        let (mut node_b, rx_b) = NetNode::bind(
            fast_config("node-b"),
            TrustStore::load_or_create(path_b, "node-b").unwrap(),
        )
        .unwrap();

        let addr_a = node_a.local_addr();
        let addr_b = node_b.local_addr();

        // Proxy that can hold back Control packets from A->B so we can delay
        // S1's Disconnect(Shutdown) until after S2 is already established.
        let proxy = UdpSocket::bind("127.0.0.1:0").unwrap();
        proxy
            .set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        let proxy_addr = proxy.local_addr().unwrap();
        let hold_ab_control = Arc::new(AtomicBool::new(false));
        let held_ab_controls: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let hold_c = Arc::clone(&hold_ab_control);
        let held_c = Arc::clone(&held_ab_controls);
        let stop_c = Arc::clone(&stop);
        let proxy_tx = proxy.try_clone().unwrap();
        let proxy_thread = thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while !stop_c.load(Ordering::Acquire) {
                if let Ok((n, src)) = proxy.recv_from(&mut buf) {
                    let pkt = &buf[..n];
                    if src == addr_a
                        && hold_c.load(Ordering::Acquire)
                        && matches!(
                            parse_datagram(pkt),
                            Ok(DecodedDatagram::Transport(hdr)) if hdr.kind == PacketKind::Control
                        )
                    {
                        held_c.lock().unwrap().push(pkt.to_vec());
                        continue;
                    }
                    let dst = if src == addr_a { addr_b } else { addr_a };
                    let _ = proxy.send_to(pkt, dst);
                }
            }
        });

        pair_two_nodes(&node_a, &rx_a, &node_b, &rx_b, proxy_addr);
        let fp_a = node_a.local_fingerprint();
        let fp_b = node_b.local_fingerprint();
        while rx_a.try_recv().is_ok() {}
        while rx_b.try_recv().is_ok() {}

        // Hold S1's Disconnect(Shutdown) while A suspends and immediately opens S2.
        hold_ab_control.store(true, Ordering::Release);
        let torn = node_a.suspend_disconnect_all();
        assert_eq!(torn, vec![fp_b]);
        let held_deadline = Instant::now() + Duration::from_secs(1);
        while held_ab_controls.lock().unwrap().is_empty() {
            assert!(
                Instant::now() < held_deadline,
                "timed out waiting for proxy to capture Disconnect(Shutdown)"
            );
            thread::sleep(Duration::from_millis(5));
        }

        hold_ab_control.store(false, Ordering::Release);
        node_a.connect_peer(&fp_b, proxy_addr).unwrap();
        wait_for_event(
            &rx_a,
            Duration::from_secs(2),
            |e| matches!(e, NetEvent::PeerConnected { peer, .. } if *peer == fp_b),
        );
        wait_for_event(
            &rx_b,
            Duration::from_secs(2),
            |e| matches!(e, NetEvent::PeerConnected { peer, .. } if *peer == fp_a),
        );

        // Now deliver the delayed Disconnect(Shutdown) from S1 to B.
        let delayed = held_ab_controls.lock().unwrap().clone();
        for pkt in delayed {
            let _ = proxy_tx.send_to(&pkt, addr_b);
        }
        thread::sleep(Duration::from_millis(50));

        while let Ok(ev) = rx_b.try_recv() {
            assert!(
                !matches!(ev, NetEvent::PeerDisconnected { .. }),
                "old-session Disconnect tore down S2: {ev:?}"
            );
        }
        assert!(node_b.is_peer_connected(&fp_a));
        assert!(node_b.unknown_session_drops() >= 1);

        let mut scratch = SendScratch::new();
        node_a
            .send_input(&fp_b, Event::PointerMotion { dx: 15, dy: -8 }, &mut scratch)
            .unwrap();
        wait_for_event(&rx_b, Duration::from_secs(2), |e| {
            matches!(
                e,
                NetEvent::InputReceived {
                    event: Event::PointerMotion { dx: 15, dy: -8 },
                    ..
                }
            )
        });

        stop.store(true, Ordering::Release);
        let _ = proxy_thread.join();
        node_a.shutdown();
        node_b.shutdown();
    }

    #[test]
    fn unknown_session_transport_packets_are_counted_and_rate_limited() {
        let dir = TempDir::new("unknown-sid-log");
        let trust = TrustStore::load_or_create(dir.0.join("a.ctmt"), "node-a").unwrap();
        let clock = Arc::new(ManualClock::new());
        let (mut node, rx) =
            NetNode::bind_with_clock(fast_config("node-a"), trust, clock.clone()).unwrap();

        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut pkt = vec![0u8; crate::wire::TRANSPORT_HEADER_LEN + crate::wire::NOISE_TAG_LEN];
        pkt[0] = crate::wire::WIRE_VERSION;
        pkt[1] = PacketKind::Input as u8;
        pkt[2..6].copy_from_slice(&0xDEAD_BEEFu32.to_be_bytes());
        pkt[6..14].copy_from_slice(&1u64.to_be_bytes());

        // First burst: should emit one summary event immediately on the first window.
        for _ in 0..5 {
            sender.send_to(&pkt, node.local_addr()).unwrap();
        }
        let first_ev = wait_for_event(&rx, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::UnknownSessionPacketsDropped { .. })
        });
        let first_count = match first_ev {
            NetEvent::UnknownSessionPacketsDropped {
                count,
                last_session_id,
                ..
            } => {
                assert_eq!(last_session_id, 0xDEAD_BEEF);
                count
            }
            _ => unreachable!(),
        };

        // Wait briefly for all 5 packets to be counted, then send 4 more within the
        // rate-limit window: no second event may fire before TRANSIENT_ERROR_REPORT_INTERVAL.
        let deadline = Instant::now() + Duration::from_secs(1);
        while node.unknown_session_drops() < 5 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(node.unknown_session_drops(), 5);

        pkt[2..6].copy_from_slice(&0xCAFE_BABEu32.to_be_bytes());
        for _ in 0..4 {
            sender.send_to(&pkt, node.local_addr()).unwrap();
        }
        let deadline2 = Instant::now() + Duration::from_secs(1);
        while node.unknown_session_drops() < 9 && Instant::now() < deadline2 {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(node.unknown_session_drops(), 9);

        clock.advance(Duration::from_millis(200));
        node.wake_timer();
        thread::sleep(Duration::from_millis(30));
        while let Ok(ev) = rx.try_recv() {
            assert!(
                !matches!(ev, NetEvent::UnknownSessionPacketsDropped { .. }),
                "second window burst must stay rate-limited before 5s: {ev:?}"
            );
        }

        // Advance past TRANSIENT_ERROR_REPORT_INTERVAL (5s) -> emits remaining drops up to 9 total.
        clock.advance(TRANSIENT_ERROR_REPORT_INTERVAL);
        node.wake_timer();
        let second_ev = wait_for_event(&rx, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::UnknownSessionPacketsDropped { .. })
        });
        match second_ev {
            NetEvent::UnknownSessionPacketsDropped {
                count,
                last_session_id,
                ..
            } => {
                assert_eq!(first_count + count, 9);
                assert_eq!(last_session_id, 0xCAFE_BABE);
            }
            _ => unreachable!(),
        }

        node.shutdown();
    }

    #[test]
    fn session_replacement_emits_disconnect_before_connected_and_initial_does_not() {
        let dir = TempDir::new("session-replace-order");
        let path_a = dir.0.join("a.ctmt");
        let path_b = dir.0.join("b.ctmt");

        let clock_a = Arc::new(ManualClock::new());
        let clock_b = Arc::new(ManualClock::new());

        let mut cfg_a = fast_config("node-a");
        cfg_a.timing.liveness_timeout = Duration::from_secs(10);
        let mut cfg_b = fast_config("node-b");
        cfg_b.timing.liveness_timeout = Duration::from_secs(10);

        let (mut node_a, rx_a) = NetNode::bind_with_clock(
            cfg_a,
            TrustStore::load_or_create(path_a.clone(), "node-a").unwrap(),
            clock_a,
        )
        .unwrap();
        let (mut node_b, rx_b) = NetNode::bind_with_clock(
            cfg_b,
            TrustStore::load_or_create(path_b, "node-b").unwrap(),
            clock_b,
        )
        .unwrap();

        let addr_b = node_b.local_addr();
        let fp_a = node_a.local_fingerprint();
        let fp_b = node_b.local_fingerprint();

        node_b.open_default_pairing_window();
        let id_a = node_a.start_pairing(addr_b).unwrap();
        let code_a = match wait_for_event(&rx_a, Duration::from_secs(3), |e| {
            matches!(e, NetEvent::PairingRequested { .. })
        }) {
            NetEvent::PairingRequested { code, .. } => code,
            _ => unreachable!(),
        };
        let id_b = match wait_for_event(&rx_b, Duration::from_secs(3), |e| {
            matches!(e, NetEvent::PairingRequested { .. })
        }) {
            NetEvent::PairingRequested { id, code, .. } => {
                assert_eq!(code, code_a);
                id
            }
            _ => unreachable!(),
        };
        node_a.respond_pairing(id_a, true).unwrap();
        node_b.respond_pairing(id_b, true).unwrap();

        wait_for_event(
            &rx_a,
            Duration::from_secs(3),
            |e| matches!(e, NetEvent::PeerConnected { peer, .. } if *peer == fp_b),
        );
        let dl_init = Instant::now() + Duration::from_secs(3);
        loop {
            let rem = dl_init.saturating_duration_since(Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for initial PeerConnected on B"
            );
            match rx_b.recv_timeout(rem).unwrap() {
                NetEvent::PeerDisconnected { .. } | NetEvent::PeerLivenessLost { .. } => {
                    panic!("initial connect must not emit disconnect or liveness loss");
                }
                NetEvent::PeerConnected { peer, .. } if peer == fp_a => break,
                _ => {}
            }
        }
        while rx_b.try_recv().is_ok() {}

        // Crash A silently and reconnect a fresh node with the same identity before liveness timeout.
        node_a.shutdown_silent();
        let mut cfg_a2 = fast_config("node-a");
        cfg_a2.timing.liveness_timeout = Duration::from_secs(10);
        let (mut node_a2, rx_a2) = NetNode::bind_with_clock(
            cfg_a2,
            TrustStore::load(path_a).unwrap(),
            Arc::new(ManualClock::new()),
        )
        .unwrap();
        node_a2.connect_peer(&fp_b, addr_b).unwrap();

        wait_for_event(
            &rx_a2,
            Duration::from_secs(3),
            |e| matches!(e, NetEvent::PeerConnected { peer, .. } if *peer == fp_b),
        );

        let mut saw_replaced = false;
        let dl_rep = Instant::now() + Duration::from_secs(3);
        loop {
            let rem = dl_rep.saturating_duration_since(Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for replacement PeerConnected on B"
            );
            match rx_b.recv_timeout(rem).unwrap() {
                NetEvent::PeerLivenessLost { .. } => {
                    panic!("session replacement must not emit PeerLivenessLost");
                }
                NetEvent::PeerDisconnected {
                    peer,
                    kind: DisconnectKind::SessionReplaced,
                    ..
                } if peer == fp_a => {
                    assert!(!saw_replaced, "duplicate SessionReplaced event");
                    saw_replaced = true;
                }
                NetEvent::PeerConnected { peer, .. } if peer == fp_a => {
                    assert!(
                        saw_replaced,
                        "PeerConnected arrived without preceding PeerDisconnected(SessionReplaced)"
                    );
                    break;
                }
                _ => {}
            }
        }

        node_a2.shutdown();
        node_b.shutdown();
    }
}
