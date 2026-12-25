//! Generic named module channels and chunked reliable blob transfers over
//! the authenticated Noise/UDP transport.
//!
//! # Priority & Locking Invariants
//!
//! - [`ModuleNetState`] is guarded by its own mutex, completely independent of
//!   `sessions` and `ReliableSender` so the input hot path (`send_input`) never
//!   acquires or waits on module locks.
//! - Outbound module frames are only emitted from `timer_loop` after all
//!   high-priority input retransmits, held snapshots, and control frames have
//!   been sent, and only while no input send is active or awaiting reliable ACK.
//! - Payload bytes are **never** logged anywhere in this module.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use omniput_proto::net_wire::net::{
    ModuleBlobAck, ModuleBlobCancel, ModuleBlobCancelAck, ModuleBlobCancelReason, ModuleBlobChunk,
    ModuleBlobOffer, ModuleBlobOfferAck, ModuleMessage, ModuleMessageAck, NetModuleInfo,
    control_packet,
};
use omniput_proto::{BLOB_CHUNK_BYTES, MAX_MODULE_MESSAGE_BYTES, validate_module_name};

use crate::clock::BootTime;
use crate::node::{NodeInner, TxSession, encode_control_frame_into};
use crate::pairing::Fingerprint;
use crate::{COUNTER_HARD_LIMIT, NetError, NetEvent};

/// Default sending-rate cap for blob transfers (`8 MiB/s`), leaving headroom on
/// LAN / Wi-Fi / tunnel links so input packets avoid bufferbloat.
pub const DEFAULT_BLOB_RATE_BYTES_PER_SEC: u64 = 8 * 1024 * 1024;

/// Token-bucket burst capacity for blob chunk pacing (`32 KiB`).
pub const BLOB_BURST_BYTES: u64 = 32 * 1024;

/// Maximum blob chunks (retransmissions + fresh chunks combined) emitted in a
/// single timer tick across all active transfers so socket queues never microburst.
const MAX_BLOB_CHUNKS_PER_TICK: usize = 16;

/// Sliding window size in chunks for active blob transfers (`64` chunks = `64 KiB`).
pub const BLOB_WINDOW_CHUNKS: usize = 64;

/// Retransmission interval for unacknowledged blob offers, chunks, cancels, and
/// small module messages.
pub const BLOB_RETRANSMIT_INTERVAL: Duration = Duration::from_millis(40);

/// Maximum inactivity duration without forward progress before an active blob
/// transfer fails with [`NetBlobOutcome::TimedOut`].
pub const BLOB_STALL_TIMEOUT: Duration = Duration::from_secs(15);

/// Minimum byte increment between emitted `ModuleBlobProgress` events.
pub const BLOB_PROGRESS_STEP_BYTES: u64 = 64 * 1024;

/// Bounded outbound and inbound reorder queue capacity per `(peer, module)`
/// for reliable small messages.
pub const MAX_MODULE_MSG_QUEUE: usize = 64;

/// Maximum in-flight small module messages per `(peer, module)` awaiting ACK.
const MODULE_MSG_WINDOW: usize = 8;

/// Maximum concurrent active blob transfers (outbound + inbound) per peer.
pub const MAX_CONCURRENT_BLOBS_PER_PEER: usize = 4;

/// Core-wide ceiling on total buffered blob bytes across all active transfers
/// (`128 MiB`).
pub const MAX_TOTAL_BLOB_BUFFER_BYTES: usize = 128 * 1024 * 1024;

/// Reason queued small messages were dropped before delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleDropReason {
    PeerOffline,
    PeerModuleAbsent,
}

/// Terminal outcome of a blob transfer surfaced via [`NetEvent::ModuleBlobFinished`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetBlobOutcome {
    Completed,
    CancelledLocal,
    CancelledByPeer,
    PeerOffline,
    PeerModuleAbsent,
    TimedOut,
    TooLarge,
    Rejected,
    ProtocolError,
}

impl NetBlobOutcome {
    fn from_cancel_reason(reason: ModuleBlobCancelReason, is_local_reject: bool) -> Self {
        match reason {
            ModuleBlobCancelReason::BySender | ModuleBlobCancelReason::ByReceiver => {
                if is_local_reject {
                    Self::CancelledLocal
                } else {
                    Self::CancelledByPeer
                }
            }
            ModuleBlobCancelReason::TooLarge => Self::TooLarge,
            ModuleBlobCancelReason::ModuleAbsent => Self::PeerModuleAbsent,
            ModuleBlobCancelReason::Busy => Self::Rejected,
            ModuleBlobCancelReason::ProtocolError => Self::ProtocolError,
            ModuleBlobCancelReason::Unspecified => Self::Rejected,
        }
    }
}

#[derive(Clone)]
struct PeerEndpoint {
    tx: Arc<TxSession>,
    addr: SocketAddr,
}

struct OutboundSmallMsg {
    seq: u64,
    payload: Vec<u8>,
    last_sent: Option<BootTime>,
}

struct OutboundMsgQueue {
    /// See `ModuleMessage.stream`.
    stream: u64,
    next_seq: u64,
    queue: VecDeque<OutboundSmallMsg>,
}

impl OutboundMsgQueue {
    fn new(stream: u64) -> Self {
        Self {
            stream,
            next_seq: 1,
            queue: VecDeque::new(),
        }
    }
}

struct InboundMsgReorder {
    /// See `ModuleMessage.stream`.
    stream: u64,
    next_expected_seq: u64,
    buffered: BTreeMap<u64, Vec<u8>>,
}

impl InboundMsgReorder {
    fn new(stream: u64) -> Self {
        Self {
            stream,
            next_expected_seq: 1,
            buffered: BTreeMap::new(),
        }
    }
}

enum OutboundBlobPhase {
    Offering {
        last_offer_sent: Option<BootTime>,
    },
    Transferring,
    Cancelling {
        reason: ModuleBlobCancelReason,
        detail: String,
        last_cancel_sent: Option<BootTime>,
        started_at: BootTime,
    },
}

struct OutboundChunkSlot {
    sent_at: Option<BootTime>,
    acked: bool,
}

struct OutboundBlob {
    transfer_id: u64,
    peer_fp: Fingerprint,
    module: String,
    data: Vec<u8>,
    total_bytes: u64,
    chunk_size: usize,
    chunk_count: u32,
    phase: OutboundBlobPhase,
    base_unacked: u32,
    next_to_send: u32,
    window: VecDeque<OutboundChunkSlot>,
    last_progress_at: BootTime,
    last_reported_bytes: u64,
}

impl OutboundBlob {
    fn buffered_bytes(&self) -> usize {
        self.data.len()
    }

    fn ensure_window_up_to(&mut self, idx: u32) {
        let needed = (idx - self.base_unacked) as usize + 1;
        while self.window.len() < needed {
            self.window.push_back(OutboundChunkSlot {
                sent_at: None,
                acked: false,
            });
        }
    }

    fn acked_bytes(&self) -> u64 {
        let base_bytes = u64::from(self.base_unacked) * (self.chunk_size as u64);
        let mut extra = 0u64;
        for (offset, slot) in self.window.iter().enumerate() {
            if slot.acked {
                let idx = self.base_unacked + offset as u32;
                if idx < self.chunk_count {
                    extra += self.chunk_len(idx) as u64;
                }
            }
        }
        (base_bytes + extra).min(self.total_bytes)
    }

    fn chunk_len(&self, chunk_index: u32) -> usize {
        let start = (chunk_index as usize) * self.chunk_size;
        self.data.len().saturating_sub(start).min(self.chunk_size)
    }
}

struct InboundBlob {
    wire_id: u64,
    peer_fp: Fingerprint,
    module: String,
    data: Vec<u8>,
    total_bytes: u64,
    chunk_size: usize,
    chunk_count: u32,
    received: Vec<bool>,
    cum_ack: u32,
    received_bytes: u64,
    last_reported_bytes: u64,
    in_order_since_ack: u32,
    last_activity: BootTime,
}

impl InboundBlob {
    fn sack_mask(&self) -> u64 {
        let mut mask = 0u64;
        let max_off = (self.chunk_count - self.cum_ack).min(64);
        for off in 0..max_off {
            if self.received[(self.cum_ack + off) as usize] {
                mask |= 1u64 << off;
            }
        }
        mask
    }
}

struct CompletedInboundTombstone {
    peer_fp: Fingerprint,
    wire_id: u64,
    chunk_count: u32,
    completed_at: BootTime,
}

struct PendingInboundCancel {
    peer_fp: Fingerprint,
    wire_id: u64,
    reason: ModuleBlobCancelReason,
    detail: String,
    last_sent: Option<BootTime>,
    started_at: BootTime,
}

