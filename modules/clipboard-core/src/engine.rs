//! OS-independent clipboard synchronization state machine.
//!
//! Coordinates `omniput-module-sdk` events (`FocusChanged`, `ConfigUpdated`,
//! `PeerPresence`, `MessageReceived`, `BlobReceived`, `BlobFinished`,
//! `ConnectionState`) with [`ClipboardBackend`] events without ever logging or
//! persisting clipboard contents.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use omniput_module_sdk::{
    BlobOutcome, ConnectionState, MAX_BLOB_BYTES, ModuleClient, ModuleConfigSection, ModuleError,
    ModuleEvent, ModuleHandle, ModuleNoticeSeverity, ModuleOptions,
};

use crate::backend::{
    BackendEvent, ClipboardBackend, FetchFailure, LocalClipboardData, OutboundOsOffer,
};
use crate::config::{
    CLIPBOARD_MODULE_NAME, CLIPBOARD_PROTOCOL_VERSION, ClipboardConfig, parse_and_validate_config,
    validate_config_section,
};
use crate::format::ClipboardFormat;
use crate::wire::{
    ClearPacket, ClipboardPacket, FetchOutcome, FetchPacket, FetchRefusal, FetchResponsePacket,
    OfferPacket,
};

/// Default bounded wait for lazy format fetches over the network.
pub const DEFAULT_FETCH_TIMEOUT: Duration = Duration::from_secs(15);

/// Logging sink that receives only non-content metadata (sizes, formats, seq, peer).
pub type LogSink = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Clone)]
struct CachedLocalSnapshot {
    generation: u64,
    seq: u64,
    data: Option<LocalClipboardData>,
    too_large: Option<(Option<ClipboardFormat>, u64)>,
    offered_to: HashSet<String>,
    secret_offered_to: HashSet<String>,
}

struct ActiveRemoteOffer {
    offer_id: u64,
    peer_fp: String,
    peer_name: String,
    seq: u64,
    formats: BTreeMap<ClipboardFormat, u64>,
    inline_payloads: BTreeMap<ClipboardFormat, Vec<u8>>,
}

struct PendingFetch {
    waiters: Vec<mpsc::Sender<Result<Vec<u8>, FetchFailure>>>,
    deadline: Instant,
}

/// Stateful OS-independent clipboard synchronization engine.
pub struct ClipboardEngine<B: ClipboardBackend> {
    handle: ModuleHandle,
    backend: B,
    config: ClipboardConfig,
    logger: LogSink,
    fetch_timeout: Duration,
    local_generation: u64,
    local_is_cleared: bool,
    next_local_seq: u64,
    next_offer_id: u64,
    cached_local: Option<CachedLocalSnapshot>,
    active_remote: Option<ActiveRemoteOffer>,
    last_seq_by_peer: HashMap<String, u64>,
    pending_fetches: HashMap<(String, u64, ClipboardFormat), PendingFetch>,
}

impl<B: ClipboardBackend> ClipboardEngine<B> {
    /// Creates a new clipboard engine using `DEFAULT_FETCH_TIMEOUT`.
    pub fn new(handle: ModuleHandle, backend: B, logger: LogSink) -> Self {
        Self::with_fetch_timeout(handle, backend, logger, DEFAULT_FETCH_TIMEOUT)
    }

    /// Creates a new clipboard engine with a custom lazy-fetch timeout.
    pub fn with_fetch_timeout(
        handle: ModuleHandle,
        backend: B,
        logger: LogSink,
        fetch_timeout: Duration,
    ) -> Self {
        Self {
            handle,
            backend,
            config: ClipboardConfig::default(),
            logger,
            fetch_timeout,
            local_generation: 0,
            local_is_cleared: true,
            next_local_seq: 0,
            next_offer_id: 0,
            cached_local: None,
            active_remote: None,
            last_seq_by_peer: HashMap::new(),
            pending_fetches: HashMap::new(),
        }
    }

    /// Returns the currently active validated clipboard configuration.
    #[must_use]
    pub const fn config(&self) -> &ClipboardConfig {
        &self.config
    }

