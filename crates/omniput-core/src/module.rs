//! Generic module registry, opaque config section delivery/validation,
//! presence helpers, and IPC/UDP blob transfer coordination for [`omniput-core`].
//!
//! Core never inspects or interprets module payloads and never logs payload
//! contents; it validates module names/sizes, enforces one live registration per
//! module name, streams blobs over IPC in bounded chunks, and relays messages
//! and blobs over `omniput-net` for the same module name on the target peer.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

use omniput_config::{
    UserConfig, UserConfigProvenance, ValueOrigin, is_core_config_key, parse_module_section_value,
    render_module_section_value,
};
use omniput_ipc::ClientHandle;
#[cfg(feature = "network")]
use omniput_net::{
    Fingerprint, ModuleDropReason, NetBlobOutcome, NetError, NetModuleInfo, NetNode,
};
#[cfg(feature = "network")]
use omniput_proto::ipc_wire::ipc::{
    ModuleBlobFinishedEvent, ModuleBlobIncomingEvent, ModuleBlobOutcome, ModuleBlobProgressEvent,
    ModuleBlobReceiveChunkEvent, ModuleInfo, ModulePresenceChangedEvent, ModuleStartBlobResponse,
};
use omniput_proto::ipc_wire::ipc::{
    self, CheckModuleConfigsResponse, ConfigValueSource, DaemonResponse, ErrorCode, ErrorResponse,
    IpcEvent, ModuleConfigError, ModuleConfigLayer, ModuleConfigSection, ModuleConfigUpdatedEvent,
    ModuleNoticeEvent, ModuleNoticeSeverity, ModulePeerInfo, ModuleStatusInfo,
    ModuleValidateConfigEvent, ModuleValidationReport, RegisterModuleResponse, daemon_response,
    ipc_event,
};
#[cfg(feature = "network")]
use omniput_proto::{IPC_BLOB_CHUNK_BYTES, MAX_MODULE_MESSAGE_BYTES};
use omniput_proto::{MAX_BLOB_BYTES, validate_module_name};

/// Maximum total bytes buffered concurrently across in-flight IPC blob uploads
/// waiting for final chunk delivery before handing off to `omniput-net`.
#[cfg(feature = "network")]
const MAX_STAGED_IPC_BLOB_BYTES: usize = 128 * 1024 * 1024;
/// Maximum concurrent in-flight IPC blob uploads accepted from modules.
#[cfg(feature = "network")]
const MAX_STAGED_IPC_BLOBS: usize = 8;
/// How long `check_module_configs` waits for registered modules to reply.
pub(crate) const MODULE_CONFIG_VALIDATE_TIMEOUT: Duration = Duration::from_secs(3);

/// Rich error payload returned from module operations on `ControlLoop`.
pub(crate) struct ModuleOpError {
    pub(crate) code: ErrorCode,
    pub(crate) message: String,
    pub(crate) query: String,
    pub(crate) path: String,
}

impl ModuleOpError {
    fn simple(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            query: String::new(),
            path: String::new(),
        }
    }
}

type SectionSignature = (bool, String, Vec<(i32, String, String)>);

/// State of a single live local module registered over IPC.
pub(crate) struct RegisteredModule {
    pub(crate) name: String,
    pub(crate) protocol_version: u32,
    #[cfg(feature = "network")]
    pub(crate) max_blob_bytes: u64,
    pub(crate) client: ClientHandle,
    pub(crate) config_generation: u64,
    pub(crate) last_delivered_sig: Option<SectionSignature>,
    pub(crate) config_errors: Vec<ModuleConfigError>,
}

#[cfg(feature = "network")]
struct StagedOutboundBlob {
    module_name: String,
    peer_fp: Fingerprint,
    total_bytes: u64,
    next_offset: u64,
    data: Vec<u8>,
}

#[cfg(feature = "network")]
struct ActiveInboundBlob {
    ipc_id: u64,
    module_name: String,
}

struct PendingConfigCheck {
    validation_id: u64,
    client: ClientHandle,
    request_id: u64,
    deadline: Instant,
    remaining_modules: HashSet<String>,
    reports: BTreeMap<String, Vec<ModuleConfigError>>,
    unclaimed_sections: Vec<String>,
}

/// Core's live module registry and IPC/net transfer mapping table.
pub(crate) struct ModuleRegistry {
    pub(crate) modules: BTreeMap<String, RegisteredModule>,
    by_client_id: HashMap<u64, String>,
    #[cfg(feature = "network")]
    next_ipc_transfer_id: u64,
    next_validation_id: u64,
    #[cfg(feature = "network")]
    staged_outbound: HashMap<u64, StagedOutboundBlob>,
    #[cfg(feature = "network")]
    outbound_ipc_to_net: HashMap<u64, u64>,
    #[cfg(feature = "network")]
    outbound_net_to_ipc: HashMap<u64, (u64, String)>,
    #[cfg(feature = "network")]
    inbound_net: HashMap<u64, ActiveInboundBlob>,
    #[cfg(feature = "network")]
    inbound_ipc_to_net: HashMap<u64, u64>,
    pending_checks: Vec<PendingConfigCheck>,
}

impl Default for ModuleRegistry {
    fn default() -> Self {
        Self {
            modules: BTreeMap::new(),
            by_client_id: HashMap::new(),
            #[cfg(feature = "network")]
            next_ipc_transfer_id: 1,
            next_validation_id: 1,
            #[cfg(feature = "network")]
            staged_outbound: HashMap::new(),
            #[cfg(feature = "network")]
            outbound_ipc_to_net: HashMap::new(),
            #[cfg(feature = "network")]
            outbound_net_to_ipc: HashMap::new(),
            #[cfg(feature = "network")]
            inbound_net: HashMap::new(),
            #[cfg(feature = "network")]
            inbound_ipc_to_net: HashMap::new(),
            pending_checks: Vec::new(),
        }
    }
}