struct TokenBucket {
    rate_bytes_per_sec: u64,
    tokens: f64,
    last_refill: BootTime,
}

impl TokenBucket {
    fn new(rate_bytes_per_sec: u64, now: BootTime) -> Self {
        Self {
            rate_bytes_per_sec,
            tokens: BLOB_BURST_BYTES as f64,
            last_refill: now,
        }
    }

    fn refill(&mut self, now: BootTime) {
        if self.rate_bytes_per_sec == 0 {
            self.tokens = BLOB_BURST_BYTES as f64;
            self.last_refill = now;
            return;
        }
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        self.last_refill = now;
        self.tokens =
            (self.tokens + elapsed * (self.rate_bytes_per_sec as f64)).min(BLOB_BURST_BYTES as f64);
    }

    fn try_consume(&mut self, bytes: usize) -> bool {
        if self.rate_bytes_per_sec == 0 {
            return true;
        }
        let cost = bytes as f64;
        if self.tokens >= cost {
            self.tokens -= cost;
            true
        } else {
            false
        }
    }

    fn time_until(&self, bytes: usize) -> Duration {
        if self.rate_bytes_per_sec == 0 || self.tokens >= bytes as f64 {
            return Duration::ZERO;
        }
        let deficit = (bytes as f64) - self.tokens;
        let secs = deficit / (self.rate_bytes_per_sec as f64);
        Duration::from_secs_f64(secs).max(Duration::from_millis(1))
    }
}

pub(crate) struct ModuleNetState {
    local_modules: Vec<NetModuleInfo>,
    peer_modules: HashMap<Fingerprint, Vec<NetModuleInfo>>,
    tx_endpoints: HashMap<Fingerprint, PeerEndpoint>,
    outbound_msgs: HashMap<(Fingerprint, String), OutboundMsgQueue>,
    last_msg_stream: u64,
    inbound_msgs: HashMap<(Fingerprint, String), InboundMsgReorder>,
    next_transfer_id: u64,
    outbound_blobs: HashMap<u64, OutboundBlob>,
    inbound_blobs: HashMap<u64, InboundBlob>,
    inbound_by_wire: HashMap<(Fingerprint, u64), u64>,
    inbound_tombstones: Vec<CompletedInboundTombstone>,
    pending_inbound_cancels: Vec<PendingInboundCancel>,
    rate_bucket: TokenBucket,
}

impl ModuleNetState {
    pub(crate) fn new(rate_bytes_per_sec: u64, now: BootTime) -> Self {
        Self {
            local_modules: Vec::new(),
            peer_modules: HashMap::new(),
            tx_endpoints: HashMap::new(),
            outbound_msgs: HashMap::new(),
            last_msg_stream: 0,
            inbound_msgs: HashMap::new(),
            next_transfer_id: 1,
            outbound_blobs: HashMap::new(),
            inbound_blobs: HashMap::new(),
            inbound_by_wire: HashMap::new(),
            inbound_tombstones: Vec::new(),
            pending_inbound_cancels: Vec::new(),
            rate_bucket: TokenBucket::new(rate_bytes_per_sec, now),
        }
    }

    fn total_buffered_bytes(&self) -> usize {
        let out_bytes: usize = self
            .outbound_blobs
            .values()
            .map(OutboundBlob::buffered_bytes)
            .sum();
        let in_bytes: usize = self.inbound_blobs.values().map(|b| b.data.len()).sum();
        out_bytes + in_bytes
    }

    fn peer_blob_count(&self, peer_fp: &Fingerprint) -> usize {
        let out_c = self
            .outbound_blobs
            .values()
            .filter(|b| {
                &b.peer_fp == peer_fp && !matches!(b.phase, OutboundBlobPhase::Cancelling { .. })
            })
            .count();
        let in_c = self
            .inbound_blobs
            .values()
            .filter(|b| &b.peer_fp == peer_fp)
            .count();
        out_c + in_c
    }

    fn alloc_transfer_id(&mut self) -> u64 {
        let id = self.next_transfer_id;
        self.next_transfer_id = self.next_transfer_id.wrapping_add(1).max(1);
        id
    }

    fn has_local_module(&self, name: &str) -> bool {
        self.local_modules.iter().any(|m| m.name == name)
    }

    pub(crate) fn has_peer_module(&self, peer_fp: &Fingerprint, name: &str) -> bool {
        self.peer_modules
            .get(peer_fp)
            .is_some_and(|list| list.iter().any(|m| m.name == name))
    }

    pub(crate) fn peer_modules_for(&self, peer_fp: &Fingerprint) -> Vec<NetModuleInfo> {
        self.peer_modules.get(peer_fp).cloned().unwrap_or_default()
    }

    pub(crate) fn set_local_modules(&mut self, modules: Vec<NetModuleInfo>) -> Vec<NetEvent> {
        self.local_modules = modules;
        let mut events = Vec::new();
        let mut to_cancel = Vec::new();
        for (&local_id, b) in &self.inbound_blobs {
            if !self.local_modules.iter().any(|m| m.name == b.module) {
                to_cancel.push(local_id);
            }
        }
        for local_id in to_cancel {
            if let Some(b) = self.inbound_blobs.remove(&local_id) {
                self.inbound_by_wire.remove(&(b.peer_fp, b.wire_id));
                let now = b.last_activity;
                self.pending_inbound_cancels.push(PendingInboundCancel {
                    peer_fp: b.peer_fp,
                    wire_id: b.wire_id,
                    reason: ModuleBlobCancelReason::ModuleAbsent,
                    detail: "local module unregistered".to_string(),
                    last_sent: None,
                    started_at: now,
                });
                events.push(NetEvent::ModuleBlobFinished {
                    transfer_id: local_id,
                    peer: b.peer_fp,
                    module: b.module,
                    is_outbound: false,
                    outcome: NetBlobOutcome::CancelledLocal,
                    reason: "local module unregistered".to_string(),
                });
            }
        }
        events
    }

    pub(crate) fn on_peer_connected(
        &mut self,
        peer_fp: Fingerprint,
        tx: Arc<TxSession>,
        addr: SocketAddr,
    ) {
        self.tx_endpoints.insert(peer_fp, PeerEndpoint { tx, addr });
        self.inbound_msgs.retain(|(fp, _), _| fp != &peer_fp);
        self.outbound_msgs.retain(|(fp, _), _| fp != &peer_fp);
        self.peer_modules.remove(&peer_fp);
    }

    pub(crate) fn on_peer_addr_changed(&mut self, peer_fp: Fingerprint, addr: SocketAddr) {
        if let Some(ep) = self.tx_endpoints.get_mut(&peer_fp) {
            ep.addr = addr;
        }
    }

    pub(crate) fn on_peer_disconnected(
        &mut self,
        peer_fp: &Fingerprint,
        reason: &str,
    ) -> Vec<NetEvent> {
        self.tx_endpoints.remove(peer_fp);
        self.peer_modules.remove(peer_fp);
        self.inbound_msgs.retain(|(fp, _), _| fp != peer_fp);
        self.inbound_tombstones.retain(|t| &t.peer_fp != peer_fp);
        self.pending_inbound_cancels
            .retain(|c| &c.peer_fp != peer_fp);

        let mut events = Vec::new();
        let dropped_keys: Vec<(Fingerprint, String)> = self
            .outbound_msgs
            .keys()
            .filter(|(fp, _)| fp == peer_fp)
            .cloned()
            .collect();
        for key in dropped_keys {
            if let Some(q) = self.outbound_msgs.remove(&key)
                && !q.queue.is_empty()
            {
                events.push(NetEvent::ModuleMessageDropped {
                    peer: key.0,
                    module: key.1,
                    count: q.queue.len(),
                    reason: ModuleDropReason::PeerOffline,
                });
            }
        }

        let out_ids: Vec<u64> = self
            .outbound_blobs
            .iter()
            .filter(|(_, b)| &b.peer_fp == peer_fp)
            .map(|(&id, _)| id)
            .collect();
        for id in out_ids {
            if let Some(b) = self.outbound_blobs.remove(&id)
                && !matches!(b.phase, OutboundBlobPhase::Cancelling { .. })
            {
                events.push(NetEvent::ModuleBlobFinished {
                    transfer_id: id,
                    peer: b.peer_fp,
                    module: b.module,
                    is_outbound: true,
                    outcome: NetBlobOutcome::PeerOffline,
                    reason: reason.to_string(),
                });
            }
        }

        let in_ids: Vec<u64> = self
            .inbound_blobs
            .iter()
            .filter(|(_, b)| &b.peer_fp == peer_fp)
            .map(|(&id, _)| id)
            .collect();
        for id in in_ids {
            if let Some(b) = self.inbound_blobs.remove(&id) {
                self.inbound_by_wire.remove(&(b.peer_fp, b.wire_id));
                events.push(NetEvent::ModuleBlobFinished {
                    transfer_id: id,
                    peer: b.peer_fp,
                    module: b.module,
                    is_outbound: false,
                    outcome: NetBlobOutcome::PeerOffline,
                    reason: reason.to_string(),
                });
            }
        }

        events
    }