    /// Processes a single event from `omniput-module-sdk`.
    pub fn handle_module_event(&mut self, event: ModuleEvent) {
        match event {
            ModuleEvent::ConnectionState(ConnectionState::Disconnected { reason }) => {
                self.log(&format!(
                    "clipboard: disconnected from omniput-core ({reason})"
                ));
                self.fail_all_pending_fetches(FetchFailure::Disconnected, "core_disconnected");
                self.last_seq_by_peer.clear();
                if let Some(c) = &mut self.cached_local {
                    c.offered_to.clear();
                    c.secret_offered_to.clear();
                }
            }
            ModuleEvent::ConnectionState(ConnectionState::Connected { local_name, .. }) => {
                self.log(&format!(
                    "clipboard: connected to omniput-core as `{local_name}`"
                ));
            }
            ModuleEvent::ConfigUpdated(sec) => {
                self.apply_config_update(&sec);
            }
            ModuleEvent::PeerPresence {
                peer,
                same_module_present,
            } => {
                if !peer.connected || !same_module_present {
                    self.last_seq_by_peer.remove(&peer.fingerprint);
                    if let Some(c) = &mut self.cached_local {
                        c.offered_to.remove(&peer.fingerprint);
                        c.secret_offered_to.remove(&peer.fingerprint);
                    }
                    let failure = if !peer.connected {
                        FetchFailure::PeerOffline
                    } else {
                        FetchFailure::PeerModuleAbsent
                    };
                    self.fail_peer_pending_fetches(&peer.fingerprint, failure);
                }
            }
            ModuleEvent::FocusChanged { from, to, .. } => {
                self.on_focus_changed(
                    &from.fingerprint,
                    from.is_local,
                    &to.fingerprint,
                    to.is_local,
                    &to.name,
                );
            }
            ModuleEvent::MessageReceived {
                peer_name,
                peer_fingerprint,
                payload,
            } => {
                self.on_packet_bytes(&peer_name, &peer_fingerprint, &payload);
            }
            ModuleEvent::BlobReceived {
                peer_name,
                peer_fingerprint,
                data,
                ..
            } => {
                self.on_packet_bytes(&peer_name, &peer_fingerprint, &data);
            }
            ModuleEvent::BlobFinished {
                peer_fingerprint,
                is_outbound,
                outcome,
                reason,
                ..
            } => {
                if !is_outbound && outcome != BlobOutcome::Completed {
                    let failure = map_blob_outcome_to_fetch_failure(outcome, &reason);
                    self.fail_peer_pending_fetches(&peer_fingerprint, failure);
                }
            }
            ModuleEvent::ValidateConfig {
                validation_id,
                config,
            } => {
                let errs = validate_config_section(&config);
                let _ = self.handle.reply_config_validation(validation_id, errs);
            }
            ModuleEvent::BlobIncoming { .. }
            | ModuleEvent::BlobProgress { .. }
            | ModuleEvent::OutputsChanged(_)
            | ModuleEvent::LayoutChanged(_)
            | ModuleEvent::DaemonStopping => {}
        }
    }

    /// Processes a single event from the OS [`ClipboardBackend`].
    ///
    /// Returns `Err(reason)` when the backend reports an unrecoverable fatal error.
    pub fn handle_backend_event(&mut self, event: BackendEvent) -> Result<(), String> {
        match event {
            BackendEvent::LocalSelectionChanged => {
                self.local_generation = self.local_generation.saturating_add(1);
                self.local_is_cleared = false;
                self.active_remote = None;
                self.propagate_secret_clear_if_needed();
                Ok(())
            }
            BackendEvent::LocalSelectionCleared => {
                self.local_generation = self.local_generation.saturating_add(1);
                self.local_is_cleared = true;
                self.active_remote = None;
                self.propagate_secret_clear_if_needed();
                Ok(())
            }
            BackendEvent::FetchFormat {
                offer_id,
                format,
                reply,
            } => {
                self.on_backend_fetch_format(offer_id, format, reply);
                Ok(())
            }
            BackendEvent::FatalError(reason) => Err(reason),
        }
    }

    /// Expires any lazy fetches whose deadline has passed.
    pub fn tick(&mut self, now: Instant) {
        let expired_keys: Vec<(String, u64, ClipboardFormat)> = self
            .pending_fetches
            .iter()
            .filter_map(|(k, v)| (now >= v.deadline).then_some(k.clone()))
            .collect();
        for key in expired_keys {
            if let Some(pf) = self.pending_fetches.remove(&key) {
                let (peer_fp, seq, format) = key;
                let msg = format!(
                    "clipboard fetch timed out (peer={peer_fp}, seq={seq}, format={format:?})"
                );
                self.log(&msg);
                let _ = self.handle.emit_notice(
                    "fetch_failed",
                    ModuleNoticeSeverity::Warning,
                    &peer_fp,
                    &format!("timed out fetching {format:?} (seq={seq})"),
                );
                for tx in pf.waiters {
                    let _ = tx.send(Err(FetchFailure::TimedOut));
                }
            }
        }
    }