impl ModuleRegistry {
    #[cfg(feature = "network")]
    fn alloc_transfer_id(&mut self) -> u64 {
        let id = self.next_ipc_transfer_id;
        self.next_ipc_transfer_id = self.next_ipc_transfer_id.wrapping_add(1).max(1);
        id
    }

    fn alloc_validation_id(&mut self) -> u64 {
        let id = self.next_validation_id;
        self.next_validation_id = self.next_validation_id.wrapping_add(1).max(1);
        id
    }

    /// Returns whether a live module with `name` is currently registered.
    pub(crate) fn is_registered(&self, name: &str) -> bool {
        self.modules.contains_key(name)
    }

    /// Returns all registered module [`ClientHandle`]s for broadcasting shared IPC events.
    pub(crate) fn clients(&self) -> impl Iterator<Item = &ClientHandle> {
        self.modules.values().map(|m| &m.client)
    }

    /// Returns local modules formatted for `omniput-net` presence sync.
    #[cfg(feature = "network")]
    pub(crate) fn net_module_infos(&self) -> Vec<NetModuleInfo> {
        self.modules
            .values()
            .map(|m| NetModuleInfo {
                name: m.name.clone(),
                protocol_version: m.protocol_version,
            })
            .collect()
    }

    /// Returns local modules and their current config validation errors for `StatusResponse`.
    pub(crate) fn status_infos(
        &self,
        cfg: &UserConfig,
        provenance: &UserConfigProvenance,
    ) -> Vec<ModuleStatusInfo> {
        self.modules
            .values()
            .map(|m| ModuleStatusInfo {
                name: m.name.clone(),
                protocol_version: m.protocol_version,
                config_errors: m.config_errors.clone(),
                config: Some(build_module_config_section(&m.name, cfg, provenance)),
            })
            .collect()
    }

    /// Validates a module name and ensures it does not collide with reserved core keys.
    pub(crate) fn validate_name(name: &str) -> Result<(), ModuleOpError> {
        if let Err(err) = validate_module_name(name) {
            return Err(ModuleOpError {
                code: ErrorCode::ModuleInvalidName,
                message: err.to_string(),
                query: name.to_string(),
                path: String::new(),
            });
        }
        if is_core_config_key(name) {
            return Err(ModuleOpError {
                code: ErrorCode::ModuleInvalidName,
                message: format!("module name `{name}` collides with a reserved core config key"),
                query: name.to_string(),
                path: String::new(),
            });
        }
        Ok(())
    }