    pub(crate) fn clear_all(&mut self, reason: &str) -> Vec<NetEvent> {
        let peers: Vec<Fingerprint> = self.tx_endpoints.keys().copied().collect();
        let mut events = Vec::new();
        for fp in peers {
            events.extend(self.on_peer_disconnected(&fp, reason));
        }
        self.tx_endpoints.clear();
        self.peer_modules.clear();
        self.outbound_msgs.clear();
        self.inbound_msgs.clear();
        self.outbound_blobs.clear();
        self.inbound_blobs.clear();
        self.inbound_by_wire.clear();
        self.inbound_tombstones.clear();
        self.pending_inbound_cancels.clear();
        events
    }

    pub(crate) fn on_peer_presence(
        &mut self,
        peer_fp: Fingerprint,
        modules: Vec<NetModuleInfo>,
    ) -> Vec<NetEvent> {
        let mut events = Vec::new();
        let present_names: Vec<String> = modules.iter().map(|m| m.name.clone()).collect();
        self.peer_modules.insert(peer_fp, modules);

        let absent_keys: Vec<(Fingerprint, String)> = self
            .outbound_msgs
            .keys()
            .filter(|(fp, m)| fp == &peer_fp && !present_names.contains(m))
            .cloned()
            .collect();
        for key in absent_keys {
            if let Some(q) = self.outbound_msgs.remove(&key)
                && !q.queue.is_empty()
            {
                events.push(NetEvent::ModuleMessageDropped {
                    peer: key.0,
                    module: key.1,
                    count: q.queue.len(),
                    reason: ModuleDropReason::PeerModuleAbsent,
                });
            }
        }
        let absent_blobs: Vec<u64> = self
            .outbound_blobs
            .iter()
            .filter(|(_, b)| {
                b.peer_fp == peer_fp
                    && !matches!(b.phase, OutboundBlobPhase::Cancelling { .. })
                    && !present_names.contains(&b.module)
            })
            .map(|(&id, _)| id)
            .collect();
        for id in absent_blobs {
            if let Some(b) = self.outbound_blobs.remove(&id) {
                events.push(NetEvent::ModuleBlobFinished {
                    transfer_id: id,
                    peer: b.peer_fp,
                    module: b.module,
                    is_outbound: true,
                    outcome: NetBlobOutcome::PeerModuleAbsent,
                    reason: "peer module unregistered".to_string(),
                });
            }
        }
        events
    }

    pub(crate) fn enqueue_small_message(
        &mut self,
        peer_fp: &Fingerprint,
        module: &str,
        payload: Vec<u8>,
    ) -> Result<(), NetError> {
        validate_module_name(module).map_err(|e| NetError::ModuleInvalidName(e.to_string()))?;
        if payload.len() > MAX_MODULE_MESSAGE_BYTES {
            return Err(NetError::ModulePayloadTooLarge {
                size: payload.len(),
                max: MAX_MODULE_MESSAGE_BYTES,
            });
        }
        if !self.tx_endpoints.contains_key(peer_fp) {
            return Err(NetError::NotConnected(peer_fp.to_hex()));
        }
        if !self.has_peer_module(peer_fp, module) {
            return Err(NetError::ModulePeerAbsent {
                peer: peer_fp.to_hex(),
                module: module.to_string(),
            });
        }

        let q = self
            .outbound_msgs
            .entry((*peer_fp, module.to_string()))
            .or_insert_with(|| {
                self.last_msg_stream += 1;
                OutboundMsgQueue::new(self.last_msg_stream)
            });
        if q.queue.len() >= MAX_MODULE_MSG_QUEUE {
            return Err(NetError::ModuleQueueFull {
                peer: peer_fp.to_hex(),
                module: module.to_string(),
            });
        }
        let seq = q.next_seq;
        q.next_seq += 1;
        q.queue.push_back(OutboundSmallMsg {
            seq,
            payload,
            last_sent: None,
        });
        Ok(())
    }

    pub(crate) fn start_blob(
        &mut self,
        peer_fp: &Fingerprint,
        module: &str,
        data: Vec<u8>,
        max_blob_bytes: usize,
        now: BootTime,
    ) -> Result<u64, NetError> {
        validate_module_name(module).map_err(|e| NetError::ModuleInvalidName(e.to_string()))?;
        if data.len() > max_blob_bytes {
            return Err(NetError::ModulePayloadTooLarge {
                size: data.len(),
                max: max_blob_bytes,
            });
        }
        if !self.tx_endpoints.contains_key(peer_fp) {
            return Err(NetError::NotConnected(peer_fp.to_hex()));
        }
        if !self.has_peer_module(peer_fp, module) {
            return Err(NetError::ModulePeerAbsent {
                peer: peer_fp.to_hex(),
                module: module.to_string(),
            });
        }
        if self.peer_blob_count(peer_fp) >= MAX_CONCURRENT_BLOBS_PER_PEER {
            return Err(NetError::ModuleBusy(format!(
                "too many concurrent blob transfers for peer {}",
                peer_fp.to_hex()
            )));
        }
        if self.total_buffered_bytes() + data.len() > MAX_TOTAL_BLOB_BUFFER_BYTES {
            return Err(NetError::ModuleBusy(
                "core blob buffer limit reached".to_string(),
            ));
        }

        let transfer_id = self.alloc_transfer_id();
        let total_bytes = data.len() as u64;
        let chunk_count = data.len().div_ceil(BLOB_CHUNK_BYTES) as u32;
        self.outbound_blobs.insert(
            transfer_id,
            OutboundBlob {
                transfer_id,
                peer_fp: *peer_fp,
                module: module.to_string(),
                data,
                total_bytes,
                chunk_size: BLOB_CHUNK_BYTES,
                chunk_count,
                phase: OutboundBlobPhase::Offering {
                    last_offer_sent: None,
                },
                base_unacked: 0,
                next_to_send: 0,
                window: VecDeque::with_capacity(BLOB_WINDOW_CHUNKS),
                last_progress_at: now,
                last_reported_bytes: 0,
            },
        );
        Ok(transfer_id)
    }

    pub(crate) fn cancel_blob(
        &mut self,
        transfer_id: u64,
        reason: &str,
        now: BootTime,
    ) -> Result<Vec<NetEvent>, NetError> {
        if let Some(b) = self.outbound_blobs.get_mut(&transfer_id) {
            if matches!(b.phase, OutboundBlobPhase::Cancelling { .. }) {
                return Err(NetError::ModuleTransferNotFound(transfer_id));
            }
            let detail = if reason.is_empty() {
                "cancelled by local module".to_string()
            } else {
                reason.to_string()
            };
            let peer = b.peer_fp;
            let module = b.module.clone();
            b.data.clear();
            b.data.shrink_to_fit();
            b.window.clear();
            b.phase = OutboundBlobPhase::Cancelling {
                reason: ModuleBlobCancelReason::BySender,
                detail: detail.clone(),
                last_cancel_sent: None,
                started_at: now,
            };
            return Ok(vec![NetEvent::ModuleBlobFinished {
                transfer_id,
                peer,
                module,
                is_outbound: true,
                outcome: NetBlobOutcome::CancelledLocal,
                reason: detail,
            }]);
        }

        if let Some(b) = self.inbound_blobs.remove(&transfer_id) {
            self.inbound_by_wire.remove(&(b.peer_fp, b.wire_id));
            let detail = if reason.is_empty() {
                "cancelled by local module".to_string()
            } else {
                reason.to_string()
            };
            self.pending_inbound_cancels.push(PendingInboundCancel {
                peer_fp: b.peer_fp,
                wire_id: b.wire_id,
                reason: ModuleBlobCancelReason::ByReceiver,
                detail: detail.clone(),
                last_sent: None,
                started_at: now,
            });
            return Ok(vec![NetEvent::ModuleBlobFinished {
                transfer_id,
                peer: b.peer_fp,
                module: b.module,
                is_outbound: false,
                outcome: NetBlobOutcome::CancelledLocal,
                reason: detail,
            }]);
        }

        Err(NetError::ModuleTransferNotFound(transfer_id))
    }
}