    fn apply_config_update(&mut self, sec: &ModuleConfigSection) {
        match parse_and_validate_config(sec) {
            Ok(new_cfg) => {
                let prev = self.config.clone();
                if new_cfg != prev {
                    self.log(&format!(
                        "clipboard: config updated (enabled={}, max_bytes={}, inline_max_bytes={}, send_secrets={})",
                        new_cfg.enabled,
                        new_cfg.max_bytes,
                        new_cfg.inline_max_bytes,
                        new_cfg.send_secrets
                    ));
                }
                if !new_cfg.enabled && prev.enabled {
                    self.fail_all_pending_fetches(FetchFailure::Gone, "module_disabled");
                }
                if new_cfg.max_bytes != prev.max_bytes {
                    self.cached_local = None;
                } else if ((new_cfg.send_secrets && !prev.send_secrets)
                    || (new_cfg.enabled && !prev.enabled))
                    && let Some(c) = &mut self.cached_local
                {
                    c.offered_to.clear();
                }
                self.config = new_cfg;
            }
            Err(errs) => {
                for e in &errs {
                    self.log(&format!(
                        "clipboard: invalid config ({}: {}): {}; keeping previous config",
                        e.file_path, e.key_path, e.message
                    ));
                }
            }
        }
    }

    fn propagate_secret_clear_if_needed(&mut self) {
        let Some(prev) = self.cached_local.take() else {
            return;
        };
        let was_secret = prev.data.as_ref().is_some_and(|d| d.secret);
        if !was_secret || prev.secret_offered_to.is_empty() {
            return;
        }
        let pkt = ClipboardPacket::Clear(ClearPacket { seq: prev.seq });
        for peer_fp in &prev.secret_offered_to {
            if let Err(err) = self.send_packet(peer_fp, &pkt) {
                self.log(&format!(
                    "clipboard: failed to send Clear(seq={}) to {peer_fp}: {err}",
                    prev.seq
                ));
            } else {
                self.log(&format!(
                    "clipboard: sent Clear(seq={}) to {peer_fp} after secret cleared/replaced",
                    prev.seq
                ));
            }
        }
    }

    fn on_focus_changed(
        &mut self,
        _from_fp: &str,
        from_is_local: bool,
        to_fp: &str,
        to_is_local: bool,
        to_name: &str,
    ) {
        if !self.config.enabled {
            return;
        }
        // Offer ONLY when focus moves FROM this PC TO a peer.
        if !(from_is_local && !to_is_local) {
            return;
        }
        if !self
            .handle
            .peers_with_module()
            .iter()
            .any(|p| p.fingerprint == to_fp)
        {
            return;
        }

        let needs_read = self
            .cached_local
            .as_ref()
            .is_none_or(|c| c.generation != self.local_generation);

        if needs_read {
            if self.local_is_cleared {
                self.cached_local = Some(CachedLocalSnapshot {
                    generation: self.local_generation,
                    seq: self.next_local_seq,
                    data: None,
                    too_large: None,
                    offered_to: HashSet::new(),
                    secret_offered_to: HashSet::new(),
                });
                return;
            }
            match self.backend.read_local_selection(self.config.max_bytes) {
                Ok(Some(data)) if !data.formats.is_empty() => {
                    self.next_local_seq = self.next_local_seq.saturating_add(1);
                    self.cached_local = Some(CachedLocalSnapshot {
                        generation: self.local_generation,
                        seq: self.next_local_seq,
                        data: Some(data),
                        too_large: None,
                        offered_to: HashSet::new(),
                        secret_offered_to: HashSet::new(),
                    });
                }
                Ok(_) => {
                    self.cached_local = Some(CachedLocalSnapshot {
                        generation: self.local_generation,
                        seq: self.next_local_seq,
                        data: None,
                        too_large: None,
                        offered_to: HashSet::new(),
                        secret_offered_to: HashSet::new(),
                    });
                    return;
                }
                Err(err) => {
                    if let Some((format, size, max_bytes)) = err.too_large_details() {
                        let msg = format!(
                            "clipboard item too large to offer (format={format:?}, size={size} bytes, max_bytes={max_bytes} bytes)"
                        );
                        self.log(&msg);
                        let _ = self.handle.emit_notice(
                            "too_large",
                            ModuleNoticeSeverity::Warning,
                            to_fp,
                            &msg,
                        );
                        let mut offered_to = HashSet::new();
                        offered_to.insert(to_fp.to_string());
                        self.cached_local = Some(CachedLocalSnapshot {
                            generation: self.local_generation,
                            seq: self.next_local_seq,
                            data: None,
                            too_large: Some((format, size)),
                            offered_to,
                            secret_offered_to: HashSet::new(),
                        });
                    } else {
                        self.log(&format!("clipboard: failed to read local selection: {err}"));
                    }
                    return;
                }
            }
        }

        let Some(cached) = self.cached_local.as_mut() else {
            return;
        };
        if cached.offered_to.contains(to_fp) {
            return;
        }
        if let Some((fmt, size)) = cached.too_large {
            let msg = format!(
                "clipboard item too large to offer (format={fmt:?}, size={size} bytes, max_bytes={} bytes)",
                self.config.max_bytes
            );
            (self.logger)(&msg);
            let _ =
                self.handle
                    .emit_notice("too_large", ModuleNoticeSeverity::Warning, to_fp, &msg);
            cached.offered_to.insert(to_fp.to_string());
            return;
        }
        let Some(data) = cached.data.as_ref() else {
            return;
        };
        if data.secret && !self.config.send_secrets {
            self.log(&format!(
                "clipboard: skipping secret offer to `{to_name}` (send_secrets=false)"
            ));
            return;
        }

        let mut formats = Vec::with_capacity(data.formats.len());
        let mut inline_payloads = BTreeMap::new();
        for (&fmt, bytes) in &data.formats {
            let size = bytes.len() as u64;
            formats.push((fmt, size));
            if size <= self.config.inline_max_bytes {
                inline_payloads.insert(fmt, bytes.clone());
            }
        }

        let seq = cached.seq;
        let is_secret = data.secret;
        let pkt = ClipboardPacket::Offer(OfferPacket {
            seq,
            formats: formats.clone(),
            secret: is_secret,
            inline_payloads,
        });

        match self.send_packet(to_fp, &pkt) {
            Ok(()) => {
                self.log(&format!(
                    "clipboard: sent Offer(seq={seq}, peer=`{to_name}`, secret={is_secret}, formats={formats:?})"
                ));
                if let Some(c) = self.cached_local.as_mut() {
                    c.offered_to.insert(to_fp.to_string());
                    if is_secret {
                        c.secret_offered_to.insert(to_fp.to_string());
                    }
                }
            }
            Err(err) => {
                self.log(&format!(
                    "clipboard: failed to send Offer(seq={seq}) to `{to_name}`: {err}"
                ));
            }
        }
    }