    /// Registers a module connection if the name is valid and unclaimed.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn register(
        &mut self,
        client: &ClientHandle,
        name: String,
        protocol_version: u32,
        requested_max_blob_bytes: u64,
        local_name: &str,
        local_fingerprint_hex: &str,
        focus: ipc::FocusState,
        peers: Vec<ModulePeerInfo>,
        outputs: Vec<ipc::PcOutputs>,
        layout: Vec<ipc::LayoutPc>,
        cfg: &UserConfig,
        provenance: &UserConfigProvenance,
    ) -> Result<RegisterModuleResponse, ModuleOpError> {
        Self::validate_name(&name)?;
        if self.modules.contains_key(&name) {
            return Err(ModuleOpError {
                code: ErrorCode::ModuleAlreadyRegistered,
                message: format!("a module named `{name}` is already registered on this daemon"),
                query: name,
                path: String::new(),
            });
        }
        if let Some(existing) = self.by_client_id.get(&client.id()) {
            return Err(ModuleOpError {
                code: ErrorCode::ModuleAlreadyRegistered,
                message: format!("IPC connection already registered module `{existing}`"),
                query: existing.clone(),
                path: String::new(),
            });
        }

        let _max_blob_bytes = if requested_max_blob_bytes == 0 {
            MAX_BLOB_BYTES as u64
        } else {
            requested_max_blob_bytes.min(MAX_BLOB_BYTES as u64)
        };
        let section = build_module_config_section(&name, cfg, provenance);
        let sig = section_signature(&section);

        let reg = RegisteredModule {
            name: name.clone(),
            protocol_version,
            #[cfg(feature = "network")]
            max_blob_bytes: _max_blob_bytes,
            client: client.clone(),
            config_generation: 1,
            last_delivered_sig: Some(sig),
            config_errors: Vec::new(),
        };
        self.by_client_id.insert(client.id(), name.clone());
        self.modules.insert(name, reg);

        Ok(RegisterModuleResponse {
            local_name: local_name.to_string(),
            local_fingerprint: local_fingerprint_hex.to_string(),
            focus: Some(focus),
            peers,
            config_generation: 1,
            config: Some(section),
            outputs,
            layout,
        })
    }

    /// Cleans up a disconnected IPC client in local-only mode (no network blob
    /// transfers exist).
    #[cfg(not(feature = "network"))]
    pub(crate) fn unregister_by_client_id_local(&mut self, client_id: u64) -> Option<String> {
        let name = self.by_client_id.remove(&client_id)?;
        self.modules.remove(&name);
        self.finish_checks_for_disconnected_module(&name);
        Some(name)
    }

    /// Cleans up a disconnected IPC client if it was a registered module.
    /// Returns the removed module name when one was registered on this client.
    #[cfg(feature = "network")]
    pub(crate) fn unregister_by_client_id(
        &mut self,
        client_id: u64,
        net_node: &NetNode,
    ) -> Option<String> {
        let name = self.by_client_id.remove(&client_id)?;
        self.modules.remove(&name);

        self.staged_outbound.retain(|_, b| b.module_name != name);

        let out_net_ids: Vec<u64> = self
            .outbound_net_to_ipc
            .iter()
            .filter_map(|(&net_id, (_, m))| (*m == name).then_some(net_id))
            .collect();
        for net_id in out_net_ids {
            if let Some((ipc_id, _)) = self.outbound_net_to_ipc.remove(&net_id) {
                self.outbound_ipc_to_net.remove(&ipc_id);
            }
            let _ = net_node.cancel_module_blob(net_id, "local module disconnected");
        }

        let in_net_ids: Vec<u64> = self
            .inbound_net
            .iter()
            .filter_map(|(&net_id, b)| (b.module_name == name).then_some(net_id))
            .collect();
        for net_id in in_net_ids {
            if let Some(b) = self.inbound_net.remove(&net_id) {
                self.inbound_ipc_to_net.remove(&b.ipc_id);
            }
            let _ = net_node.cancel_module_blob(net_id, "local module disconnected");
        }

        self.finish_checks_for_disconnected_module(&name);
        Some(name)
    }

    fn finish_checks_for_disconnected_module(&mut self, name: &str) {
        let mut completed_idx = Vec::new();
        for (idx, chk) in self.pending_checks.iter_mut().enumerate() {
            if chk.remaining_modules.remove(name) {
                chk.reports.insert(
                    name.to_string(),
                    vec![ModuleConfigError {
                        file_path: String::new(),
                        key_path: String::new(),
                        message: format!("module `{name}` disconnected during validation"),
                    }],
                );
                if chk.remaining_modules.is_empty() {
                    completed_idx.push(idx);
                }
            }
        }
        for idx in completed_idx.into_iter().rev() {
            let chk = self.pending_checks.remove(idx);
            send_validation_response(chk);
        }
    }

    /// Re-delivers updated config sections to every registered module whose section changed.
    pub(crate) fn deliver_config_updates(
        &mut self,
        cfg: &UserConfig,
        provenance: &UserConfigProvenance,
    ) {
        for (name, reg) in &mut self.modules {
            let section = build_module_config_section(name, cfg, provenance);
            let sig = section_signature(&section);
            if reg.last_delivered_sig.as_ref() == Some(&sig) {
                continue;
            }
            reg.config_generation += 1;
            reg.last_delivered_sig = Some(sig);
            reg.config_errors.clear();
            let generation = reg.config_generation;
            reg.client.send_event(&IpcEvent {
                kind: Some(ipc_event::Kind::ModuleConfigUpdated(
                    ModuleConfigUpdatedEvent {
                        generation,
                        config: Some(section),
                    },
                )),
            });
        }
    }

    /// Records self-reported config validation errors from a registered module.
    pub(crate) fn report_config_errors(
        &mut self,
        client_id: u64,
        generation: u64,
        errors: Vec<ModuleConfigError>,
    ) -> Result<(), ModuleOpError> {
        let Some(name) = self.by_client_id.get(&client_id).cloned() else {
            return Err(ModuleOpError::simple(
                ErrorCode::ModuleNotRegistered,
                "IPC client has not registered a module",
            ));
        };
        if let Some(reg) = self.modules.get_mut(&name)
            && generation >= reg.config_generation
        {
            reg.config_errors = errors;
        }
        Ok(())
    }

    /// Starts an interactive validation request (from `omniput config check`)
    /// across the provided candidate module sections.
    pub(crate) fn start_config_check(
        &mut self,
        client: &ClientHandle,
        request_id: u64,
        sections: Vec<ModuleConfigSection>,
        now: Instant,
    ) {
        let validation_id = self.alloc_validation_id();
        let mut remaining_modules = HashSet::new();
        let mut reports: BTreeMap<String, Vec<ModuleConfigError>> = BTreeMap::new();
        let mut unclaimed_sections = Vec::new();
        let mut dispatch: Vec<(ClientHandle, ModuleConfigSection)> = Vec::new();

        for sec in sections {
            if let Err(err) = Self::validate_name(&sec.module_name) {
                reports.insert(
                    sec.module_name,
                    vec![ModuleConfigError {
                        file_path: String::new(),
                        key_path: String::new(),
                        message: err.message,
                    }],
                );
                continue;
            }
            if sec.present
                && !sec.merged_ctmt.trim().is_empty()
                && let Err(err) = parse_module_section_value(&sec.module_name, &sec.merged_ctmt)
            {
                reports.insert(
                    sec.module_name,
                    vec![ModuleConfigError {
                        file_path: String::new(),
                        key_path: String::new(),
                        message: format!("invalid module cotomet section: {err}"),
                    }],
                );
                continue;
            }
            if let Some(reg) = self.modules.get(&sec.module_name) {
                if remaining_modules.insert(sec.module_name.clone()) {
                    dispatch.push((reg.client.clone(), sec));
                }
            } else if sec.present {
                unclaimed_sections.push(sec.module_name);
            }
        }

        if remaining_modules.is_empty() {
            let mut report_list: Vec<ModuleValidationReport> = reports
                .into_iter()
                .map(|(module_name, errors)| ModuleValidationReport {
                    module_name,
                    errors,
                })
                .collect();
            report_list.sort_by(|a, b| a.module_name.cmp(&b.module_name));
            unclaimed_sections.sort();
            unclaimed_sections.dedup();
            client.send_response(DaemonResponse {
                request_id,
                result: Some(daemon_response::Result::CheckModuleConfigs(
                    CheckModuleConfigsResponse {
                        reports: report_list,
                        unclaimed_sections,
                    },
                )),
            });
            return;
        }

        for (mod_client, sec) in dispatch {
            mod_client.send_event(&IpcEvent {
                kind: Some(ipc_event::Kind::ModuleValidateConfig(
                    ModuleValidateConfigEvent {
                        validation_id,
                        config: Some(sec),
                    },
                )),
            });
        }

        self.pending_checks.push(PendingConfigCheck {
            validation_id,
            client: client.clone(),
            request_id,
            deadline: now + MODULE_CONFIG_VALIDATE_TIMEOUT,
            remaining_modules,
            reports,
            unclaimed_sections,
        });
    }

    /// Handles `ReplyModuleConfigValidationRequest` from a registered module.
    pub(crate) fn reply_config_validation(
        &mut self,
        client_id: u64,
        validation_id: u64,
        errors: Vec<ModuleConfigError>,
    ) -> Result<(), ModuleOpError> {
        let Some(name) = self.by_client_id.get(&client_id).cloned() else {
            return Err(ModuleOpError::simple(
                ErrorCode::ModuleNotRegistered,
                "IPC client has not registered a module",
            ));
        };
        if let Some(pos) = self
            .pending_checks
            .iter()
            .position(|c| c.validation_id == validation_id)
        {
            let chk = &mut self.pending_checks[pos];
            if chk.remaining_modules.remove(&name) {
                if !errors.is_empty() {
                    chk.reports.insert(name, errors);
                }
                if chk.remaining_modules.is_empty() {
                    let done = self.pending_checks.remove(pos);
                    send_validation_response(done);
                }
            }
        }
        Ok(())
    }

    /// Returns the shortest remaining duration until a pending config validation check times out.
    pub(crate) fn next_check_remaining(&self, now: Instant) -> Option<Duration> {
        self.pending_checks
            .iter()
            .map(|c| c.deadline.saturating_duration_since(now))
            .min()
    }

    /// Flushes any timed-out pending `CheckModuleConfigsRequest`s and returns the
    /// earliest remaining deadline, if any.
    pub(crate) fn drive_check_timeouts(&mut self, now: Instant) -> Option<Duration> {
        let mut done_indices = Vec::new();
        for (idx, chk) in self.pending_checks.iter().enumerate() {
            if now >= chk.deadline {
                done_indices.push(idx);
            }
        }
        for idx in done_indices.into_iter().rev() {
            let mut chk = self.pending_checks.remove(idx);
            for pending_mod in chk.remaining_modules.drain() {
                chk.reports.insert(
                    pending_mod.clone(),
                    vec![ModuleConfigError {
                        file_path: String::new(),
                        key_path: String::new(),
                        message: format!(
                            "module `{pending_mod}` did not respond to config validation in time"
                        ),
                    }],
                );
            }
            send_validation_response(chk);
        }
        self.next_check_remaining(now)
    }

    /// Builds an IPC-visible [`ModuleNoticeEvent`] for a registered module.
    pub(crate) fn build_notice_event(
        &self,
        client_id: u64,
        event_kind: &str,
        severity: i32,
        peer_fingerprint: &str,
        reason: &str,
        resolve_peer: impl Fn(&str) -> Result<(String, String), ModuleOpError>,
    ) -> Result<IpcEvent, ModuleOpError> {
        let Some(module_name) = self.by_client_id.get(&client_id).cloned() else {
            return Err(ModuleOpError::simple(
                ErrorCode::ModuleNotRegistered,
                "IPC client has not registered a module",
            ));
        };
        let kind_trimmed = event_kind.trim();
        if kind_trimmed.is_empty() || kind_trimmed.len() > 64 {
            return Err(ModuleOpError::simple(
                ErrorCode::Unspecified,
                "module event_kind must be 1..=64 bytes",
            ));
        }
        let reason_bounded: String = reason.chars().take(512).collect();
        let (peer_name, norm_fp) = if peer_fingerprint.is_empty() {
            (String::new(), String::new())
        } else {
            resolve_peer(peer_fingerprint)?
        };
        let sev = match ModuleNoticeSeverity::try_from(severity) {
            Ok(ModuleNoticeSeverity::Info) => ModuleNoticeSeverity::Info,
            Ok(ModuleNoticeSeverity::Warning) => ModuleNoticeSeverity::Warning,
            Ok(ModuleNoticeSeverity::Error) => ModuleNoticeSeverity::Error,
            _ => ModuleNoticeSeverity::Info,
        };
        Ok(IpcEvent {
            kind: Some(ipc_event::Kind::ModuleNotice(ModuleNoticeEvent {
                module_name,
                event_kind: kind_trimmed.to_string(),
                severity: sev as i32,
                peer_name,
                peer_fingerprint: norm_fp,
                reason: reason_bounded,
            })),
        })
    }
}