fn encode_module_frame(
    ep: &PeerEndpoint,
    kind: control_packet::Kind,
    now_ms: u64,
    plain_buf: &mut Vec<u8>,
    wire_buf: &mut Vec<u8>,
) -> Option<(Vec<u8>, SocketAddr)> {
    let ctr = ep.tx.tx_counter.fetch_add(1, Ordering::Relaxed);
    if ctr >= COUNTER_HARD_LIMIT {
        return None;
    }
    if !encode_control_frame_into(
        kind,
        ep.tx.peer_sid,
        ctr,
        &ep.tx.cipher,
        plain_buf,
        wire_buf,
    ) {
        return None;
    }
    ep.tx.last_tx_ms.store(now_ms, Ordering::Relaxed);
    Some((wire_buf.clone(), ep.addr))
}

pub(crate) fn handle_inbound_packets(
    inner: &NodeInner,
    packets: Vec<(Fingerprint, control_packet::Kind)>,
) {
    if packets.is_empty() {
        return;
    }
    let now = inner.now();
    let now_ms = inner.now_ms();
    let max_blob_bytes = inner.config.max_blob_bytes;
    let mut plain_buf = Vec::with_capacity(256);
    let mut wire_buf = Vec::with_capacity(320);
    let mut outbound: Vec<(Vec<u8>, SocketAddr)> = Vec::new();
    let mut events: Vec<NetEvent> = Vec::new();
    let mut wake_timer = false;

    {
        let mut st = inner.module_state.lock().unwrap();
        for (peer_fp, kind) in packets {
            let ep_opt = st.tx_endpoints.get(&peer_fp).cloned();
            match kind {
                control_packet::Kind::ModuleMessage(msg) => {
                    let module = msg.module;
                    let seq = msg.seq;
                    let stream = msg.stream;
                    if let Some(ep) = ep_opt.as_ref()
                        && let Some(frame) = encode_module_frame(
                            ep,
                            control_packet::Kind::ModuleMessageAck(ModuleMessageAck {
                                module: module.clone(),
                                seq,
                                stream,
                            }),
                            now_ms,
                            &mut plain_buf,
                            &mut wire_buf,
                        )
                    {
                        outbound.push(frame);
                    }
                    if validate_module_name(&module).is_err()
                        || msg.payload.len() > MAX_MODULE_MESSAGE_BYTES
                        || seq == 0
                    {
                        continue;
                    }
                    let reorder = st
                        .inbound_msgs
                        .entry((peer_fp, module.clone()))
                        .or_insert_with(|| InboundMsgReorder::new(stream));
                    if stream > reorder.stream {
                        *reorder = InboundMsgReorder::new(stream);
                    } else if stream < reorder.stream {
                        // A late resend of a sequence that has ended.
                        continue;
                    }
                    if seq == reorder.next_expected_seq {
                        events.push(NetEvent::ModuleMessageReceived {
                            peer: peer_fp,
                            module: module.clone(),
                            payload: msg.payload,
                        });
                        reorder.next_expected_seq += 1;
                        while let Some(next_payload) =
                            reorder.buffered.remove(&reorder.next_expected_seq)
                        {
                            events.push(NetEvent::ModuleMessageReceived {
                                peer: peer_fp,
                                module: module.clone(),
                                payload: next_payload,
                            });
                            reorder.next_expected_seq += 1;
                        }
                    } else if seq > reorder.next_expected_seq
                        && reorder.buffered.len() < MAX_MODULE_MSG_QUEUE
                    {
                        reorder.buffered.entry(seq).or_insert(msg.payload);
                    }
                }
                control_packet::Kind::ModuleMessageAck(ack) => {
                    if let Some(q) = st.outbound_msgs.get_mut(&(peer_fp, ack.module))
                        && q.stream == ack.stream
                        && let Some(pos) = q.queue.iter().position(|m| m.seq == ack.seq)
                    {
                        q.queue.remove(pos);
                        wake_timer = true;
                    }
                }
                control_packet::Kind::ModuleBlobOffer(offer) => {
                    let wire_id = offer.transfer_id;
                    if let Some(&local_id) = st.inbound_by_wire.get(&(peer_fp, wire_id))
                        && st.inbound_blobs.contains_key(&local_id)
                    {
                        if let Some(ep) = ep_opt.as_ref()
                            && let Some(frame) = encode_module_frame(
                                ep,
                                control_packet::Kind::ModuleBlobOfferAck(ModuleBlobOfferAck {
                                    transfer_id: wire_id,
                                    accepted: true,
                                    reason: ModuleBlobCancelReason::Unspecified as i32,
                                    detail: String::new(),
                                }),
                                now_ms,
                                &mut plain_buf,
                                &mut wire_buf,
                            )
                        {
                            outbound.push(frame);
                        }
                        continue;
                    }
                    if st
                        .inbound_tombstones
                        .iter()
                        .any(|t| t.peer_fp == peer_fp && t.wire_id == wire_id)
                    {
                        if let Some(ep) = ep_opt.as_ref()
                            && let Some(frame) = encode_module_frame(
                                ep,
                                control_packet::Kind::ModuleBlobOfferAck(ModuleBlobOfferAck {
                                    transfer_id: wire_id,
                                    accepted: true,
                                    reason: ModuleBlobCancelReason::Unspecified as i32,
                                    detail: String::new(),
                                }),
                                now_ms,
                                &mut plain_buf,
                                &mut wire_buf,
                            )
                        {
                            outbound.push(frame);
                        }
                        continue;
                    }

                    let reject = |reason: ModuleBlobCancelReason,
                                  detail: String,
                                  outbound: &mut Vec<(Vec<u8>, SocketAddr)>,
                                  plain_buf: &mut Vec<u8>,
                                  wire_buf: &mut Vec<u8>| {
                        if let Some(ep) = ep_opt.as_ref()
                            && let Some(frame) = encode_module_frame(
                                ep,
                                control_packet::Kind::ModuleBlobOfferAck(ModuleBlobOfferAck {
                                    transfer_id: wire_id,
                                    accepted: false,
                                    reason: reason as i32,
                                    detail,
                                }),
                                now_ms,
                                plain_buf,
                                wire_buf,
                            )
                        {
                            outbound.push(frame);
                        }
                    };

                    if validate_module_name(&offer.module).is_err()
                        || offer.chunk_size == 0
                        || (offer.chunk_size as usize) > BLOB_CHUNK_BYTES
                    {
                        reject(
                            ModuleBlobCancelReason::ProtocolError,
                            "invalid module name or chunk size".to_string(),
                            &mut outbound,
                            &mut plain_buf,
                            &mut wire_buf,
                        );
                        continue;
                    }
                    if !st.has_local_module(&offer.module) {
                        reject(
                            ModuleBlobCancelReason::ModuleAbsent,
                            format!("module `{}` is not registered on peer", offer.module),
                            &mut outbound,
                            &mut plain_buf,
                            &mut wire_buf,
                        );
                        continue;
                    }
                    if offer.total_bytes > max_blob_bytes as u64 {
                        reject(
                            ModuleBlobCancelReason::TooLarge,
                            format!(
                                "blob size {} exceeds maximum {}",
                                offer.total_bytes, max_blob_bytes
                            ),
                            &mut outbound,
                            &mut plain_buf,
                            &mut wire_buf,
                        );
                        continue;
                    }
                    let total_usize = offer.total_bytes as usize;
                    let expected_chunks = total_usize.div_ceil(offer.chunk_size as usize) as u32;
                    if offer.chunk_count != expected_chunks {
                        reject(
                            ModuleBlobCancelReason::ProtocolError,
                            "chunk_count mismatch".to_string(),
                            &mut outbound,
                            &mut plain_buf,
                            &mut wire_buf,
                        );
                        continue;
                    }
                    if st.peer_blob_count(&peer_fp) >= MAX_CONCURRENT_BLOBS_PER_PEER
                        || st.total_buffered_bytes() + total_usize > MAX_TOTAL_BLOB_BUFFER_BYTES
                    {
                        reject(
                            ModuleBlobCancelReason::Busy,
                            "receiver blob capacity limit reached".to_string(),
                            &mut outbound,
                            &mut plain_buf,
                            &mut wire_buf,
                        );
                        continue;
                    }

                    let local_id = st.alloc_transfer_id();
                    if let Some(ep) = ep_opt.as_ref()
                        && let Some(frame) = encode_module_frame(
                            ep,
                            control_packet::Kind::ModuleBlobOfferAck(ModuleBlobOfferAck {
                                transfer_id: wire_id,
                                accepted: true,
                                reason: ModuleBlobCancelReason::Unspecified as i32,
                                detail: String::new(),
                            }),
                            now_ms,
                            &mut plain_buf,
                            &mut wire_buf,
                        )
                    {
                        outbound.push(frame);
                    }

                    events.push(NetEvent::ModuleBlobIncoming {
                        transfer_id: local_id,
                        peer: peer_fp,
                        module: offer.module.clone(),
                        total_bytes: offer.total_bytes,
                    });

                    if expected_chunks == 0 {
                        st.inbound_tombstones.push(CompletedInboundTombstone {
                            peer_fp,
                            wire_id,
                            chunk_count: 0,
                            completed_at: now,
                        });
                        events.push(NetEvent::ModuleBlobReceived {
                            transfer_id: local_id,
                            peer: peer_fp,
                            module: offer.module.clone(),
                            data: Vec::new(),
                        });
                        events.push(NetEvent::ModuleBlobFinished {
                            transfer_id: local_id,
                            peer: peer_fp,
                            module: offer.module,
                            is_outbound: false,
                            outcome: NetBlobOutcome::Completed,
                            reason: String::new(),
                        });
                    } else {
                        st.inbound_by_wire.insert((peer_fp, wire_id), local_id);
                        st.inbound_blobs.insert(
                            local_id,
                            InboundBlob {
                                wire_id,
                                peer_fp,
                                module: offer.module,
                                data: vec![0u8; total_usize],
                                total_bytes: offer.total_bytes,
                                chunk_size: offer.chunk_size as usize,
                                chunk_count: expected_chunks,
                                received: vec![false; expected_chunks as usize],
                                cum_ack: 0,
                                received_bytes: 0,
                                last_reported_bytes: 0,
                                in_order_since_ack: 0,
                                last_activity: now,
                            },
                        );
                    }
                }
                control_packet::Kind::ModuleBlobOfferAck(ack) => {
                    let wire_id = ack.transfer_id;
                    let mut remove_done = false;
                    if let Some(b) = st.outbound_blobs.get_mut(&wire_id)
                        && b.peer_fp == peer_fp
                        && matches!(b.phase, OutboundBlobPhase::Offering { .. })
                    {
                        if ack.accepted {
                            b.last_progress_at = now;
                            if b.chunk_count == 0 {
                                remove_done = true;
                            } else {
                                b.phase = OutboundBlobPhase::Transferring;
                                wake_timer = true;
                            }
                        } else {
                            let reason_enum = ModuleBlobCancelReason::try_from(ack.reason)
                                .unwrap_or(ModuleBlobCancelReason::Unspecified);
                            let outcome = NetBlobOutcome::from_cancel_reason(reason_enum, false);
                            let detail = if ack.detail.is_empty() {
                                "rejected by peer".to_string()
                            } else {
                                ack.detail
                            };
                            let module = b.module.clone();
                            st.outbound_blobs.remove(&wire_id);
                            events.push(NetEvent::ModuleBlobFinished {
                                transfer_id: wire_id,
                                peer: peer_fp,
                                module,
                                is_outbound: true,
                                outcome,
                                reason: detail,
                            });
                        }
                    }
                    if remove_done && let Some(b) = st.outbound_blobs.remove(&wire_id) {
                        events.push(NetEvent::ModuleBlobFinished {
                            transfer_id: wire_id,
                            peer: peer_fp,
                            module: b.module,
                            is_outbound: true,
                            outcome: NetBlobOutcome::Completed,
                            reason: String::new(),
                        });
                    }
                }
                control_packet::Kind::ModuleBlobChunk(chunk) => {
                    let wire_id = chunk.transfer_id;
                    if let Some(tomb) = st
                        .inbound_tombstones
                        .iter()
                        .find(|t| t.peer_fp == peer_fp && t.wire_id == wire_id)
                    {
                        if let Some(ep) = ep_opt.as_ref()
                            && let Some(frame) = encode_module_frame(
                                ep,
                                control_packet::Kind::ModuleBlobAck(ModuleBlobAck {
                                    transfer_id: wire_id,
                                    cum_ack: tomb.chunk_count,
                                    sack_mask: 0,
                                }),
                                now_ms,
                                &mut plain_buf,
                                &mut wire_buf,
                            )
                        {
                            outbound.push(frame);
                        }
                        continue;
                    }
                    let Some(&local_id) = st.inbound_by_wire.get(&(peer_fp, wire_id)) else {
                        continue;
                    };
                    let mut finished_data: Option<(String, Vec<u8>)> = None;
                    if let Some(b) = st.inbound_blobs.get_mut(&local_id) {
                        if chunk.chunk_index >= b.chunk_count {
                            continue;
                        }
                        let start = (chunk.chunk_index as usize) * b.chunk_size;
                        let expected_len = b.data.len().saturating_sub(start).min(b.chunk_size);
                        if chunk.data.len() != expected_len {
                            continue;
                        }
                        b.last_activity = now;
                        let idx = chunk.chunk_index as usize;
                        let was_expected = chunk.chunk_index == b.cum_ack;
                        let already_had = b.received[idx];
                        if !already_had {
                            b.data[start..start + expected_len].copy_from_slice(&chunk.data);
                            b.received[idx] = true;
                            b.received_bytes += expected_len as u64;
                            while (b.cum_ack as usize) < b.received.len()
                                && b.received[b.cum_ack as usize]
                            {
                                b.cum_ack += 1;
                            }
                        }

                        if was_expected && !already_had {
                            b.in_order_since_ack += 1;
                        }
                        let complete = b.cum_ack == b.chunk_count;
                        let send_ack_now =
                            complete || !was_expected || already_had || b.in_order_since_ack >= 4;
                        if send_ack_now {
                            b.in_order_since_ack = 0;
                            let cum_ack = b.cum_ack;
                            let sack_mask = b.sack_mask();
                            if let Some(ep) = ep_opt.as_ref()
                                && let Some(frame) = encode_module_frame(
                                    ep,
                                    control_packet::Kind::ModuleBlobAck(ModuleBlobAck {
                                        transfer_id: wire_id,
                                        cum_ack,
                                        sack_mask,
                                    }),
                                    now_ms,
                                    &mut plain_buf,
                                    &mut wire_buf,
                                )
                            {
                                outbound.push(frame);
                            }
                        }

                        if complete
                            || b.received_bytes.saturating_sub(b.last_reported_bytes)
                                >= BLOB_PROGRESS_STEP_BYTES
                        {
                            b.last_reported_bytes = b.received_bytes;
                            events.push(NetEvent::ModuleBlobProgress {
                                transfer_id: local_id,
                                peer: peer_fp,
                                module: b.module.clone(),
                                is_outbound: false,
                                bytes_transferred: b.received_bytes,
                                total_bytes: b.total_bytes,
                            });
                        }

                        if complete {
                            let data = std::mem::take(&mut b.data);
                            let module = b.module.clone();
                            finished_data = Some((module, data));
                        }
                    }

                    if let Some((module, data)) = finished_data {
                        if let Some(b) = st.inbound_blobs.remove(&local_id) {
                            st.inbound_by_wire.remove(&(peer_fp, wire_id));
                            st.inbound_tombstones.push(CompletedInboundTombstone {
                                peer_fp,
                                wire_id,
                                chunk_count: b.chunk_count,
                                completed_at: now,
                            });
                        }
                        events.push(NetEvent::ModuleBlobReceived {
                            transfer_id: local_id,
                            peer: peer_fp,
                            module: module.clone(),
                            data,
                        });
                        events.push(NetEvent::ModuleBlobFinished {
                            transfer_id: local_id,
                            peer: peer_fp,
                            module,
                            is_outbound: false,
                            outcome: NetBlobOutcome::Completed,
                            reason: String::new(),
                        });
                    }
                }
                control_packet::Kind::ModuleBlobAck(ack) => {
                    let wire_id = ack.transfer_id;
                    let mut completed_module: Option<String> = None;
                    if let Some(b) = st.outbound_blobs.get_mut(&wire_id)
                        && b.peer_fp == peer_fp
                        && matches!(b.phase, OutboundBlobPhase::Transferring)
                    {
                        let mut progressed = false;
                        let cum = ack.cum_ack.min(b.chunk_count);
                        while b.base_unacked < cum {
                            b.base_unacked += 1;
                            b.window.pop_front();
                            progressed = true;
                        }
                        if b.next_to_send < b.base_unacked {
                            b.next_to_send = b.base_unacked;
                        }
                        for off in 0..64u32 {
                            if (ack.sack_mask & (1u64 << off)) != 0 {
                                let idx = b.base_unacked + off;
                                if idx < b.next_to_send {
                                    b.ensure_window_up_to(idx);
                                    let slot_idx = (idx - b.base_unacked) as usize;
                                    if let Some(slot) = b.window.get_mut(slot_idx)
                                        && !slot.acked
                                    {
                                        slot.acked = true;
                                        progressed = true;
                                    }
                                }
                            }
                        }
                        if progressed {
                            b.last_progress_at = now;
                            wake_timer = true;
                        }
                        let acked = b.acked_bytes();
                        let complete = b.base_unacked == b.chunk_count;
                        if complete
                            || acked.saturating_sub(b.last_reported_bytes)
                                >= BLOB_PROGRESS_STEP_BYTES
                        {
                            b.last_reported_bytes = acked;
                            events.push(NetEvent::ModuleBlobProgress {
                                transfer_id: wire_id,
                                peer: peer_fp,
                                module: b.module.clone(),
                                is_outbound: true,
                                bytes_transferred: acked,
                                total_bytes: b.total_bytes,
                            });
                        }
                        if complete {
                            completed_module = Some(b.module.clone());
                        }
                    }
                    if let Some(module) = completed_module {
                        st.outbound_blobs.remove(&wire_id);
                        events.push(NetEvent::ModuleBlobFinished {
                            transfer_id: wire_id,
                            peer: peer_fp,
                            module,
                            is_outbound: true,
                            outcome: NetBlobOutcome::Completed,
                            reason: String::new(),
                        });
                    }
                }
                control_packet::Kind::ModuleBlobCancel(cancel) => {
                    let wire_id = cancel.transfer_id;
                    if let Some(ep) = ep_opt.as_ref()
                        && let Some(frame) = encode_module_frame(
                            ep,
                            control_packet::Kind::ModuleBlobCancelAck(ModuleBlobCancelAck {
                                transfer_id: wire_id,
                            }),
                            now_ms,
                            &mut plain_buf,
                            &mut wire_buf,
                        )
                    {
                        outbound.push(frame);
                    }
                    let reason_enum = ModuleBlobCancelReason::try_from(cancel.reason)
                        .unwrap_or(ModuleBlobCancelReason::Unspecified);
                    let outcome = NetBlobOutcome::from_cancel_reason(reason_enum, false);
                    let detail = if cancel.detail.is_empty() {
                        "cancelled by peer".to_string()
                    } else {
                        cancel.detail
                    };

                    if let Some(b) = st.outbound_blobs.remove(&wire_id) {
                        if !matches!(b.phase, OutboundBlobPhase::Cancelling { .. }) {
                            events.push(NetEvent::ModuleBlobFinished {
                                transfer_id: wire_id,
                                peer: peer_fp,
                                module: b.module,
                                is_outbound: true,
                                outcome,
                                reason: detail.clone(),
                            });
                        }
                    } else if let Some(local_id) = st.inbound_by_wire.remove(&(peer_fp, wire_id))
                        && let Some(b) = st.inbound_blobs.remove(&local_id)
                    {
                        events.push(NetEvent::ModuleBlobFinished {
                            transfer_id: local_id,
                            peer: peer_fp,
                            module: b.module,
                            is_outbound: false,
                            outcome,
                            reason: detail,
                        });
                    }
                }
                control_packet::Kind::ModuleBlobCancelAck(ack) => {
                    let wire_id = ack.transfer_id;
                    if let Some(b) = st.outbound_blobs.get(&wire_id)
                        && b.peer_fp == peer_fp
                        && matches!(b.phase, OutboundBlobPhase::Cancelling { .. })
                    {
                        st.outbound_blobs.remove(&wire_id);
                    }
                    st.pending_inbound_cancels
                        .retain(|c| !(c.peer_fp == peer_fp && c.wire_id == wire_id));
                }
                _ => {}
            }
        }
    }

    for (bytes, addr) in outbound {
        inner.send_bytes(&bytes, addr);
    }
    for ev in events {
        inner.emit(ev);
    }
    if wake_timer {
        inner.wake_timer();
    }
}