    fn on_backend_fetch_format(
        &mut self,
        offer_id: u64,
        format: ClipboardFormat,
        reply: mpsc::Sender<Result<Vec<u8>, FetchFailure>>,
    ) {
        if !self.config.enabled {
            let _ = reply.send(Err(FetchFailure::Gone));
            return;
        }
        let Some(active) = &self.active_remote else {
            let _ = reply.send(Err(FetchFailure::Gone));
            return;
        };
        if active.offer_id != offer_id {
            let _ = reply.send(Err(FetchFailure::StaleSeq));
            return;
        }
        if let Some(inline) = active.inline_payloads.get(&format) {
            let _ = reply.send(Ok(inline.clone()));
            return;
        }
        let Some(&declared_size) = active.formats.get(&format) else {
            let _ = reply.send(Err(FetchFailure::Gone));
            return;
        };
        if declared_size > self.config.max_bytes {
            let msg = format!(
                "clipboard fetch refused: {format:?} size {declared_size} exceeds max_bytes ({})",
                self.config.max_bytes
            );
            self.log(&msg);
            let _ = self.handle.emit_notice(
                "fetch_failed",
                ModuleNoticeSeverity::Warning,
                &active.peer_fp,
                &msg,
            );
            let _ = reply.send(Err(FetchFailure::TooLarge));
            return;
        }

        let peer_fp = active.peer_fp.clone();
        let peer_name = active.peer_name.clone();
        let seq = active.seq;
        let peer_online_with_mod = self
            .handle
            .peers_with_module()
            .iter()
            .any(|p| p.fingerprint == peer_fp);
        if !peer_online_with_mod {
            let failure = if self
                .handle
                .peers()
                .iter()
                .any(|p| p.fingerprint == peer_fp && p.connected)
            {
                FetchFailure::PeerModuleAbsent
            } else {
                FetchFailure::PeerOffline
            };
            let msg = format!(
                "clipboard fetch failed for `{peer_name}` (seq={seq}, format={format:?}): {failure}"
            );
            self.log(&msg);
            let _ = self.handle.emit_notice(
                "fetch_failed",
                ModuleNoticeSeverity::Warning,
                &peer_fp,
                &msg,
            );
            let _ = reply.send(Err(failure));
            return;
        }

        let key = (peer_fp.clone(), seq, format);
        if let Some(existing) = self.pending_fetches.get_mut(&key) {
            existing.waiters.push(reply);
            return;
        }

        let pkt = ClipboardPacket::Fetch(FetchPacket { seq, format });
        match self.send_packet(&peer_fp, &pkt) {
            Ok(()) => {
                self.log(&format!(
                    "clipboard: sent Fetch(seq={seq}, format={format:?}) to `{peer_name}`"
                ));
                self.pending_fetches.insert(
                    key,
                    PendingFetch {
                        waiters: vec![reply],
                        deadline: Instant::now() + self.fetch_timeout,
                    },
                );
            }
            Err(err) => {
                let failure = map_module_error_to_fetch_failure(&err);
                let msg = format!(
                    "clipboard fetch send failed for `{peer_name}` (seq={seq}, format={format:?}): {failure}"
                );
                self.log(&msg);
                let _ = self.handle.emit_notice(
                    "fetch_failed",
                    ModuleNoticeSeverity::Warning,
                    &peer_fp,
                    &msg,
                );
                let _ = reply.send(Err(failure));
            }
        }
    }