#[cfg(feature = "network")]
impl ModuleRegistry {
    /// Relays a small reliable message from a registered module to a peer.
    pub(crate) fn handle_send_message(
        &self,
        client_id: u64,
        peer_fingerprint: &str,
        payload: Vec<u8>,
        net_node: &NetNode,
    ) -> Result<(), ModuleOpError> {
        let Some(module_name) = self.by_client_id.get(&client_id) else {
            return Err(ModuleOpError::simple(
                ErrorCode::ModuleNotRegistered,
                "IPC client has not registered a module",
            ));
        };
        if payload.len() > MAX_MODULE_MESSAGE_BYTES {
            return Err(ModuleOpError::simple(
                ErrorCode::ModulePayloadTooLarge,
                format!(
                    "module message exceeds maximum of {} bytes",
                    MAX_MODULE_MESSAGE_BYTES
                ),
            ));
        }
        let peer_fp = decode_peer_fp(peer_fingerprint)?;
        net_node
            .send_module_message(&peer_fp, module_name, payload)
            .map_err(|err| map_net_error(err, module_name))
    }

    /// Starts an outbound blob transfer over IPC; returns the IPC `transfer_id`.
    pub(crate) fn handle_start_blob(
        &mut self,
        client_id: u64,
        peer_fingerprint: &str,
        total_bytes: u64,
        net_node: &NetNode,
    ) -> Result<ModuleStartBlobResponse, ModuleOpError> {
        let Some(module_name) = self.by_client_id.get(&client_id).cloned() else {
            return Err(ModuleOpError::simple(
                ErrorCode::ModuleNotRegistered,
                "IPC client has not registered a module",
            ));
        };
        let peer_fp = decode_peer_fp(peer_fingerprint)?;
        if total_bytes > MAX_BLOB_BYTES as u64 {
            return Err(ModuleOpError::simple(
                ErrorCode::ModulePayloadTooLarge,
                format!("blob size exceeds core maximum of {} bytes", MAX_BLOB_BYTES),
            ));
        }
        let total_usize = usize::try_from(total_bytes).map_err(|_| {
            ModuleOpError::simple(
                ErrorCode::ModulePayloadTooLarge,
                "blob size overflows usize",
            )
        })?;
        let peer_hex = peer_fp.to_hex();
        if !net_node.is_peer_connected(&peer_fp) {
            return Err(ModuleOpError {
                code: ErrorCode::ModulePeerOffline,
                message: format!("peer {peer_hex} is offline"),
                query: peer_hex,
                path: String::new(),
            });
        }
        if !net_node.is_peer_module_present(&peer_fp, &module_name) {
            return Err(ModuleOpError {
                code: ErrorCode::ModulePeerAbsent,
                message: format!("module `{module_name}` is not running on peer {peer_hex}"),
                query: peer_hex,
                path: module_name,
            });
        }

        let ipc_id = self.alloc_transfer_id();
        if total_usize == 0 {
            let net_id = net_node
                .start_module_blob(&peer_fp, &module_name, Vec::new())
                .map_err(|err| map_net_error(err, &module_name))?;
            self.outbound_ipc_to_net.insert(ipc_id, net_id);
            self.outbound_net_to_ipc
                .insert(net_id, (ipc_id, module_name));
            return Ok(ModuleStartBlobResponse {
                transfer_id: ipc_id,
            });
        }

        if self.staged_outbound.len() >= MAX_STAGED_IPC_BLOBS {
            return Err(ModuleOpError::simple(
                ErrorCode::ModuleBusy,
                "too many concurrent staged module blob uploads",
            ));
        }
        let current_staged_bytes: usize = self
            .staged_outbound
            .values()
            .map(|b| b.data.capacity())
            .sum();
        if current_staged_bytes.saturating_add(total_usize) > MAX_STAGED_IPC_BLOB_BYTES {
            return Err(ModuleOpError::simple(
                ErrorCode::ModuleBusy,
                "core IPC blob staging memory budget exceeded",
            ));
        }

        self.staged_outbound.insert(
            ipc_id,
            StagedOutboundBlob {
                module_name,
                peer_fp,
                total_bytes,
                next_offset: 0,
                data: Vec::with_capacity(total_usize),
            },
        );
        Ok(ModuleStartBlobResponse {
            transfer_id: ipc_id,
        })
    }