#[allow(clippy::too_many_arguments)]
fn try_build_paced_blob_chunk(
    blob: &OutboundBlob,
    chunk_index: u32,
    ep: &PeerEndpoint,
    rate_bucket: &mut TokenBucket,
    now_ms: u64,
    plain_buf: &mut Vec<u8>,
    wire_buf: &mut Vec<u8>,
    next_wait: &mut Option<Duration>,
) -> Option<(Vec<u8>, SocketAddr)> {
    let len = blob.chunk_len(chunk_index);
    if !rate_bucket.try_consume(len) {
        let wait = rate_bucket.time_until(len);
        *next_wait = Some(next_wait.map_or(wait, |w| w.min(wait)));
        return None;
    }
    let start = (chunk_index as usize) * blob.chunk_size;
    let payload = blob.data[start..start + len].to_vec();
    encode_module_frame(
        ep,
        control_packet::Kind::ModuleBlobChunk(ModuleBlobChunk {
            transfer_id: blob.transfer_id,
            chunk_index,
            data: payload,
        }),
        now_ms,
        plain_buf,
        wire_buf,
    )
}

pub(crate) fn drive_module_timer(
    inner: &NodeInner,
    now: BootTime,
    now_ms: u64,
    retransmit_interval: Duration,
) -> Option<Duration> {
    if inner.active_input_sends.load(Ordering::Acquire) > 0
        || inner.has_pending_reliable_input.load(Ordering::Acquire)
    {
        return None;
    }

    let mut plain_buf = Vec::with_capacity(BLOB_CHUNK_BYTES + 128);
    let mut wire_buf = Vec::with_capacity(BLOB_CHUNK_BYTES + 200);
    let mut outbound: Vec<(Vec<u8>, SocketAddr)> = Vec::new();
    let mut events: Vec<NetEvent> = Vec::new();
    let mut next_wait: Option<Duration> = None;

    {
        let mut st = inner.module_state.lock().unwrap();
        st.rate_bucket.refill(now);

        // Prune expired inbound tombstones and stalled inbound transfers.
        st.inbound_tombstones
            .retain(|t| now.saturating_duration_since(t.completed_at) < BLOB_STALL_TIMEOUT);

        let stalled_in: Vec<u64> = st
            .inbound_blobs
            .iter()
            .filter(|(_, b)| now.saturating_duration_since(b.last_activity) >= BLOB_STALL_TIMEOUT)
            .map(|(&id, _)| id)
            .collect();
        for id in stalled_in {
            if let Some(b) = st.inbound_blobs.remove(&id) {
                st.inbound_by_wire.remove(&(b.peer_fp, b.wire_id));
                events.push(NetEvent::ModuleBlobFinished {
                    transfer_id: id,
                    peer: b.peer_fp,
                    module: b.module,
                    is_outbound: false,
                    outcome: NetBlobOutcome::TimedOut,
                    reason: "blob receive timed out".to_string(),
                });
            }
        }

        // Retransmit pending inbound cancel notices.
        st.pending_inbound_cancels
            .retain(|c| now.saturating_duration_since(c.started_at) < BLOB_STALL_TIMEOUT);
        let endpoints = st.tx_endpoints.clone();
        for c in &mut st.pending_inbound_cancels {
            if inner.active_input_sends.load(Ordering::Acquire) > 0 {
                break;
            }
            let due = c
                .last_sent
                .is_none_or(|t| now.saturating_duration_since(t) >= BLOB_RETRANSMIT_INTERVAL);
            if due
                && let Some(ep) = endpoints.get(&c.peer_fp)
                && let Some(frame) = encode_module_frame(
                    ep,
                    control_packet::Kind::ModuleBlobCancel(ModuleBlobCancel {
                        transfer_id: c.wire_id,
                        reason: c.reason as i32,
                        detail: c.detail.clone(),
                    }),
                    now_ms,
                    &mut plain_buf,
                    &mut wire_buf,
                )
            {
                c.last_sent = Some(now);
                outbound.push(frame);
            }
        }

        // Send/retransmit reliable small module messages (windowed per (peer, module)).
        for ((peer_fp, module), q) in &mut st.outbound_msgs {
            if inner.active_input_sends.load(Ordering::Acquire) > 0 {
                break;
            }
            let Some(ep) = endpoints.get(peer_fp) else {
                continue;
            };
            for msg in q.queue.iter_mut().take(MODULE_MSG_WINDOW) {
                let due = msg
                    .last_sent
                    .is_none_or(|t| now.saturating_duration_since(t) >= retransmit_interval);
                if due
                    && let Some(frame) = encode_module_frame(
                        ep,
                        control_packet::Kind::ModuleMessage(ModuleMessage {
                            module: module.clone(),
                            seq: msg.seq,
                            payload: msg.payload.clone(),
                            stream: q.stream,
                        }),
                        now_ms,
                        &mut plain_buf,
                        &mut wire_buf,
                    )
                {
                    msg.last_sent = Some(now);
                    outbound.push(frame);
                }
            }
        }

        // Drive outbound blobs (offers, cancels, chunk retransmits, and windowed new chunks).
        let mut expired_outbound = Vec::new();
        let mut blob_ids: Vec<u64> = st.outbound_blobs.keys().copied().collect();
        blob_ids.sort_unstable();
        let mut chunks_sent_this_tick = 0usize;

        for id in blob_ids {
            if inner.active_input_sends.load(Ordering::Acquire) > 0 {
                break;
            }
            let peer_fp = match st.outbound_blobs.get(&id) {
                Some(b) => b.peer_fp,
                None => continue,
            };
            let Some(ep) = endpoints.get(&peer_fp).cloned() else {
                continue;
            };

            let mut drop_cancelling = false;
            let mut stall_failed = false;

            let ModuleNetState {
                outbound_blobs,
                rate_bucket,
                ..
            } = &mut *st;
            let Some(b) = outbound_blobs.get_mut(&id) else {
                continue;
            };

            match &mut b.phase {
                OutboundBlobPhase::Offering { last_offer_sent } => {
                    if now.saturating_duration_since(b.last_progress_at) >= BLOB_STALL_TIMEOUT {
                        stall_failed = true;
                    } else if last_offer_sent.is_none_or(|t| {
                        now.saturating_duration_since(t) >= BLOB_RETRANSMIT_INTERVAL
                    }) && let Some(frame) = encode_module_frame(
                        &ep,
                        control_packet::Kind::ModuleBlobOffer(ModuleBlobOffer {
                            transfer_id: b.transfer_id,
                            module: b.module.clone(),
                            total_bytes: b.total_bytes,
                            chunk_size: b.chunk_size as u32,
                            chunk_count: b.chunk_count,
                        }),
                        now_ms,
                        &mut plain_buf,
                        &mut wire_buf,
                    ) {
                        *last_offer_sent = Some(now);
                        outbound.push(frame);
                    }
                }
                OutboundBlobPhase::Cancelling {
                    reason,
                    detail,
                    last_cancel_sent,
                    started_at,
                } => {
                    if now.saturating_duration_since(*started_at) >= BLOB_STALL_TIMEOUT {
                        drop_cancelling = true;
                    } else if last_cancel_sent.is_none_or(|t| {
                        now.saturating_duration_since(t) >= BLOB_RETRANSMIT_INTERVAL
                    }) && let Some(frame) = encode_module_frame(
                        &ep,
                        control_packet::Kind::ModuleBlobCancel(ModuleBlobCancel {
                            transfer_id: b.transfer_id,
                            reason: *reason as i32,
                            detail: detail.clone(),
                        }),
                        now_ms,
                        &mut plain_buf,
                        &mut wire_buf,
                    ) {
                        *last_cancel_sent = Some(now);
                        outbound.push(frame);
                    }
                }
                OutboundBlobPhase::Transferring => {
                    if now.saturating_duration_since(b.last_progress_at) >= BLOB_STALL_TIMEOUT {
                        stall_failed = true;
                    } else {
                        let mut hit_tick_cap = false;

                        // 1. Retransmit timed-out unacked chunks in window.
                        for offset in 0..b.window.len() {
                            if inner.active_input_sends.load(Ordering::Acquire) > 0 {
                                hit_tick_cap = true;
                                break;
                            }
                            if chunks_sent_this_tick >= MAX_BLOB_CHUNKS_PER_TICK {
                                hit_tick_cap = true;
                                break;
                            }
                            let idx = b.base_unacked + offset as u32;
                            if idx >= b.next_to_send {
                                break;
                            }
                            let slot = &b.window[offset];
                            if slot.acked {
                                continue;
                            }
                            let timed_out = slot.sent_at.is_none_or(|t| {
                                now.saturating_duration_since(t) >= BLOB_RETRANSMIT_INTERVAL
                            });
                            if !timed_out {
                                continue;
                            }
                            if let Some(frame) = try_build_paced_blob_chunk(
                                b,
                                idx,
                                &ep,
                                rate_bucket,
                                now_ms,
                                &mut plain_buf,
                                &mut wire_buf,
                                &mut next_wait,
                            ) {
                                b.window[offset].sent_at = Some(now);
                                chunks_sent_this_tick += 1;
                                outbound.push(frame);
                            } else {
                                break;
                            }
                        }

                        // 2. Send fresh chunks up to BLOB_WINDOW_CHUNKS (and cap total chunks
                        //    per tick across all transfers so UDP buffers never microburst).
                        while b.next_to_send < b.chunk_count
                            && ((b.next_to_send - b.base_unacked) as usize) < BLOB_WINDOW_CHUNKS
                        {
                            if inner.active_input_sends.load(Ordering::Acquire) > 0
                                || chunks_sent_this_tick >= MAX_BLOB_CHUNKS_PER_TICK
                            {
                                hit_tick_cap = true;
                                break;
                            }
                            let idx = b.next_to_send;
                            if let Some(frame) = try_build_paced_blob_chunk(
                                b,
                                idx,
                                &ep,
                                rate_bucket,
                                now_ms,
                                &mut plain_buf,
                                &mut wire_buf,
                                &mut next_wait,
                            ) {
                                b.ensure_window_up_to(idx);
                                let slot_idx = (idx - b.base_unacked) as usize;
                                b.window[slot_idx].sent_at = Some(now);
                                b.next_to_send += 1;
                                chunks_sent_this_tick += 1;
                                outbound.push(frame);
                            } else {
                                break;
                            }
                        }
                        if (hit_tick_cap
                            || (b.next_to_send < b.chunk_count
                                && ((b.next_to_send - b.base_unacked) as usize)
                                    < BLOB_WINDOW_CHUNKS))
                            && next_wait.is_none()
                        {
                            next_wait = Some(Duration::from_millis(1));
                        }
                    }
                }
            }

            if drop_cancelling {
                expired_outbound.push((id, false));
            } else if stall_failed {
                expired_outbound.push((id, true));
            }
        }

        for (id, emit_timeout) in expired_outbound {
            if let Some(b) = st.outbound_blobs.remove(&id)
                && emit_timeout
            {
                events.push(NetEvent::ModuleBlobFinished {
                    transfer_id: id,
                    peer: b.peer_fp,
                    module: b.module,
                    is_outbound: true,
                    outcome: NetBlobOutcome::TimedOut,
                    reason: "blob transfer timed out without peer progress".to_string(),
                });
            }
        }
    }

    for (bytes, addr) in outbound {
        inner.send_bytes(&bytes, addr);
    }
    for ev in events {
        inner.emit(ev);
    }
    next_wait
}