    fn on_packet_bytes(&mut self, peer_name: &str, peer_fp: &str, bytes: &[u8]) {
        let pkt = match ClipboardPacket::decode(bytes) {
            Ok(p) => p,
            Err(err) => {
                self.log(&format!(
                    "clipboard: ignoring malformed packet from `{peer_name}` ({} bytes): {err}",
                    bytes.len()
                ));
                return;
            }
        };
        match pkt {
            ClipboardPacket::Offer(offer) => self.on_offer_received(peer_name, peer_fp, offer),
            ClipboardPacket::Fetch(fetch) => self.on_fetch_received(peer_name, peer_fp, fetch),
            ClipboardPacket::FetchResponse(resp) => {
                self.on_fetch_response_received(peer_name, peer_fp, resp);
            }
            ClipboardPacket::Clear(clr) => self.on_clear_received(peer_name, peer_fp, clr),
        }
    }

    fn on_offer_received(&mut self, peer_name: &str, peer_fp: &str, offer: OfferPacket) {
        if !self.config.enabled {
            return;
        }
        if let Some(&prev_seq) = self.last_seq_by_peer.get(peer_fp)
            && offer.seq <= prev_seq
        {
            self.log(&format!(
                "clipboard: ignoring stale Offer(seq={}) from `{peer_name}` (last_seq={prev_seq})",
                offer.seq
            ));
            return;
        }
        self.last_seq_by_peer.insert(peer_fp.to_string(), offer.seq);

        let mut accepted_formats = Vec::new();
        let mut accepted_map = BTreeMap::new();
        let mut oversized = None;
        for (fmt, size) in offer.formats {
            if size > self.config.max_bytes {
                oversized = Some((fmt, size));
            } else {
                accepted_formats.push((fmt, size));
                accepted_map.insert(fmt, size);
            }
        }
        if let Some((fmt, size)) = oversized {
            let msg = format!(
                "clipboard offer from `{peer_name}` format {fmt:?} too large ({size} > {} bytes)",
                self.config.max_bytes
            );
            self.log(&msg);
            let _ =
                self.handle
                    .emit_notice("too_large", ModuleNoticeSeverity::Warning, peer_fp, &msg);
        }
        if accepted_formats.is_empty() {
            return;
        }

        let mut inline_payloads = BTreeMap::new();
        for (fmt, bytes) in offer.inline_payloads {
            if accepted_map.contains_key(&fmt) && (bytes.len() as u64) <= self.config.max_bytes {
                inline_payloads.insert(fmt, bytes);
            }
        }

        self.fail_all_pending_fetches(FetchFailure::StaleSeq, "replaced_by_newer_offer");
        self.next_offer_id = self.next_offer_id.saturating_add(1);
        let offer_id = self.next_offer_id;

        let os_offer = OutboundOsOffer {
            offer_id,
            formats: accepted_formats.clone(),
            secret: offer.secret,
            inline_payloads: inline_payloads.clone(),
        };
        if let Err(err) = self.backend.set_remote_offer(os_offer) {
            self.log(&format!(
                "clipboard: backend failed to set Offer(seq={}) from `{peer_name}`: {err}",
                offer.seq
            ));
            return;
        }

        // Setting remote content replaces whatever was locally cached on this PC.
        self.cached_local = None;
        self.local_is_cleared = true;
        self.active_remote = Some(ActiveRemoteOffer {
            offer_id,
            peer_fp: peer_fp.to_string(),
            peer_name: peer_name.to_string(),
            seq: offer.seq,
            formats: accepted_map,
            inline_payloads,
        });
        self.log(&format!(
            "clipboard: applied Offer(seq={}, peer=`{peer_name}`, secret={}, formats={accepted_formats:?})",
            offer.seq, offer.secret
        ));
    }