    /// Appends a streamed chunk to a staged outbound IPC blob, initiating the
    /// `omniput-net` blob transfer once all bytes have arrived.
    pub(crate) fn handle_send_blob_chunk(
        &mut self,
        client_id: u64,
        transfer_id: u64,
        offset: u64,
        data: &[u8],
        net_node: &NetNode,
        peer_name_lookup: impl Fn(&Fingerprint) -> String,
    ) -> Result<(), ModuleOpError> {
        let Some(caller_module) = self.by_client_id.get(&client_id).cloned() else {
            return Err(ModuleOpError::simple(
                ErrorCode::ModuleNotRegistered,
                "IPC client has not registered a module",
            ));
        };
        let Some(staged) = self.staged_outbound.get_mut(&transfer_id) else {
            return Err(ModuleOpError::simple(
                ErrorCode::ModuleTransferNotFound,
                format!("unknown or already started blob transfer {transfer_id}"),
            ));
        };
        if staged.module_name != caller_module {
            return Err(ModuleOpError::simple(
                ErrorCode::ModuleTransferNotFound,
                format!("blob transfer {transfer_id} belongs to another module"),
            ));
        }
        if offset != staged.next_offset {
            return Err(ModuleOpError::simple(
                ErrorCode::ModulePayloadTooLarge,
                format!(
                    "out-of-order blob chunk offset {offset} (expected {})",
                    staged.next_offset
                ),
            ));
        }
        let next_end = offset
            .checked_add(data.len() as u64)
            .filter(|&end| end <= staged.total_bytes)
            .ok_or_else(|| {
                ModuleOpError::simple(
                    ErrorCode::ModulePayloadTooLarge,
                    "blob chunk exceeds declared total_bytes",
                )
            })?;
        staged.data.extend_from_slice(data);
        staged.next_offset = next_end;

        if staged.next_offset == staged.total_bytes {
            let completed = self.staged_outbound.remove(&transfer_id).unwrap();
            match net_node.start_module_blob(
                &completed.peer_fp,
                &completed.module_name,
                completed.data,
            ) {
                Ok(net_id) => {
                    self.outbound_ipc_to_net.insert(transfer_id, net_id);
                    self.outbound_net_to_ipc
                        .insert(net_id, (transfer_id, completed.module_name));
                }
                Err(err) => {
                    let (outcome, reason) = match err {
                        NetError::NotConnected(_) => {
                            (ModuleBlobOutcome::PeerOffline, err.to_string())
                        }
                        NetError::ModulePeerAbsent { .. } => {
                            (ModuleBlobOutcome::PeerModuleAbsent, err.to_string())
                        }
                        NetError::ModulePayloadTooLarge { .. } => {
                            (ModuleBlobOutcome::TooLarge, err.to_string())
                        }
                        NetError::ModuleQueueFull { .. } | NetError::ModuleBusy(_) => {
                            (ModuleBlobOutcome::Rejected, err.to_string())
                        }
                        other => (ModuleBlobOutcome::ProtocolError, other.to_string()),
                    };
                    if let Some(reg) = self.modules.get(&completed.module_name) {
                        reg.client.send_event(&IpcEvent {
                            kind: Some(ipc_event::Kind::ModuleBlobFinished(
                                ModuleBlobFinishedEvent {
                                    transfer_id,
                                    module_name: completed.module_name,
                                    peer_name: peer_name_lookup(&completed.peer_fp),
                                    peer_fingerprint: completed.peer_fp.to_hex(),
                                    is_outbound: true,
                                    outcome: outcome as i32,
                                    reason,
                                },
                            )),
                        });
                    }
                }
            }
        }
        Ok(())
    }