#[cfg(test)]
mod tests {
    use std::net::UdpSocket;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use omniput_proto::net_wire::net::NetModuleInfo;

    use crate::{NetConfig, NetError, NetEvent, NetNode, TrustScope, TrustStore};

    use super::*;

    fn connected_pair(
        rate_a: u64,
        rate_b: u64,
    ) -> (
        NetNode,
        mpsc::Receiver<NetEvent>,
        NetNode,
        mpsc::Receiver<NetEvent>,
    ) {
        let dir_a = std::env::temp_dir().join(format!(
            "omniput-net-mod-a-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let dir_b = std::env::temp_dir().join(format!(
            "omniput-net-mod-b-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();

        let mut ta = TrustStore::load_or_create(dir_a.join("trust.ctmt"), "a").unwrap();
        let mut tb = TrustStore::load_or_create(dir_b.join("trust.ctmt"), "b").unwrap();
        let pk_a = *ta.local_public_key();
        let pk_b = *tb.local_public_key();
        ta.upsert_peer("b".into(), pk_b, TrustScope::Direct, None, None);
        tb.upsert_peer("a".into(), pk_a, TrustScope::Direct, None, None);

        let mut cfg_a = NetConfig::loopback("a");
        cfg_a.blob_rate_limit_bytes_per_sec = rate_a;
        let mut cfg_b = NetConfig::loopback("b");
        cfg_b.blob_rate_limit_bytes_per_sec = rate_b;

        let (na, rx_a) = NetNode::bind(cfg_a, ta).unwrap();
        let (nb, rx_b) = NetNode::bind(cfg_b, tb).unwrap();

        na.connect_peer(&nb.local_fingerprint(), nb.local_addr())
            .unwrap();
        let dl = Instant::now() + Duration::from_secs(3);
        let mut ca = false;
        let mut cb = false;
        while !(ca && cb) {
            assert!(Instant::now() < dl, "timed out waiting for KK connect");
            if let Ok(NetEvent::PeerConnected { .. }) = rx_a.try_recv() {
                ca = true;
            }
            if let Ok(NetEvent::PeerConnected { .. }) = rx_b.try_recv() {
                cb = true;
            }
            thread::sleep(Duration::from_millis(2));
        }
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
        (na, rx_a, nb, rx_b)
    }

    fn wait_event<F>(rx: &mpsc::Receiver<NetEvent>, timeout: Duration, mut pred: F) -> NetEvent
    where
        F: FnMut(&NetEvent) -> bool,
    {
        let dl = Instant::now() + timeout;
        loop {
            let rem = dl.saturating_duration_since(Instant::now());
            assert!(!rem.is_zero(), "timed out waiting for NetEvent");
            let ev = rx
                .recv_timeout(rem)
                .expect("timed out waiting for NetEvent");
            if pred(&ev) {
                return ev;
            }
        }
    }

    #[test]
    fn small_messages_ordered_and_absent_module_refused() {
        let (mut na, rx_a, mut nb, rx_b) = connected_pair(0, 0);
        let fp_b = nb.local_fingerprint();
        let fp_a = na.local_fingerprint();

        // Before presence is advertised, sending to `echo` on B is refused.
        let err = na
            .send_module_message(&fp_b, "echo", b"hi".to_vec())
            .unwrap_err();
        assert!(matches!(err, NetError::ModulePeerAbsent { .. }), "{err:?}");

        let mods = vec![NetModuleInfo {
            name: "echo".to_string(),
            protocol_version: 1,
        }];
        nb.set_local_modules(mods.clone());
        nb.send_module_presence(&fp_a, mods).unwrap();
        wait_event(
            &rx_a,
            Duration::from_secs(2),
            |e| matches!(e, NetEvent::ModulePresenceReceived { peer, modules } if *peer == fp_b && modules.len() == 1),
        );

        for i in 0..20u32 {
            na.send_module_message(&fp_b, "echo", format!("msg-{i}").into_bytes())
                .unwrap();
        }
        for i in 0..20u32 {
            let ev = wait_event(&rx_b, Duration::from_secs(2), |e| {
                matches!(e, NetEvent::ModuleMessageReceived { .. })
            });
            let NetEvent::ModuleMessageReceived {
                module, payload, ..
            } = ev
            else {
                unreachable!();
            };
            assert_eq!(module, "echo");
            assert_eq!(payload, format!("msg-{i}").into_bytes());
        }

        // Clearing B's modules rejects new sends on A.
        nb.set_local_modules(Vec::new());
        nb.send_module_presence(&fp_a, Vec::new()).unwrap();
        wait_event(
            &rx_a,
            Duration::from_secs(2),
            |e| matches!(e, NetEvent::ModulePresenceReceived { modules, .. } if modules.is_empty()),
        );
        assert!(matches!(
            na.send_module_message(&fp_b, "echo", b"after".to_vec()),
            Err(NetError::ModulePeerAbsent { .. })
        ));

        na.shutdown();
        nb.shutdown();
    }

    #[test]
    fn no_message_is_lost_when_the_receiving_module_restarts() {
        let (mut na, rx_a, mut nb, rx_b) = connected_pair(0, 0);
        let fp_b = nb.local_fingerprint();
        let fp_a = na.local_fingerprint();
        let announce = |modules: Vec<NetModuleInfo>| {
            let count = modules.len();
            nb.set_local_modules(modules.clone());
            nb.send_module_presence(&fp_a, modules).unwrap();
            wait_event(
                &rx_a,
                Duration::from_secs(2),
                |e| matches!(e, NetEvent::ModulePresenceReceived { modules, .. } if modules.len() == count),
            );
        };
        for round in 0..3 {
            announce(vec![NetModuleInfo {
                name: "echo".to_string(),
                protocol_version: 1,
            }]);
            for i in 0..3 {
                na.send_module_message(&fp_b, "echo", format!("{round}-{i}").into_bytes())
                    .unwrap();
            }
            for i in 0..3 {
                let ev = wait_event(&rx_b, Duration::from_secs(2), |e| {
                    matches!(e, NetEvent::ModuleMessageReceived { .. })
                });
                let NetEvent::ModuleMessageReceived { payload, .. } = ev else {
                    unreachable!();
                };
                assert_eq!(payload, format!("{round}-{i}").into_bytes());
            }
            announce(Vec::new());
        }
        na.shutdown();
        nb.shutdown();
    }

    #[test]
    fn multi_mib_blob_transfers_with_lossy_udp_proxy_and_supports_cancel() {
        let dir_a = std::env::temp_dir().join(format!("omniput-net-blob-a-{}", std::process::id()));
        let dir_b = std::env::temp_dir().join(format!("omniput-net-blob-b-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();

        let mut ta = TrustStore::load_or_create(dir_a.join("trust.ctmt"), "a").unwrap();
        let mut tb = TrustStore::load_or_create(dir_b.join("trust.ctmt"), "b").unwrap();
        let pk_a = *ta.local_public_key();
        let pk_b = *tb.local_public_key();
        ta.upsert_peer("b".into(), pk_b, TrustScope::Direct, None, None);
        tb.upsert_peer("a".into(), pk_a, TrustScope::Direct, None, None);

        let (mut na, rx_a) = NetNode::bind(NetConfig::loopback("a"), ta).unwrap();
        let (mut nb, rx_b) = NetNode::bind(NetConfig::loopback("b"), tb).unwrap();
        let addr_a = na.local_addr();
        let addr_b = nb.local_addr();

        // UDP proxy dropping ~10% of datagrams in both directions once active.
        let proxy = UdpSocket::bind("127.0.0.1:0").unwrap();
        proxy
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let proxy_addr = proxy.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let drop_enabled = Arc::new(AtomicBool::new(false));
        let stop_t = Arc::clone(&stop);
        let drop_t = Arc::clone(&drop_enabled);
        let pkt_counter = Arc::new(AtomicU64::new(0));
        let pkt_t = Arc::clone(&pkt_counter);
        let proxy_thread = thread::spawn(move || {
            let mut buf = [0u8; 65536];
            while !stop_t.load(Ordering::Acquire) {
                if let Ok((n, src)) = proxy.recv_from(&mut buf) {
                    let count = pkt_t.fetch_add(1, Ordering::Relaxed);
                    if drop_t.load(Ordering::Acquire) && count % 10 == 3 {
                        continue;
                    }
                    let dst = if src == addr_a { addr_b } else { addr_a };
                    let _ = proxy.send_to(&buf[..n], dst);
                }
            }
        });

        let fp_a = na.local_fingerprint();
        let fp_b = nb.local_fingerprint();
        na.connect_peer(&fp_b, proxy_addr).unwrap();
        wait_event(&rx_a, Duration::from_secs(3), |e| {
            matches!(e, NetEvent::PeerConnected { .. })
        });
        wait_event(&rx_b, Duration::from_secs(3), |e| {
            matches!(e, NetEvent::PeerConnected { .. })
        });

        let mods = vec![NetModuleInfo {
            name: "echo".to_string(),
            protocol_version: 1,
        }];
        na.set_local_modules(mods.clone());
        nb.set_local_modules(mods.clone());
        nb.send_module_presence(&fp_a, mods).unwrap();
        wait_event(&rx_a, Duration::from_secs(2), |e| {
            matches!(e, NetEvent::ModulePresenceReceived { .. })
        });

        drop_enabled.store(true, Ordering::Release);

        // Send a 2.5 MiB deterministic payload under 10% packet loss.
        let payload: Vec<u8> = (0..(2 * 1024 * 1024 + 512 * 1024))
            .map(|i| ((i * 31 + 7) & 0xFF) as u8)
            .collect();
        let tid = na
            .start_module_blob(&fp_b, "echo", payload.clone())
            .unwrap();

        let rec = wait_event(&rx_b, Duration::from_secs(15), |e| {
            matches!(e, NetEvent::ModuleBlobReceived { .. })
        });
        let NetEvent::ModuleBlobReceived { data, module, .. } = rec else {
            unreachable!();
        };
        assert_eq!(module, "echo");
        assert_eq!(data.len(), payload.len());
        assert_eq!(data, payload);

        wait_event(&rx_a, Duration::from_secs(5), |e| {
            matches!(
                e,
                NetEvent::ModuleBlobFinished {
                    transfer_id,
                    outcome: NetBlobOutcome::Completed,
                    ..
                } if *transfer_id == tid
            )
        });

        // Cancellation from receiver side.
        let cancel_payload = vec![0xCDu8; 512 * 1024];
        let tid2 = na.start_module_blob(&fp_b, "echo", cancel_payload).unwrap();
        let inc = wait_event(&rx_b, Duration::from_secs(5), |e| {
            matches!(e, NetEvent::ModuleBlobIncoming { .. })
        });
        let NetEvent::ModuleBlobIncoming {
            transfer_id: rx_tid2,
            ..
        } = inc
        else {
            unreachable!();
        };
        nb.cancel_module_blob(rx_tid2, "no thanks").unwrap();
        wait_event(&rx_a, Duration::from_secs(5), |e| {
            matches!(
                e,
                NetEvent::ModuleBlobFinished {
                    transfer_id,
                    outcome: NetBlobOutcome::CancelledByPeer,
                    ..
                } if *transfer_id == tid2
            )
        });

        stop.store(true, Ordering::Release);
        let _ = proxy_thread.join();
        na.shutdown();
        nb.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }
}