    fn on_fetch_received(&mut self, peer_name: &str, peer_fp: &str, fetch: FetchPacket) {
        let outcome = if !self.config.enabled {
            FetchOutcome::Refused(FetchRefusal::Gone)
        } else if let Some(cached) = &self.cached_local {
            if cached.seq != fetch.seq {
                FetchOutcome::Refused(FetchRefusal::StaleSeq)
            } else if let Some(data) = &cached.data {
                if data.secret && !self.config.send_secrets {
                    FetchOutcome::Refused(FetchRefusal::Gone)
                } else if let Some(bytes) = data.formats.get(&fetch.format) {
                    if (bytes.len() as u64) > self.config.max_bytes {
                        FetchOutcome::Refused(FetchRefusal::TooLarge)
                    } else {
                        FetchOutcome::Data(bytes.clone())
                    }
                } else {
                    FetchOutcome::Refused(FetchRefusal::Gone)
                }
            } else if cached.too_large.is_some() {
                FetchOutcome::Refused(FetchRefusal::TooLarge)
            } else {
                FetchOutcome::Refused(FetchRefusal::Gone)
            }
        } else if self.next_local_seq > fetch.seq
            || (self.next_local_seq == fetch.seq && !self.local_is_cleared)
        {
            FetchOutcome::Refused(FetchRefusal::StaleSeq)
        } else {
            FetchOutcome::Refused(FetchRefusal::Gone)
        };

        let log_summary = match &outcome {
            FetchOutcome::Data(b) => format!("{} bytes", b.len()),
            FetchOutcome::Refused(r) => format!("refused({})", r.as_code()),
        };

        let mut pkt = ClipboardPacket::FetchResponse(FetchResponsePacket {
            seq: fetch.seq,
            format: fetch.format,
            outcome,
        });
        let mut encoded = pkt.encode();
        if encoded.len() > MAX_BLOB_BYTES {
            pkt = ClipboardPacket::FetchResponse(FetchResponsePacket {
                seq: fetch.seq,
                format: fetch.format,
                outcome: FetchOutcome::Refused(FetchRefusal::TooLarge),
            });
            encoded = pkt.encode();
        }

        if let Err(err) = self.send_encoded_packet(peer_fp, &encoded) {
            self.log(&format!(
                "clipboard: failed to send FetchResponse(seq={}, format={:?}) to `{peer_name}`: {err}",
                fetch.seq, fetch.format
            ));
        } else {
            self.log(&format!(
                "clipboard: served Fetch(seq={}, format={:?}) to `{peer_name}` -> {log_summary}",
                fetch.seq, fetch.format
            ));
        }
    }

    fn on_fetch_response_received(
        &mut self,
        peer_name: &str,
        peer_fp: &str,
        resp: FetchResponsePacket,
    ) {
        let key = (peer_fp.to_string(), resp.seq, resp.format);
        let Some(pf) = self.pending_fetches.remove(&key) else {
            self.log(&format!(
                "clipboard: ignoring unsolicited/stale FetchResponse(seq={}, format={:?}) from `{peer_name}`",
                resp.seq, resp.format
            ));
            return;
        };

        let result = match resp.outcome {
            FetchOutcome::Data(bytes) => {
                if (bytes.len() as u64) > self.config.max_bytes {
                    let msg = format!(
                        "fetched {:?} from `{peer_name}` exceeds max_bytes ({} > {})",
                        resp.format,
                        bytes.len(),
                        self.config.max_bytes
                    );
                    self.log(&msg);
                    let _ = self.handle.emit_notice(
                        "fetch_failed",
                        ModuleNoticeSeverity::Warning,
                        peer_fp,
                        &msg,
                    );
                    Err(FetchFailure::TooLarge)
                } else {
                    self.log(&format!(
                        "clipboard: received FetchResponse(seq={}, format={:?}, bytes={}) from `{peer_name}`",
                        resp.seq,
                        resp.format,
                        bytes.len()
                    ));
                    Ok(bytes)
                }
            }
            FetchOutcome::Refused(reason) => {
                let failure = match reason {
                    FetchRefusal::StaleSeq => FetchFailure::StaleSeq,
                    FetchRefusal::Gone => FetchFailure::Gone,
                    FetchRefusal::TooLarge => FetchFailure::TooLarge,
                };
                let msg = format!(
                    "clipboard fetch refused by `{peer_name}` (seq={}, format={:?}): {}",
                    resp.seq,
                    resp.format,
                    reason.description()
                );
                self.log(&msg);
                let _ = self.handle.emit_notice(
                    "fetch_failed",
                    ModuleNoticeSeverity::Warning,
                    peer_fp,
                    &msg,
                );
                Err(failure)
            }
        };

        for tx in pf.waiters {
            let _ = tx.send(result.clone());
        }
    }