    /// Cancels a staged outbound, active outbound, or active inbound blob transfer.
    pub(crate) fn handle_cancel_blob(
        &mut self,
        client_id: u64,
        transfer_id: u64,
        reason: &str,
        net_node: &NetNode,
        peer_name_lookup: impl Fn(&Fingerprint) -> String,
    ) -> Result<(), ModuleOpError> {
        let Some(caller_module) = self.by_client_id.get(&client_id).cloned() else {
            return Err(ModuleOpError::simple(
                ErrorCode::ModuleNotRegistered,
                "IPC client has not registered a module",
            ));
        };

        if let Some(staged) = self.staged_outbound.get(&transfer_id) {
            if staged.module_name != caller_module {
                return Err(ModuleOpError::simple(
                    ErrorCode::ModuleTransferNotFound,
                    format!("blob transfer {transfer_id} belongs to another module"),
                ));
            }
            let staged = self.staged_outbound.remove(&transfer_id).unwrap();
            if let Some(reg) = self.modules.get(&staged.module_name) {
                reg.client.send_event(&IpcEvent {
                    kind: Some(ipc_event::Kind::ModuleBlobFinished(
                        ModuleBlobFinishedEvent {
                            transfer_id,
                            module_name: staged.module_name,
                            peer_name: peer_name_lookup(&staged.peer_fp),
                            peer_fingerprint: staged.peer_fp.to_hex(),
                            is_outbound: true,
                            outcome: ModuleBlobOutcome::CancelledLocal as i32,
                            reason: reason.to_string(),
                        },
                    )),
                });
            }
            return Ok(());
        }

        if let Some(&net_id) = self.outbound_ipc_to_net.get(&transfer_id) {
            if let Some((_, mod_name)) = self.outbound_net_to_ipc.get(&net_id)
                && *mod_name != caller_module
            {
                return Err(ModuleOpError::simple(
                    ErrorCode::ModuleTransferNotFound,
                    format!("blob transfer {transfer_id} belongs to another module"),
                ));
            }
            return net_node
                .cancel_module_blob(net_id, reason)
                .map_err(|err| map_net_error(err, &caller_module));
        }

        if let Some(&net_id) = self.inbound_ipc_to_net.get(&transfer_id) {
            if let Some(b) = self.inbound_net.get(&net_id)
                && b.module_name != caller_module
            {
                return Err(ModuleOpError::simple(
                    ErrorCode::ModuleTransferNotFound,
                    format!("blob transfer {transfer_id} belongs to another module"),
                ));
            }
            return net_node
                .cancel_module_blob(net_id, reason)
                .map_err(|err| map_net_error(err, &caller_module));
        }

        Err(ModuleOpError::simple(
            ErrorCode::ModuleTransferNotFound,
            format!("blob transfer {transfer_id} not found"),
        ))
    }

    /// Notifies all currently registered modules when a peer's module list,
    /// connectivity, or transport key/address changes.
    pub(crate) fn broadcast_presence_changed(
        &self,
        peer_name: String,
        peer_fp: Fingerprint,
        connected: bool,
        modules: Vec<NetModuleInfo>,
        transport_for_module: impl Fn(&str) -> (Vec<String>, Vec<u8>),
    ) {
        if self.modules.is_empty() {
            return;
        }
        let fp_hex = peer_fp.to_hex();
        let proto_modules: Vec<ModuleInfo> = modules
            .into_iter()
            .map(|m| ModuleInfo {
                name: m.name,
                protocol_version: m.protocol_version,
            })
            .collect();
        for reg in self.modules.values() {
            let (peer_addrs, module_key) = if connected {
                transport_for_module(&reg.name)
            } else {
                (Vec::new(), Vec::new())
            };
            let event = IpcEvent {
                kind: Some(ipc_event::Kind::ModulePresenceChanged(
                    ModulePresenceChangedEvent {
                        peer_name: peer_name.clone(),
                        peer_fingerprint: fp_hex.clone(),
                        connected,
                        modules: proto_modules.clone(),
                        peer_addrs,
                        module_key,
                    },
                )),
            };
            reg.client.send_event(&event);
        }
    }

    /// Delivers an inbound small message from `omniput-net` to the matching local module.
    pub(crate) fn on_net_message_received(
        &self,
        peer_name: String,
        peer_fp: Fingerprint,
        module: String,
        payload: Vec<u8>,
    ) {
        if let Some(reg) = self.modules.get(&module) {
            reg.client.send_event(&IpcEvent {
                kind: Some(ipc_event::Kind::ModuleMessageReceived(
                    ipc::ModuleMessageReceivedEvent {
                        module_name: module,
                        peer_name,
                        peer_fingerprint: peer_fp.to_hex(),
                        payload,
                    },
                )),
            });
        }
    }

    /// Logs when queued small outbound messages were dropped due to peer or module loss.
    pub(crate) fn format_dropped_notice(
        peer_name: &str,
        module: &str,
        count: usize,
        reason: ModuleDropReason,
    ) -> String {
        let why = match reason {
            ModuleDropReason::PeerOffline => "peer went offline",
            ModuleDropReason::PeerModuleAbsent => "peer module unregistered",
        };
        format!(
            "omniput-core: dropped {count} queued message(s) for module `{module}` on `{peer_name}` ({why})"
        )
    }