    fn on_clear_received(&mut self, peer_name: &str, peer_fp: &str, clr: ClearPacket) {
        if !self.config.enabled {
            return;
        }
        let matches_active = self
            .active_remote
            .as_ref()
            .is_some_and(|a| a.peer_fp == peer_fp && a.seq == clr.seq);
        if !matches_active {
            self.log(&format!(
                "clipboard: ignoring Clear(seq={}) from `{peer_name}` (not active offer)",
                clr.seq
            ));
            return;
        }
        self.active_remote = None;
        self.fail_seq_pending_fetches(peer_fp, clr.seq, FetchFailure::Gone);
        if let Err(err) = self.backend.clear_remote_offer() {
            self.log(&format!(
                "clipboard: backend failed to clear remote offer(seq={}): {err}",
                clr.seq
            ));
        } else {
            self.log(&format!(
                "clipboard: cleared active secret offer(seq={}) from `{peer_name}`",
                clr.seq
            ));
        }
    }

    fn send_packet(&self, peer_fp: &str, pkt: &ClipboardPacket) -> Result<(), ModuleError> {
        let encoded = pkt.encode();
        self.send_encoded_packet(peer_fp, &encoded)
    }

    fn send_encoded_packet(&self, peer_fp: &str, encoded: &[u8]) -> Result<(), ModuleError> {
        if ClipboardPacket::fits_in_message(encoded) {
            self.handle.send_message(peer_fp, encoded)
        } else {
            self.handle.send_blob(peer_fp, encoded).map(|_| ())
        }
    }

    fn fail_all_pending_fetches(&mut self, failure: FetchFailure, reason_tag: &str) {
        if self.pending_fetches.is_empty() {
            return;
        }
        let drained: Vec<_> = self.pending_fetches.drain().collect();
        for ((peer_fp, seq, format), pf) in drained {
            let msg = format!(
                "clipboard fetch failed ({reason_tag}, seq={seq}, format={format:?}): {failure}"
            );
            self.log(&msg);
            let _ = self.handle.emit_notice(
                "fetch_failed",
                ModuleNoticeSeverity::Warning,
                &peer_fp,
                &msg,
            );
            for tx in pf.waiters {
                let _ = tx.send(Err(failure.clone()));
            }
        }
    }

    fn fail_peer_pending_fetches(&mut self, peer_fp: &str, failure: FetchFailure) {
        let keys: Vec<(String, u64, ClipboardFormat)> = self
            .pending_fetches
            .keys()
            .filter(|(fp, _, _)| fp == peer_fp)
            .cloned()
            .collect();
        for key in keys {
            if let Some(pf) = self.pending_fetches.remove(&key) {
                let (_, seq, format) = key;
                let msg = format!(
                    "clipboard fetch failed (peer={peer_fp}, seq={seq}, format={format:?}): {failure}"
                );
                self.log(&msg);
                let _ = self.handle.emit_notice(
                    "fetch_failed",
                    ModuleNoticeSeverity::Warning,
                    peer_fp,
                    &msg,
                );
                for tx in pf.waiters {
                    let _ = tx.send(Err(failure.clone()));
                }
            }
        }
    }

    fn fail_seq_pending_fetches(&mut self, peer_fp: &str, seq: u64, failure: FetchFailure) {
        let keys: Vec<(String, u64, ClipboardFormat)> = self
            .pending_fetches
            .keys()
            .filter(|(fp, s, _)| fp == peer_fp && *s == seq)
            .cloned()
            .collect();
        for key in keys {
            if let Some(pf) = self.pending_fetches.remove(&key) {
                let (_, s, format) = key;
                let msg = format!(
                    "clipboard fetch failed (peer={peer_fp}, seq={s}, format={format:?}): {failure}"
                );
                let _ = self.handle.emit_notice(
                    "fetch_failed",
                    ModuleNoticeSeverity::Warning,
                    peer_fp,
                    &msg,
                );
                for tx in pf.waiters {
                    let _ = tx.send(Err(failure.clone()));
                }
            }
        }
    }

    fn log(&self, line: &str) {
        (self.logger)(line);
    }
}

fn map_module_error_to_fetch_failure(err: &ModuleError) -> FetchFailure {
    match err {
        ModuleError::PeerOffline { .. } => FetchFailure::PeerOffline,
        ModuleError::PeerModuleAbsent { .. } => FetchFailure::PeerModuleAbsent,
        ModuleError::NotConnected | ModuleError::NotRegistered(_) => FetchFailure::Disconnected,
        ModuleError::PayloadTooLarge { .. } => FetchFailure::TooLarge,
        other => FetchFailure::ProtocolError(other.to_string()),
    }
}

fn map_blob_outcome_to_fetch_failure(outcome: BlobOutcome, reason: &str) -> FetchFailure {
    match outcome {
        BlobOutcome::PeerOffline => FetchFailure::PeerOffline,
        BlobOutcome::PeerModuleAbsent => FetchFailure::PeerModuleAbsent,
        BlobOutcome::TimedOut => FetchFailure::TimedOut,
        BlobOutcome::TooLarge => FetchFailure::TooLarge,
        BlobOutcome::CancelledLocal | BlobOutcome::CancelledByPeer => FetchFailure::Gone,
        BlobOutcome::Rejected | BlobOutcome::ProtocolError | BlobOutcome::Completed => {
            FetchFailure::ProtocolError(reason.to_string())
        }
    }
}

/// Builds [`ModuleOptions`] configured for `omniput-clipboard`.
#[must_use]
pub fn clipboard_module_options() -> ModuleOptions {
    ModuleOptions::new(CLIPBOARD_MODULE_NAME, CLIPBOARD_PROTOCOL_VERSION)
        .with_validator(validate_config_section)
}

/// Running background clipboard module instance (useful for both the binary
/// entrypoint and in-process integration tests).
pub struct ClipboardRunner {
    stop: Arc<AtomicBool>,
    handle: ModuleHandle,
    worker: Option<JoinHandle<Result<(), String>>>,
}

impl ClipboardRunner {
    /// Connects to `omniput-core` with `options` and spawns the clipboard engine loop.
    pub fn start<B: ClipboardBackend + Send + 'static>(
        options: ModuleOptions,
        backend: B,
        backend_events: mpsc::Receiver<BackendEvent>,
        logger: LogSink,
        fetch_timeout: Duration,
    ) -> Result<Self, ModuleError> {
        let stop = Arc::new(AtomicBool::new(false));
        let client = ModuleClient::connect_with_stop(options, Arc::clone(&stop))?;
        let handle = client.handle();
        let worker_stop = Arc::clone(&stop);
        let worker_handle = handle.clone();
        let worker = thread::Builder::new()
            .name("omniput-clipboard-engine".to_string())
            .spawn(move || {
                let mut engine = ClipboardEngine::with_fetch_timeout(
                    worker_handle,
                    backend,
                    logger,
                    fetch_timeout,
                );
                let mut client = client;
                let res = run_engine_loop(&mut engine, &client, &backend_events, &worker_stop);
                client.shutdown();
                res
            })
            .map_err(|err| ModuleError::Ipc(omniput_module_sdk::IpcError::Io(err)))?;
        Ok(Self {
            stop,
            handle,
            worker: Some(worker),
        })
    }

    /// Returns a cloneable [`ModuleHandle`].
    #[must_use]
    pub fn handle(&self) -> ModuleHandle {
        self.handle.clone()
    }

    /// Signals the runner to stop and joins its worker thread.
    pub fn shutdown(&mut self) -> Result<(), String> {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.worker.take() {
            match h.join() {
                Ok(res) => res,
                Err(_) => Err("clipboard engine thread panicked".to_string()),
            }
        } else {
            Ok(())
        }
    }

    /// Waits until the engine exits (for example on fatal backend error or stop signal).
    pub fn join(&mut self) -> Result<(), String> {
        if let Some(h) = self.worker.take() {
            match h.join() {
                Ok(res) => res,
                Err(_) => Err("clipboard engine thread panicked".to_string()),
            }
        } else {
            Ok(())
        }
    }
}

impl Drop for ClipboardRunner {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn drain_backend_events<B: ClipboardBackend>(
    engine: &mut ClipboardEngine<B>,
    backend_events: &mpsc::Receiver<BackendEvent>,
) -> Result<bool, String> {
    let mut progressed = false;
    loop {
        match backend_events.try_recv() {
            Ok(ev) => {
                progressed = true;
                engine.handle_backend_event(ev)?;
            }
            Err(mpsc::TryRecvError::Empty) => return Ok(progressed),
            Err(mpsc::TryRecvError::Disconnected) => {
                return Err("clipboard backend event channel closed".to_string());
            }
        }
    }
}

fn run_engine_loop<B: ClipboardBackend>(
    engine: &mut ClipboardEngine<B>,
    client: &ModuleClient,
    backend_events: &mpsc::Receiver<BackendEvent>,
    stop: &AtomicBool,
) -> Result<(), String> {
    while !stop.load(Ordering::Acquire) {
        let mut progressed = drain_backend_events(engine, backend_events)?;

        while let Ok(ev) = client.try_recv_event() {
            progressed = true;
            // Drain any pending backend events before handling module events so a
            // local copy or clear immediately preceding a focus/clear message is
            // never overtaken by IPC/network arrival.
            let _ = drain_backend_events(engine, backend_events)?;
            engine.handle_module_event(ev);
        }

        engine.tick(Instant::now());

        if !progressed {
            match client.recv_event_timeout(Duration::from_millis(15)) {
                Ok(ev) => {
                    let _ = drain_backend_events(engine, backend_events)?;
                    engine.handle_module_event(ev);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("module client event channel closed".to_string());
                }
            }
        }
    }
    Ok(())
}