    /// Delivers `ModuleBlobIncoming` from `omniput-net` to the local module, or cancels
    /// if no module is registered or `total_bytes` exceeds the module's configured cap.
    pub(crate) fn on_net_blob_incoming(
        &mut self,
        net_transfer_id: u64,
        peer_name: String,
        peer_fp: Fingerprint,
        module: String,
        total_bytes: u64,
        net_node: &NetNode,
    ) {
        let Some(reg) = self.modules.get(&module) else {
            let _ = net_node.cancel_module_blob(net_transfer_id, "local module not registered");
            return;
        };
        if total_bytes > reg.max_blob_bytes {
            let _ =
                net_node.cancel_module_blob(net_transfer_id, "exceeds local module max_blob_bytes");
            return;
        }
        let ipc_id = self.alloc_transfer_id();
        self.inbound_net.insert(
            net_transfer_id,
            ActiveInboundBlob {
                ipc_id,
                module_name: module.clone(),
            },
        );
        self.inbound_ipc_to_net.insert(ipc_id, net_transfer_id);

        if let Some(reg) = self.modules.get(&module) {
            reg.client.send_event(&IpcEvent {
                kind: Some(ipc_event::Kind::ModuleBlobIncoming(
                    ModuleBlobIncomingEvent {
                        transfer_id: ipc_id,
                        module_name: module,
                        peer_name,
                        peer_fingerprint: peer_fp.to_hex(),
                        total_bytes,
                    },
                )),
            });
        }
    }

    /// Translates `ModuleBlobProgress` from `omniput-net` to the matching IPC transfer ID.
    pub(crate) fn on_net_blob_progress(
        &self,
        net_transfer_id: u64,
        peer_fp: Fingerprint,
        module: String,
        is_outbound: bool,
        bytes_transferred: u64,
        total_bytes: u64,
    ) {
        let ipc_id = if is_outbound {
            self.outbound_net_to_ipc
                .get(&net_transfer_id)
                .map(|(id, _)| *id)
        } else {
            self.inbound_net.get(&net_transfer_id).map(|b| b.ipc_id)
        };
        let Some(ipc_id) = ipc_id else {
            return;
        };
        if let Some(reg) = self.modules.get(&module) {
            reg.client.send_event(&IpcEvent {
                kind: Some(ipc_event::Kind::ModuleBlobProgress(
                    ModuleBlobProgressEvent {
                        transfer_id: ipc_id,
                        module_name: module,
                        peer_fingerprint: peer_fp.to_hex(),
                        is_outbound,
                        bytes_transferred,
                        total_bytes,
                    },
                )),
            });
        }
    }

    /// Streams completed inbound blob bytes from `omniput-net` to the registered module
    /// in `IPC_BLOB_CHUNK_BYTES` chunks.
    pub(crate) fn on_net_blob_received(&self, net_transfer_id: u64, module: String, data: Vec<u8>) {
        let Some(info) = self.inbound_net.get(&net_transfer_id) else {
            return;
        };
        let Some(reg) = self.modules.get(&module) else {
            return;
        };
        if data.is_empty() {
            reg.client.send_event(&IpcEvent {
                kind: Some(ipc_event::Kind::ModuleBlobReceiveChunk(
                    ModuleBlobReceiveChunkEvent {
                        transfer_id: info.ipc_id,
                        module_name: module,
                        offset: 0,
                        data: Vec::new(),
                    },
                )),
            });
            return;
        }
        let mut offset = 0usize;
        for chunk in data.chunks(IPC_BLOB_CHUNK_BYTES) {
            reg.client.send_event(&IpcEvent {
                kind: Some(ipc_event::Kind::ModuleBlobReceiveChunk(
                    ModuleBlobReceiveChunkEvent {
                        transfer_id: info.ipc_id,
                        module_name: module.clone(),
                        offset: offset as u64,
                        data: chunk.to_vec(),
                    },
                )),
            });
            offset += chunk.len();
        }
    }

    /// Delivers `ModuleBlobFinished` to the registered module and removes mapping state.
    pub(crate) fn on_net_blob_finished(
        &mut self,
        net_transfer_id: u64,
        peer: (Fingerprint, String),
        module: String,
        is_outbound: bool,
        outcome: NetBlobOutcome,
        reason: String,
    ) {
        let (peer_fp, peer_name) = peer;
        let ipc_id = if is_outbound {
            let removed = self.outbound_net_to_ipc.remove(&net_transfer_id);
            if let Some((id, _)) = removed {
                self.outbound_ipc_to_net.remove(&id);
                Some(id)
            } else {
                None
            }
        } else {
            let removed = self.inbound_net.remove(&net_transfer_id);
            if let Some(b) = removed {
                self.inbound_ipc_to_net.remove(&b.ipc_id);
                Some(b.ipc_id)
            } else {
                None
            }
        };
        let Some(ipc_id) = ipc_id else {
            return;
        };
        if let Some(reg) = self.modules.get(&module) {
            reg.client.send_event(&IpcEvent {
                kind: Some(ipc_event::Kind::ModuleBlobFinished(
                    ModuleBlobFinishedEvent {
                        transfer_id: ipc_id,
                        module_name: module,
                        peer_name,
                        peer_fingerprint: peer_fp.to_hex(),
                        is_outbound,
                        outcome: net_outcome_to_ipc(outcome) as i32,
                        reason,
                    },
                )),
            });
        }
    }
}

/// Builds a [`ModuleConfigSection`] containing both the merged opaque cotomet value
/// and each contributing layer's origin for the given module name.
pub(crate) fn build_module_config_section(
    module_name: &str,
    cfg: &UserConfig,
    provenance: &UserConfigProvenance,
) -> ModuleConfigSection {
    let (present, merged_ctmt) = match cfg.modules.get(module_name) {
        Some(val) => (true, render_module_section_value(module_name, val)),
        None => (false, String::new()),
    };
    let layers = provenance
        .modules
        .get(module_name)
        .map(|ls| {
            ls.iter()
                .map(|l| {
                    let (source, file_path) = origin_to_ipc(&l.origin);
                    ModuleConfigLayer {
                        source: source as i32,
                        file_path,
                        ctmt: render_module_section_value(module_name, &l.value),
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    ModuleConfigSection {
        module_name: module_name.to_string(),
        present,
        merged_ctmt,
        layers,
    }
}

/// Returns a sorted list of module config section names in `cfg` that no currently
/// registered module has claimed.
pub(crate) fn unclaimed_module_names(cfg: &UserConfig, registry: &ModuleRegistry) -> Vec<String> {
    cfg.modules
        .keys()
        .filter(|name| !registry.is_registered(name))
        .cloned()
        .collect()
}

fn section_signature(sec: &ModuleConfigSection) -> SectionSignature {
    (
        sec.present,
        sec.merged_ctmt.clone(),
        sec.layers
            .iter()
            .map(|l| (l.source, l.file_path.clone(), l.ctmt.clone()))
            .collect(),
    )
}

fn origin_to_ipc(origin: &ValueOrigin) -> (ConfigValueSource, String) {
    match origin {
        ValueOrigin::Default => (ConfigValueSource::Default, String::new()),
        ValueOrigin::Base(p) => (ConfigValueSource::Base, p.display().to_string()),
        ValueOrigin::Top(Some(p)) => (ConfigValueSource::Config, p.display().to_string()),
        ValueOrigin::Top(None) => (ConfigValueSource::Config, String::new()),
    }
}

#[cfg(feature = "network")]
pub(crate) fn decode_peer_fp(hex: &str) -> Result<Fingerprint, ModuleOpError> {
    Fingerprint::from_hex(hex).map_err(|_| ModuleOpError {
        code: ErrorCode::UnknownTarget,
        message: format!("invalid peer fingerprint `{hex}`"),
        query: hex.to_string(),
        path: String::new(),
    })
}

#[cfg(feature = "network")]
fn net_outcome_to_ipc(o: NetBlobOutcome) -> ModuleBlobOutcome {
    match o {
        NetBlobOutcome::Completed => ModuleBlobOutcome::Completed,
        NetBlobOutcome::CancelledLocal => ModuleBlobOutcome::CancelledLocal,
        NetBlobOutcome::CancelledByPeer => ModuleBlobOutcome::CancelledByPeer,
        NetBlobOutcome::PeerOffline => ModuleBlobOutcome::PeerOffline,
        NetBlobOutcome::PeerModuleAbsent => ModuleBlobOutcome::PeerModuleAbsent,
        NetBlobOutcome::TimedOut => ModuleBlobOutcome::TimedOut,
        NetBlobOutcome::TooLarge => ModuleBlobOutcome::TooLarge,
        NetBlobOutcome::Rejected => ModuleBlobOutcome::Rejected,
        NetBlobOutcome::ProtocolError => ModuleBlobOutcome::ProtocolError,
    }
}

#[cfg(feature = "network")]
fn map_net_error(err: NetError, module: &str) -> ModuleOpError {
    match err {
        NetError::NotConnected(peer) => ModuleOpError {
            code: ErrorCode::ModulePeerOffline,
            message: format!("peer {peer} is offline"),
            query: peer,
            path: String::new(),
        },
        NetError::ModulePeerAbsent { peer, module } => ModuleOpError {
            code: ErrorCode::ModulePeerAbsent,
            message: format!("module `{module}` is not running on peer {peer}"),
            query: peer,
            path: module,
        },
        NetError::ModuleQueueFull { .. } => {
            ModuleOpError::simple(ErrorCode::ModuleQueueFull, err.to_string())
        }
        NetError::ModulePayloadTooLarge { .. } => {
            ModuleOpError::simple(ErrorCode::ModulePayloadTooLarge, err.to_string())
        }
        NetError::ModuleBusy(_) => ModuleOpError::simple(ErrorCode::ModuleBusy, err.to_string()),
        NetError::ModuleTransferNotFound(_) => {
            ModuleOpError::simple(ErrorCode::ModuleTransferNotFound, err.to_string())
        }
        NetError::ModuleInvalidName(_) => ModuleOpError {
            code: ErrorCode::ModuleInvalidName,
            message: err.to_string(),
            query: module.to_string(),
            path: String::new(),
        },
        other => ModuleOpError::simple(ErrorCode::Unspecified, other.to_string()),
    }
}

fn send_validation_response(chk: PendingConfigCheck) {
    let mut reports: Vec<ModuleValidationReport> = chk
        .reports
        .into_iter()
        .map(|(module_name, errors)| ModuleValidationReport {
            module_name,
            errors,
        })
        .collect();
    reports.sort_by(|a, b| a.module_name.cmp(&b.module_name));
    let mut unclaimed_sections = chk.unclaimed_sections;
    unclaimed_sections.sort();
    unclaimed_sections.dedup();
    chk.client.send_response(DaemonResponse {
        request_id: chk.request_id,
        result: Some(daemon_response::Result::CheckModuleConfigs(
            CheckModuleConfigsResponse {
                reports,
                unclaimed_sections,
            },
        )),
    });
}

pub(crate) fn module_err_resp(request_id: u64, err: ModuleOpError) -> DaemonResponse {
    DaemonResponse {
        request_id,
        result: Some(daemon_response::Result::Error(ErrorResponse {
            message: err.message,
            code: err.code as i32,
            query: err.query,
            candidates: Vec::new(),
            path: err.path,
        })),
    }
}
