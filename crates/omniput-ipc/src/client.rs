//! Local IPC client and subscription handles used by `omniput` CLI, future
//! GUIs, and external modules.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use omniput_proto::decode_daemon_message;
use omniput_proto::ipc_wire::ipc::{
    AcceptPairingRequest, AcceptPairingResponse, CheckModuleConfigsRequest,
    CheckModuleConfigsResponse, ClientMessage, DaemonResponse, ErrorCode, GetRemapRulesRequest,
    GetRemapRulesResponse, GetStatusRequest, GoHomeRequest, GoPeerRequest, InjectKeyChordRequest,
    IpcEvent, LayoutRelation, ListPeersRequest, ListPeersResponse, MeasurePointerRequest,
    MeasurePointerResponse, ModuleCancelBlobRequest, ModuleConfigError, ModuleConfigSection,
    ModuleEmitNoticeRequest, ModuleNoticeSeverity, ModuleSendBlobChunkRequest,
    ModuleSendMessageRequest, ModuleStartBlobRequest, ModuleStartBlobResponse,
    RegisterModuleRequest, RegisterModuleResponse, RemapRule, RemovePeerRequest,
    ReplyModuleConfigValidationRequest, ReportModuleConfigErrorsRequest, RespondPairingRequest,
    SetLayoutRequest, SetLayoutResponse, SetModuleConfigRequest, SetModuleConfigResponse,
    SetPointerSpeedRequest, SetPointerSpeedResponse, SetRemapPausedRequest, SetRemapPausedResponse,
    SetRemapRulesRequest, SetRemapRulesResponse, StartPairingRequest, StartPairingResponse,
    StatusResponse, client_message, daemon_message, daemon_response,
};

use crate::endpoint::{AmbiguousTargetCandidate, IpcEndpoint, IpcError};
use crate::framing::{IpcFrameError, write_ipc_frame};

#[cfg(unix)]
type PlatformClientReader = crate::unix::UnixFrameReader;
#[cfg(unix)]
type PlatformClientWriter = std::os::unix::net::UnixStream;
#[cfg(unix)]
type ReaderCloser = crate::unix::ReaderCloser;

#[cfg(target_os = "windows")]
type PlatformClientReader = crate::win_pipe::PipeFrameReader;
#[cfg(target_os = "windows")]
type PlatformClientWriter = crate::win_pipe::PipeFrameWriter;
#[cfg(target_os = "windows")]
type ReaderCloser = crate::win_pipe::ReaderCloser;

#[cfg(unix)]
fn connect_platform(
    endpoint: &IpcEndpoint,
) -> Result<(PlatformClientReader, PlatformClientWriter, ReaderCloser), IpcError> {
    crate::unix::connect(endpoint.as_path())
}

#[cfg(target_os = "windows")]
fn connect_platform(
    endpoint: &IpcEndpoint,
) -> Result<(PlatformClientReader, PlatformClientWriter, ReaderCloser), IpcError> {
    crate::win_pipe::connect(endpoint.as_path())
}

fn unwrap_response(resp: DaemonResponse) -> Result<daemon_response::Result, IpcError> {
    match resp.result {
        Some(daemon_response::Result::Error(err)) => match ErrorCode::try_from(err.code) {
            Ok(ErrorCode::AmbiguousTarget) => Err(IpcError::AmbiguousTarget {
                query: err.query,
                candidates: err
                    .candidates
                    .into_iter()
                    .map(|c| AmbiguousTargetCandidate {
                        name: c.name,
                        fingerprint: c.fingerprint,
                        online: c.online,
                        is_local: c.is_local,
                    })
                    .collect(),
                message: err.message,
            }),
            Ok(ErrorCode::UnknownTarget) => Err(IpcError::UnknownTarget {
                query: err.query,
                message: err.message,
            }),
            Ok(ErrorCode::ConfigPathUnavailable) => Err(IpcError::ConfigPathUnavailable {
                message: err.message,
            }),
            Ok(ErrorCode::ConfigInvalid) => Err(IpcError::ConfigInvalid {
                path: err.path,
                message: err.message,
            }),
            Ok(ErrorCode::ConfigWriteFailed) => Err(IpcError::ConfigWriteFailed {
                path: err.path,
                message: err.message,
            }),
            Ok(ErrorCode::ModuleInvalidName) => Err(IpcError::ModuleInvalidName(err.message)),
            Ok(ErrorCode::ModuleAlreadyRegistered) => Err(IpcError::ModuleAlreadyRegistered {
                name: err.query,
                message: err.message,
            }),
            Ok(ErrorCode::ModuleNotRegistered) => Err(IpcError::ModuleNotRegistered(err.message)),
            Ok(ErrorCode::ModulePeerOffline) => Err(IpcError::ModulePeerOffline {
                peer: err.query,
                message: err.message,
            }),
            Ok(ErrorCode::ModulePeerAbsent) => Err(IpcError::ModulePeerAbsent {
                peer: err.query,
                module: err.path,
                message: err.message,
            }),
            Ok(ErrorCode::ModuleQueueFull) => Err(IpcError::ModuleQueueFull(err.message)),
            Ok(ErrorCode::ModulePayloadTooLarge) => {
                Err(IpcError::ModulePayloadTooLarge(err.message))
            }
            Ok(ErrorCode::ModuleTransferNotFound) => {
                Err(IpcError::ModuleTransferNotFound(err.message))
            }
            Ok(ErrorCode::ModuleBusy) => Err(IpcError::ModuleBusy(err.message)),
            _ => Err(IpcError::Remote(err.message)),
        },
        Some(other) => Ok(other),
        None => Err(IpcError::UnexpectedResponse),
    }
}

/// Typed RPC helpers parameterized over any request-dispatch closure so
/// [`IpcClient`], [`IpcClientWriter`], and [`IpcSubscription`] expose the exact
/// same strongly-typed operations without duplicating response matching.
mod ops {
    use super::*;

    pub(super) fn status(
        send: impl FnOnce(client_message::Kind) -> Result<daemon_response::Result, IpcError>,
    ) -> Result<StatusResponse, IpcError> {
        match send(client_message::Kind::GetStatus(GetStatusRequest {}))? {
            daemon_response::Result::Status(st) => Ok(st),
            _ => Err(IpcError::UnexpectedResponse),
        }
    }

    pub(super) fn list_peers(
        send: impl FnOnce(client_message::Kind) -> Result<daemon_response::Result, IpcError>,
    ) -> Result<ListPeersResponse, IpcError> {
        match send(client_message::Kind::ListPeers(ListPeersRequest {}))? {
            daemon_response::Result::Peers(peers) => Ok(peers),
            _ => Err(IpcError::UnexpectedResponse),
        }
    }

    pub(super) fn accept_pairing(
        send: impl FnOnce(client_message::Kind) -> Result<daemon_response::Result, IpcError>,
        duration_secs: u32,
    ) -> Result<AcceptPairingResponse, IpcError> {
        match send(client_message::Kind::AcceptPairing(AcceptPairingRequest {
            duration_secs,
        }))? {
            daemon_response::Result::AcceptPairing(resp) => Ok(resp),
            _ => Err(IpcError::UnexpectedResponse),
        }
    }

    pub(super) fn start_pairing(
        send: impl FnOnce(client_message::Kind) -> Result<daemon_response::Result, IpcError>,
        target: impl Into<String>,
    ) -> Result<StartPairingResponse, IpcError> {
        match send(client_message::Kind::StartPairing(StartPairingRequest {
            target: target.into(),
        }))? {
            daemon_response::Result::StartPairing(resp) => Ok(resp),
            _ => Err(IpcError::UnexpectedResponse),
        }
    }

    pub(super) fn respond_pairing(
        send: impl FnOnce(client_message::Kind) -> Result<daemon_response::Result, IpcError>,
        pairing_id: u64,
        accept: bool,
    ) -> Result<(), IpcError> {
        match send(client_message::Kind::RespondPairing(
            RespondPairingRequest { pairing_id, accept },
        ))? {
            daemon_response::Result::Ok(_) => Ok(()),
            _ => Err(IpcError::UnexpectedResponse),
        }
    }

    pub(super) fn go_peer(
        send: impl FnOnce(client_message::Kind) -> Result<daemon_response::Result, IpcError>,
        target: impl Into<String>,
    ) -> Result<(), IpcError> {
        match send(client_message::Kind::GoPeer(GoPeerRequest {
            target: target.into(),
        }))? {
            daemon_response::Result::Ok(_) => Ok(()),
            _ => Err(IpcError::UnexpectedResponse),
        }
    }

    pub(super) fn go_home(
        send: impl FnOnce(client_message::Kind) -> Result<daemon_response::Result, IpcError>,
    ) -> Result<(), IpcError> {
        match send(client_message::Kind::GoHome(GoHomeRequest {}))? {
            daemon_response::Result::Ok(_) => Ok(()),
            _ => Err(IpcError::UnexpectedResponse),
        }
    }

    pub(super) fn set_layout(
        send: impl FnOnce(client_message::Kind) -> Result<daemon_response::Result, IpcError>,
        subject: impl Into<String>,
        relation: LayoutRelation,
        anchor: impl Into<String>,
    ) -> Result<SetLayoutResponse, IpcError> {
        match send(client_message::Kind::SetLayout(SetLayoutRequest {
            subject: subject.into(),
            relation: relation as i32,
            anchor: anchor.into(),
        }))? {
            daemon_response::Result::SetLayout(resp) => Ok(resp),
            _ => Err(IpcError::UnexpectedResponse),
        }
    }

    pub(super) fn remove_peer(
        send: impl FnOnce(client_message::Kind) -> Result<daemon_response::Result, IpcError>,
        target: impl Into<String>,
    ) -> Result<(), IpcError> {
        match send(client_message::Kind::RemovePeer(RemovePeerRequest {
            target: target.into(),
        }))? {
            daemon_response::Result::Ok(_) => Ok(()),
            _ => Err(IpcError::UnexpectedResponse),
        }
    }

    pub(super) fn measure_pointer(
        send: impl FnOnce(client_message::Kind) -> Result<daemon_response::Result, IpcError>,
        target: impl Into<String>,
        duration_secs: u32,
    ) -> Result<MeasurePointerResponse, IpcError> {
        match send(client_message::Kind::MeasurePointer(
            MeasurePointerRequest {
                target: target.into(),
                duration_secs,
            },
        ))? {
            daemon_response::Result::MeasurePointer(resp) => Ok(resp),
            _ => Err(IpcError::UnexpectedResponse),
        }
    }

    pub(super) fn set_pointer_speed(
        send: impl FnOnce(client_message::Kind) -> Result<daemon_response::Result, IpcError>,
        target: impl Into<String>,
        factor: Option<f64>,
        save: bool,
    ) -> Result<SetPointerSpeedResponse, IpcError> {
        let (reset, factor) = match factor {
            Some(f) => (false, f),
            None => (true, 0.0),
        };
        match send(client_message::Kind::SetPointerSpeed(
            SetPointerSpeedRequest {
                target: target.into(),
                reset,
                factor,
                save,
            },
        ))? {
            daemon_response::Result::SetPointerSpeed(resp) => Ok(resp),
            _ => Err(IpcError::UnexpectedResponse),
        }
    }

    pub(super) fn register_module(
        send: impl FnOnce(client_message::Kind) -> Result<daemon_response::Result, IpcError>,
        name: impl Into<String>,
        protocol_version: u32,
        max_blob_bytes: u64,
    ) -> Result<RegisterModuleResponse, IpcError> {
        match send(client_message::Kind::RegisterModule(
            RegisterModuleRequest {
                name: name.into(),
                protocol_version,
                max_blob_bytes,
            },
        ))? {
            daemon_response::Result::RegisterModule(resp) => Ok(resp),
            _ => Err(IpcError::UnexpectedResponse),
        }
    }

    pub(super) fn report_module_config_errors(
        send: impl FnOnce(client_message::Kind) -> Result<daemon_response::Result, IpcError>,
        generation: u64,
        errors: Vec<ModuleConfigError>,
    ) -> Result<(), IpcError> {
        match send(client_message::Kind::ReportModuleConfigErrors(
            ReportModuleConfigErrorsRequest { generation, errors },
        ))? {
            daemon_response::Result::Ok(_) => Ok(()),
            _ => Err(IpcError::UnexpectedResponse),
        }
    }

    pub(super) fn reply_module_config_validation(
        send: impl FnOnce(client_message::Kind) -> Result<daemon_response::Result, IpcError>,
        validation_id: u64,
        errors: Vec<ModuleConfigError>,
    ) -> Result<(), IpcError> {
        match send(client_message::Kind::ReplyModuleConfigValidation(
            ReplyModuleConfigValidationRequest {
                validation_id,
                errors,
            },
        ))? {
            daemon_response::Result::Ok(_) => Ok(()),
            _ => Err(IpcError::UnexpectedResponse),
        }
    }

    pub(super) fn check_module_configs(
        send: impl FnOnce(client_message::Kind) -> Result<daemon_response::Result, IpcError>,
        sections: Vec<ModuleConfigSection>,
    ) -> Result<CheckModuleConfigsResponse, IpcError> {
        match send(client_message::Kind::CheckModuleConfigs(
            CheckModuleConfigsRequest { sections },
        ))? {
            daemon_response::Result::CheckModuleConfigs(resp) => Ok(resp),
            _ => Err(IpcError::UnexpectedResponse),
        }
    }

    pub(super) fn set_module_config(
        send: impl FnOnce(client_message::Kind) -> Result<daemon_response::Result, IpcError>,
        module_name: impl Into<String>,
        raw_cotomet: impl Into<String>,
    ) -> Result<SetModuleConfigResponse, IpcError> {
        match send(client_message::Kind::SetModuleConfig(
            SetModuleConfigRequest {
                module_name: module_name.into(),
                raw_cotomet: raw_cotomet.into(),
            },
        ))? {
            daemon_response::Result::SetModuleConfig(resp) => Ok(resp),
            _ => Err(IpcError::UnexpectedResponse),
        }
    }

    pub(super) fn get_remap_rules(
        send: impl FnOnce(client_message::Kind) -> Result<daemon_response::Result, IpcError>,
    ) -> Result<GetRemapRulesResponse, IpcError> {
        match send(client_message::Kind::GetRemapRules(GetRemapRulesRequest {}))? {
            daemon_response::Result::GetRemapRules(resp) => Ok(resp),
            _ => Err(IpcError::UnexpectedResponse),
        }
    }

    pub(super) fn set_remap_rules(
        send: impl FnOnce(client_message::Kind) -> Result<daemon_response::Result, IpcError>,
        rules: Vec<RemapRule>,
    ) -> Result<SetRemapRulesResponse, IpcError> {
        match send(client_message::Kind::SetRemapRules(SetRemapRulesRequest {
            rules,
        }))? {
            daemon_response::Result::SetRemapRules(resp) => Ok(resp),
            _ => Err(IpcError::UnexpectedResponse),
        }
    }

    pub(super) fn set_remap_paused(
        send: impl FnOnce(client_message::Kind) -> Result<daemon_response::Result, IpcError>,
        paused: bool,
    ) -> Result<SetRemapPausedResponse, IpcError> {
        match send(client_message::Kind::SetRemapPaused(
            SetRemapPausedRequest { paused },
        ))? {
            daemon_response::Result::SetRemapPaused(resp) => Ok(resp),
            _ => Err(IpcError::UnexpectedResponse),
        }
    }

    pub(super) fn inject_key_chord(
        send: impl FnOnce(client_message::Kind) -> Result<daemon_response::Result, IpcError>,
        keys: Vec<String>,
    ) -> Result<(), IpcError> {
        match send(client_message::Kind::InjectKeyChord(
            InjectKeyChordRequest { keys },
        ))? {
            daemon_response::Result::Ok(_) => Ok(()),
            _ => Err(IpcError::UnexpectedResponse),
        }
    }

    pub(super) fn module_send_message(
        send: impl FnOnce(client_message::Kind) -> Result<daemon_response::Result, IpcError>,
        peer_fingerprint: impl Into<String>,
        payload: Vec<u8>,
    ) -> Result<(), IpcError> {
        match send(client_message::Kind::ModuleSendMessage(
            ModuleSendMessageRequest {
                peer_fingerprint: peer_fingerprint.into(),
                payload,
            },
        ))? {
            daemon_response::Result::Ok(_) => Ok(()),
            _ => Err(IpcError::UnexpectedResponse),
        }
    }

    pub(super) fn module_start_blob(
        send: impl FnOnce(client_message::Kind) -> Result<daemon_response::Result, IpcError>,
        peer_fingerprint: impl Into<String>,
        total_bytes: u64,
    ) -> Result<ModuleStartBlobResponse, IpcError> {
        match send(client_message::Kind::ModuleStartBlob(
            ModuleStartBlobRequest {
                peer_fingerprint: peer_fingerprint.into(),
                total_bytes,
            },
        ))? {
            daemon_response::Result::ModuleStartBlob(resp) => Ok(resp),
            _ => Err(IpcError::UnexpectedResponse),
        }
    }

    pub(super) fn module_send_blob_chunk(
        send: impl FnOnce(client_message::Kind) -> Result<daemon_response::Result, IpcError>,
        transfer_id: u64,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<(), IpcError> {
        match send(client_message::Kind::ModuleSendBlobChunk(
            ModuleSendBlobChunkRequest {
                transfer_id,
                offset,
                data,
            },
        ))? {
            daemon_response::Result::Ok(_) => Ok(()),
            _ => Err(IpcError::UnexpectedResponse),
        }
    }

    pub(super) fn module_cancel_blob(
        send: impl FnOnce(client_message::Kind) -> Result<daemon_response::Result, IpcError>,
        transfer_id: u64,
        reason: impl Into<String>,
    ) -> Result<(), IpcError> {
        match send(client_message::Kind::ModuleCancelBlob(
            ModuleCancelBlobRequest {
                transfer_id,
                reason: reason.into(),
            },
        ))? {
            daemon_response::Result::Ok(_) => Ok(()),
            _ => Err(IpcError::UnexpectedResponse),
        }
    }

    pub(super) fn module_emit_notice(
        send: impl FnOnce(client_message::Kind) -> Result<daemon_response::Result, IpcError>,
        event_kind: impl Into<String>,
        severity: ModuleNoticeSeverity,
        peer_fingerprint: impl Into<String>,
        reason: impl Into<String>,
    ) -> Result<(), IpcError> {
        match send(client_message::Kind::ModuleEmitNotice(
            ModuleEmitNoticeRequest {
                event_kind: event_kind.into(),
                severity: severity as i32,
                peer_fingerprint: peer_fingerprint.into(),
                reason: reason.into(),
            },
        ))? {
            daemon_response::Result::Ok(_) => Ok(()),
            _ => Err(IpcError::UnexpectedResponse),
        }
    }
}

/// Synchronous local IPC client used by `omniput-cli`, future GUIs, and modules.
pub struct IpcClient {
    reader: PlatformClientReader,
    writer: PlatformClientWriter,
    reader_closer: ReaderCloser,
    next_id: AtomicU64,
    write_scratch: Vec<u8>,
    read_scratch: Vec<u8>,
}

impl IpcClient {
    /// Connects to a running `omniput` daemon at `endpoint`.
    ///
    /// A missing socket or pipe, or a refused connection, is reported as
    /// [`IpcError::DaemonNotRunning`] so clients can tell the user what to do.
    pub fn connect(endpoint: &IpcEndpoint) -> Result<Self, IpcError> {
        let (reader, writer, reader_closer) =
            connect_platform(endpoint).map_err(|err| match err {
                IpcError::Io(io)
                    if matches!(
                        io.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    IpcError::DaemonNotRunning(endpoint.to_string())
                }
                other => other,
            })?;
        Ok(Self {
            reader,
            writer,
            reader_closer,
            next_id: AtomicU64::new(1),
            write_scratch: Vec::with_capacity(256),
            read_scratch: Vec::with_capacity(512),
        })
    }

    /// Sends one request and blocks until its matching [`daemon_response::Result`] arrives.
    pub fn request(
        &mut self,
        kind: client_message::Kind,
    ) -> Result<daemon_response::Result, IpcError> {
        let request_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let msg = ClientMessage {
            request_id,
            kind: Some(kind),
        };
        write_ipc_frame(&mut self.writer, &msg, &mut self.write_scratch)?;

        loop {
            if !self.reader.read_frame(&mut self.read_scratch)? {
                return Err(IpcError::Disconnected);
            }
            let daemon_msg =
                decode_daemon_message(&self.read_scratch).map_err(IpcFrameError::Wire)?;
            if let Some(daemon_message::Kind::Response(resp)) = daemon_msg.kind
                && resp.request_id == request_id
            {
                return unwrap_response(resp);
            }
        }
    }

    /// Queries the daemon's current status, focus, peers, and layout.
    pub fn status(&mut self) -> Result<StatusResponse, IpcError> {
        ops::status(|k| self.request(k))
    }

    /// Lists trusted and LAN-discovered peers.
    pub fn list_peers(&mut self) -> Result<ListPeersResponse, IpcError> {
        ops::list_peers(|k| self.request(k))
    }

    /// Opens the daemon's pairing window for `duration_secs` seconds (`0` uses
    /// the daemon default).
    pub fn accept_pairing(
        &mut self,
        duration_secs: u32,
    ) -> Result<AcceptPairingResponse, IpcError> {
        ops::accept_pairing(|k| self.request(k), duration_secs)
    }

    /// Initiates pairing with `target` (discovered peer name or `ip:port`).
    pub fn start_pairing(
        &mut self,
        target: impl Into<String>,
    ) -> Result<StartPairingResponse, IpcError> {
        ops::start_pairing(|k| self.request(k), target)
    }

    /// Confirms or rejects an active pairing verification request.
    pub fn respond_pairing(&mut self, pairing_id: u64, accept: bool) -> Result<(), IpcError> {
        ops::respond_pairing(|k| self.request(k), pairing_id, accept)
    }

    /// Switches keyboard and mouse focus to `target`.
    pub fn go_peer(&mut self, target: impl Into<String>) -> Result<(), IpcError> {
        ops::go_peer(|k| self.request(k), target)
    }

    /// Returns keyboard and mouse focus to the local PC.
    pub fn go_home(&mut self) -> Result<(), IpcError> {
        ops::go_home(|k| self.request(k))
    }

    /// Updates screen adjacency (`subject` `relation` `anchor`).
    pub fn set_layout(
        &mut self,
        subject: impl Into<String>,
        relation: LayoutRelation,
        anchor: impl Into<String>,
    ) -> Result<SetLayoutResponse, IpcError> {
        ops::set_layout(|k| self.request(k), subject, relation, anchor)
    }

    /// Removes `target` from the trust store and layout.
    pub fn remove_peer(&mut self, target: impl Into<String>) -> Result<(), IpcError> {
        ops::remove_peer(|k| self.request(k), target)
    }

    /// Runs a pointer-speed measurement window on `target` (`duration_secs == 0`
    /// uses the daemon default of 10s).
    pub fn measure_pointer(
        &mut self,
        target: impl Into<String>,
        duration_secs: u32,
    ) -> Result<MeasurePointerResponse, IpcError> {
        ops::measure_pointer(|k| self.request(k), target, duration_secs)
    }

    /// Sets (`Some(factor)`) or resets (`None`) the pointer speed multiplier
    /// for `target`, either as a runtime override in memory (`save == false`) or
    /// persisted into `config.ctmt` (`save == true`).
    pub fn set_pointer_speed(
        &mut self,
        target: impl Into<String>,
        factor: Option<f64>,
        save: bool,
    ) -> Result<SetPointerSpeedResponse, IpcError> {
        ops::set_pointer_speed(|k| self.request(k), target, factor, save)
    }

    /// Checks module configuration sections against currently connected modules.
    pub fn check_module_configs(
        &mut self,
        sections: Vec<ModuleConfigSection>,
    ) -> Result<CheckModuleConfigsResponse, IpcError> {
        ops::check_module_configs(|k| self.request(k), sections)
    }

    /// Updates a top-level module section in `config.ctmt` and triggers reload.
    pub fn set_module_config(
        &mut self,
        module_name: impl Into<String>,
        raw_cotomet: impl Into<String>,
    ) -> Result<SetModuleConfigResponse, IpcError> {
        ops::set_module_config(|k| self.request(k), module_name, raw_cotomet)
    }

    /// Queries the active remap rules, writable rule file path, and pause state.
    pub fn get_remap_rules(&mut self) -> Result<GetRemapRulesResponse, IpcError> {
        ops::get_remap_rules(|k| self.request(k))
    }

    /// Validates, persists, and hot-reloads the daemon's remap rules.
    pub fn set_remap_rules(
        &mut self,
        rules: Vec<RemapRule>,
    ) -> Result<SetRemapRulesResponse, IpcError> {
        ops::set_remap_rules(|k| self.request(k), rules)
    }

    /// Pauses or resumes runtime remapping without altering saved rule files.
    pub fn set_remap_paused(&mut self, paused: bool) -> Result<SetRemapPausedResponse, IpcError> {
        ops::set_remap_paused(|k| self.request(k), paused)
    }

    /// Injects a single key or shortcut chord into the locally focused application.
    pub fn inject_key_chord(&mut self, keys: Vec<String>) -> Result<(), IpcError> {
        ops::inject_key_chord(|k| self.request(k), keys)
    }

    /// Subscribes to daemon [`IpcEvent`] notifications, spawning a background
    /// reader that separates responses and events onto dedicated channels.
    pub fn subscribe(mut self) -> Result<IpcSubscription, IpcError> {
        let res = self.request(client_message::Kind::Subscribe(Default::default()))?;
        if !matches!(res, daemon_response::Result::Subscribe(_)) {
            return Err(IpcError::UnexpectedResponse);
        }

        let (resp_tx, resp_rx) = mpsc::channel::<DaemonResponse>();
        let (event_tx, event_rx) = mpsc::channel::<IpcEvent>();
        let mut reader = self.reader;
        let mut buf = self.read_scratch;
        let reader_thread = thread::Builder::new()
            .name("omniput-ipc-sub".to_string())
            .spawn(move || {
                while let Ok(true) = reader.read_frame(&mut buf) {
                    if let Ok(msg) = decode_daemon_message(&buf) {
                        match msg.kind {
                            Some(daemon_message::Kind::Response(resp)) => {
                                let _ = resp_tx.send(resp);
                            }
                            Some(daemon_message::Kind::Event(ev)) => {
                                let _ = event_tx.send(ev);
                            }
                            None => {}
                        }
                    }
                }
            })?;

        let lifecycle = Arc::new(SubscriptionLifecycle {
            shutdown_reader: self.reader_closer,
            reader_thread: Mutex::new(Some(reader_thread)),
        });

        let writer = IpcClientWriter {
            shared: Arc::new(Mutex::new(WriterShared {
                writer: self.writer,
                scratch: self.write_scratch,
                resp_rx,
            })),
            next_id: Arc::new(AtomicU64::new(self.next_id.load(Ordering::Relaxed))),
            _lifecycle: Arc::clone(&lifecycle),
        };
        let events = IpcEventReceiver {
            rx: event_rx,
            _lifecycle: lifecycle,
        };

        Ok(IpcSubscription { writer, events })
    }
}

struct SubscriptionLifecycle {
    shutdown_reader: ReaderCloser,
    reader_thread: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for SubscriptionLifecycle {
    fn drop(&mut self) {
        (self.shutdown_reader)();
        if let Some(h) = self.reader_thread.lock().unwrap().take() {
            let _ = h.join();
        }
    }
}

struct WriterShared {
    writer: PlatformClientWriter,
    scratch: Vec<u8>,
    resp_rx: mpsc::Receiver<DaemonResponse>,
}

/// Thread-safe request handle for a subscribed IPC connection.
///
/// Cloning and sharing `IpcClientWriter` across threads (such as a GUI UI
/// thread while a background thread reads [`IpcEventReceiver`]) is safe and
/// will never lose or misroute [`IpcEvent`]s.
#[derive(Clone)]
pub struct IpcClientWriter {
    shared: Arc<Mutex<WriterShared>>,
    next_id: Arc<AtomicU64>,
    _lifecycle: Arc<SubscriptionLifecycle>,
}

impl IpcClientWriter {
    /// Sends a request without waiting for its response, returning the assigned
    /// `request_id`.
    pub fn send_request(&self, kind: client_message::Kind) -> Result<u64, IpcError> {
        let mut guard = self.shared.lock().unwrap();
        let request_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let msg = ClientMessage {
            request_id,
            kind: Some(kind),
        };
        let WriterShared {
            writer, scratch, ..
        } = &mut *guard;
        write_ipc_frame(writer, &msg, scratch)?;
        Ok(request_id)
    }

    /// Sends a request and blocks until its matching [`daemon_response::Result`]
    /// arrives.
    pub fn request(&self, kind: client_message::Kind) -> Result<daemon_response::Result, IpcError> {
        let mut guard = self.shared.lock().unwrap();
        let request_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let msg = ClientMessage {
            request_id,
            kind: Some(kind),
        };
        let WriterShared {
            writer,
            scratch,
            resp_rx,
        } = &mut *guard;
        write_ipc_frame(writer, &msg, scratch)?;

        loop {
            let resp = resp_rx.recv().map_err(|_| IpcError::Disconnected)?;
            if resp.request_id == request_id {
                return unwrap_response(resp);
            }
        }
    }

    /// Queries the daemon's current status, focus, peers, and layout.
    pub fn status(&self) -> Result<StatusResponse, IpcError> {
        ops::status(|k| self.request(k))
    }

    /// Lists trusted and LAN-discovered peers.
    pub fn list_peers(&self) -> Result<ListPeersResponse, IpcError> {
        ops::list_peers(|k| self.request(k))
    }

    /// Opens the daemon's pairing window for `duration_secs` seconds.
    pub fn accept_pairing(&self, duration_secs: u32) -> Result<AcceptPairingResponse, IpcError> {
        ops::accept_pairing(|k| self.request(k), duration_secs)
    }

    /// Initiates pairing with `target`.
    pub fn start_pairing(
        &self,
        target: impl Into<String>,
    ) -> Result<StartPairingResponse, IpcError> {
        ops::start_pairing(|k| self.request(k), target)
    }

    /// Confirms or rejects an active pairing verification request.
    pub fn respond_pairing(&self, pairing_id: u64, accept: bool) -> Result<(), IpcError> {
        ops::respond_pairing(|k| self.request(k), pairing_id, accept)
    }

    /// Switches keyboard and mouse focus to `target`.
    pub fn go_peer(&self, target: impl Into<String>) -> Result<(), IpcError> {
        ops::go_peer(|k| self.request(k), target)
    }

    /// Returns keyboard and mouse focus to the local PC.
    pub fn go_home(&self) -> Result<(), IpcError> {
        ops::go_home(|k| self.request(k))
    }

    /// Updates screen adjacency (`subject` `relation` `anchor`).
    pub fn set_layout(
        &self,
        subject: impl Into<String>,
        relation: LayoutRelation,
        anchor: impl Into<String>,
    ) -> Result<SetLayoutResponse, IpcError> {
        ops::set_layout(|k| self.request(k), subject, relation, anchor)
    }

    /// Updates a top-level module section in `config.ctmt` and triggers reload.
    pub fn set_module_config(
        &self,
        module_name: impl Into<String>,
        raw_cotomet: impl Into<String>,
    ) -> Result<SetModuleConfigResponse, IpcError> {
        ops::set_module_config(|k| self.request(k), module_name, raw_cotomet)
    }

    /// Queries the active remap rules, writable rule file path, and pause state.
    pub fn get_remap_rules(&self) -> Result<GetRemapRulesResponse, IpcError> {
        ops::get_remap_rules(|k| self.request(k))
    }

    /// Validates, persists, and hot-reloads the daemon's remap rules.
    pub fn set_remap_rules(
        &self,
        rules: Vec<RemapRule>,
    ) -> Result<SetRemapRulesResponse, IpcError> {
        ops::set_remap_rules(|k| self.request(k), rules)
    }

    /// Pauses or resumes runtime remapping without altering saved rule files.
    pub fn set_remap_paused(&self, paused: bool) -> Result<SetRemapPausedResponse, IpcError> {
        ops::set_remap_paused(|k| self.request(k), paused)
    }

    /// Injects a single key or shortcut chord into the locally focused application.
    pub fn inject_key_chord(&self, keys: Vec<String>) -> Result<(), IpcError> {
        ops::inject_key_chord(|k| self.request(k), keys)
    }

    /// Removes `target` from the trust store and layout.
    pub fn remove_peer(&self, target: impl Into<String>) -> Result<(), IpcError> {
        ops::remove_peer(|k| self.request(k), target)
    }

    /// Runs a pointer-speed measurement window on `target` (`duration_secs == 0`
    /// uses the daemon default of 10s).
    pub fn measure_pointer(
        &self,
        target: impl Into<String>,
        duration_secs: u32,
    ) -> Result<MeasurePointerResponse, IpcError> {
        ops::measure_pointer(|k| self.request(k), target, duration_secs)
    }

    /// Sets (`Some(factor)`) or resets (`None`) the pointer speed multiplier
    /// for `target`, either as a runtime override in memory (`save == false`) or
    /// persisted into `config.ctmt` (`save == true`).
    pub fn set_pointer_speed(
        &self,
        target: impl Into<String>,
        factor: Option<f64>,
        save: bool,
    ) -> Result<SetPointerSpeedResponse, IpcError> {
        ops::set_pointer_speed(|k| self.request(k), target, factor, save)
    }

    /// Registers this subscribed IPC connection as a named module.
    pub fn register_module(
        &self,
        name: impl Into<String>,
        protocol_version: u32,
        max_blob_bytes: u64,
    ) -> Result<RegisterModuleResponse, IpcError> {
        ops::register_module(|k| self.request(k), name, protocol_version, max_blob_bytes)
    }

    /// Reports config validation errors for a delivered module config generation.
    pub fn report_module_config_errors(
        &self,
        generation: u64,
        errors: Vec<ModuleConfigError>,
    ) -> Result<(), IpcError> {
        ops::report_module_config_errors(|k| self.request(k), generation, errors)
    }

    /// Replies to a dry-run `ModuleValidateConfigEvent` request.
    pub fn reply_module_config_validation(
        &self,
        validation_id: u64,
        errors: Vec<ModuleConfigError>,
    ) -> Result<(), IpcError> {
        ops::reply_module_config_validation(|k| self.request(k), validation_id, errors)
    }

    /// Sends a small reliable message to the same module on `peer_fingerprint`.
    pub fn module_send_message(
        &self,
        peer_fingerprint: impl Into<String>,
        payload: Vec<u8>,
    ) -> Result<(), IpcError> {
        ops::module_send_message(|k| self.request(k), peer_fingerprint, payload)
    }

    /// Initiates an outbound blob transfer to the same module on `peer_fingerprint`.
    pub fn module_start_blob(
        &self,
        peer_fingerprint: impl Into<String>,
        total_bytes: u64,
    ) -> Result<ModuleStartBlobResponse, IpcError> {
        ops::module_start_blob(|k| self.request(k), peer_fingerprint, total_bytes)
    }

    /// Uploads one chunk of an outbound blob transfer to core.
    pub fn module_send_blob_chunk(
        &self,
        transfer_id: u64,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<(), IpcError> {
        ops::module_send_blob_chunk(|k| self.request(k), transfer_id, offset, data)
    }

    /// Cancels an inbound or outbound blob transfer.
    pub fn module_cancel_blob(
        &self,
        transfer_id: u64,
        reason: impl Into<String>,
    ) -> Result<(), IpcError> {
        ops::module_cancel_blob(|k| self.request(k), transfer_id, reason)
    }

    /// Emits a typed IPC-visible module notice to subscribers.
    pub fn module_emit_notice(
        &self,
        event_kind: impl Into<String>,
        severity: ModuleNoticeSeverity,
        peer_fingerprint: impl Into<String>,
        reason: impl Into<String>,
    ) -> Result<(), IpcError> {
        ops::module_emit_notice(
            |k| self.request(k),
            event_kind,
            severity,
            peer_fingerprint,
            reason,
        )
    }
}

/// Event stream half of a subscribed IPC connection.
pub struct IpcEventReceiver {
    rx: mpsc::Receiver<IpcEvent>,
    _lifecycle: Arc<SubscriptionLifecycle>,
}

impl IpcEventReceiver {
    /// Blocks until the next [`IpcEvent`] arrives or the daemon disconnects.
    pub fn recv(&self) -> Result<IpcEvent, IpcError> {
        self.rx.recv().map_err(|_| IpcError::Disconnected)
    }

    /// Returns the next pending [`IpcEvent`] without blocking, if any.
    pub fn try_recv(&self) -> Result<Option<IpcEvent>, IpcError> {
        match self.rx.try_recv() {
            Ok(ev) => Ok(Some(ev)),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err(IpcError::Disconnected),
        }
    }

    /// Waits up to `timeout` for the next [`IpcEvent`].
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Option<IpcEvent>, IpcError> {
        match self.rx.recv_timeout(timeout) {
            Ok(ev) => Ok(Some(ev)),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(IpcError::Disconnected),
        }
    }

    /// Returns a blocking iterator yielding [`IpcEvent`]s until disconnection.
    pub fn iter(&self) -> impl Iterator<Item = IpcEvent> + '_ {
        self.rx.iter()
    }
}

/// Active subscription connection supporting both typed/raw requests and
/// receiving daemon [`IpcEvent`]s.
///
/// Can be used directly or [`split`](Self::split) into an [`IpcClientWriter`]
/// and an [`IpcEventReceiver`] for separate request and event-loop threads.
pub struct IpcSubscription {
    writer: IpcClientWriter,
    events: IpcEventReceiver,
}

impl IpcSubscription {
    /// Returns a cloned [`IpcClientWriter`] sharing this subscribed connection.
    #[must_use]
    pub fn writer(&self) -> IpcClientWriter {
        self.writer.clone()
    }

    /// Splits this subscription into its request-sending and event-receiving
    /// halves for concurrent use across threads.
    #[must_use]
    pub fn split(self) -> (IpcClientWriter, IpcEventReceiver) {
        (self.writer, self.events)
    }

    /// Sends a request on the subscribed connection and waits for its matching
    /// [`daemon_response::Result`].
    pub fn request(&self, kind: client_message::Kind) -> Result<daemon_response::Result, IpcError> {
        self.writer.request(kind)
    }

    /// Queries the daemon's current status, focus, peers, and layout.
    pub fn status(&self) -> Result<StatusResponse, IpcError> {
        self.writer.status()
    }

    /// Lists trusted and LAN-discovered peers.
    pub fn list_peers(&self) -> Result<ListPeersResponse, IpcError> {
        self.writer.list_peers()
    }

    /// Opens the daemon's pairing window for `duration_secs` seconds.
    pub fn accept_pairing(&self, duration_secs: u32) -> Result<AcceptPairingResponse, IpcError> {
        self.writer.accept_pairing(duration_secs)
    }

    /// Initiates pairing with `target`.
    pub fn start_pairing(
        &self,
        target: impl Into<String>,
    ) -> Result<StartPairingResponse, IpcError> {
        self.writer.start_pairing(target)
    }

    /// Confirms or rejects an active pairing verification request.
    pub fn respond_pairing(&self, pairing_id: u64, accept: bool) -> Result<(), IpcError> {
        self.writer.respond_pairing(pairing_id, accept)
    }

    /// Switches keyboard and mouse focus to `target`.
    pub fn go_peer(&self, target: impl Into<String>) -> Result<(), IpcError> {
        self.writer.go_peer(target)
    }

    /// Returns keyboard and mouse focus to the local PC.
    pub fn go_home(&self) -> Result<(), IpcError> {
        self.writer.go_home()
    }

    /// Updates screen adjacency (`subject` `relation` `anchor`).
    pub fn set_layout(
        &self,
        subject: impl Into<String>,
        relation: LayoutRelation,
        anchor: impl Into<String>,
    ) -> Result<SetLayoutResponse, IpcError> {
        self.writer.set_layout(subject, relation, anchor)
    }

    /// Removes `target` from the trust store and layout.
    pub fn remove_peer(&self, target: impl Into<String>) -> Result<(), IpcError> {
        self.writer.remove_peer(target)
    }

    /// Runs a pointer-speed measurement window on `target` (`duration_secs == 0`
    /// uses the daemon default of 10s).
    pub fn measure_pointer(
        &self,
        target: impl Into<String>,
        duration_secs: u32,
    ) -> Result<MeasurePointerResponse, IpcError> {
        self.writer.measure_pointer(target, duration_secs)
    }

    /// Sets (`Some(factor)`) or resets (`None`) the pointer speed multiplier
    /// for `target`, either as a runtime override in memory (`save == false`) or
    /// persisted into `config.ctmt` (`save == true`).
    pub fn set_pointer_speed(
        &self,
        target: impl Into<String>,
        factor: Option<f64>,
        save: bool,
    ) -> Result<SetPointerSpeedResponse, IpcError> {
        self.writer.set_pointer_speed(target, factor, save)
    }

    /// Checks module configuration sections against currently connected modules.
    pub fn check_module_configs(
        &self,
        sections: Vec<ModuleConfigSection>,
    ) -> Result<CheckModuleConfigsResponse, IpcError> {
        ops::check_module_configs(|k| self.request(k), sections)
    }

    /// Updates a top-level module section in `config.ctmt` and triggers reload.
    pub fn set_module_config(
        &self,
        module_name: impl Into<String>,
        raw_cotomet: impl Into<String>,
    ) -> Result<SetModuleConfigResponse, IpcError> {
        ops::set_module_config(|k| self.request(k), module_name, raw_cotomet)
    }

    /// Queries the active remap rules, writable rule file path, and pause state.
    pub fn get_remap_rules(&self) -> Result<GetRemapRulesResponse, IpcError> {
        ops::get_remap_rules(|k| self.request(k))
    }

    /// Validates, persists, and hot-reloads the daemon's remap rules.
    pub fn set_remap_rules(
        &self,
        rules: Vec<RemapRule>,
    ) -> Result<SetRemapRulesResponse, IpcError> {
        ops::set_remap_rules(|k| self.request(k), rules)
    }

    /// Pauses or resumes runtime remapping without altering saved rule files.
    pub fn set_remap_paused(&self, paused: bool) -> Result<SetRemapPausedResponse, IpcError> {
        ops::set_remap_paused(|k| self.request(k), paused)
    }

    /// Injects a single key or shortcut chord into the locally focused application.
    pub fn inject_key_chord(&self, keys: Vec<String>) -> Result<(), IpcError> {
        ops::inject_key_chord(|k| self.request(k), keys)
    }

    /// Blocks until the next [`IpcEvent`] arrives or the daemon disconnects.
    pub fn recv_event(&self) -> Result<IpcEvent, IpcError> {
        self.events.recv()
    }

    /// Returns the next pending [`IpcEvent`] without blocking, if any.
    pub fn try_recv_event(&self) -> Result<Option<IpcEvent>, IpcError> {
        self.events.try_recv()
    }

    /// Waits up to `timeout` for the next [`IpcEvent`].
    pub fn recv_event_timeout(&self, timeout: Duration) -> Result<Option<IpcEvent>, IpcError> {
        self.events.recv_timeout(timeout)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use omniput_proto::ipc_wire::ipc::{
        FocusChangedEvent, FocusKind, FocusState, StatusResponse, SubscribeResponse, ipc_event,
    };

    use super::*;
    use crate::server::{IncomingRequest, IpcServer};

    #[test]
    fn connecting_without_a_daemon_says_so() {
        let ep = TempEndpoint::new("absent");
        match IpcClient::connect(&ep.endpoint) {
            Err(IpcError::DaemonNotRunning(at)) => assert_eq!(at, ep.endpoint.to_string()),
            Err(other) => panic!("expected DaemonNotRunning, got {other:?}"),
            Ok(_) => panic!("connected although no daemon is listening"),
        }
    }

    struct TempEndpoint {
        endpoint: IpcEndpoint,
        cleanup_dir: Option<PathBuf>,
    }

    impl TempEndpoint {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            #[cfg(unix)]
            {
                let dir = std::env::temp_dir().join(format!(
                    "omniput-ipc-test-{tag}-{}-{id}",
                    std::process::id()
                ));
                let sock = dir.join("ipc").join("test.sock");
                Self {
                    endpoint: IpcEndpoint::from_path(sock),
                    cleanup_dir: Some(dir),
                }
            }
            #[cfg(target_os = "windows")]
            {
                Self {
                    endpoint: IpcEndpoint::from_path(format!(
                        r"\\.\pipe\omniput-ipc-test-{tag}-{}-{id}",
                        std::process::id()
                    )),
                    cleanup_dir: None,
                }
            }
        }
    }

    impl Drop for TempEndpoint {
        fn drop(&mut self) {
            if let Some(dir) = &self.cleanup_dir {
                let _ = fs::remove_dir_all(dir);
            }
        }
    }

    #[test]
    fn request_response_and_remote_error_and_duplicate_bind() {
        let ep = TempEndpoint::new("req-resp");
        let (req_tx, req_rx) = mpsc::channel::<IncomingRequest>();
        let mut server = IpcServer::bind(ep.endpoint.clone(), req_tx).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let sock_mode = fs::metadata(ep.endpoint.as_path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(sock_mode, 0o600);
            let dir_mode = fs::metadata(ep.endpoint.as_path().parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
        }

        // Duplicate bind on an active endpoint must fail with AlreadyRunning.
        let (dup_tx, _dup_rx) = mpsc::channel();
        let dup = IpcServer::bind(ep.endpoint.clone(), dup_tx);
        assert!(matches!(dup, Err(IpcError::AlreadyRunning(_))));

        let handler = thread::spawn(move || {
            while let Ok(req) = req_rx.recv() {
                let id = req.message.request_id;
                match req.message.kind {
                    Some(client_message::Kind::GetStatus(_)) => {
                        req.reply.send_result(
                            id,
                            daemon_response::Result::Status(StatusResponse {
                                local_name: "laptop".into(),
                                local_fingerprint: "abcd".into(),
                                listen_addr: "127.0.0.1:24950".into(),
                                focus: Some(FocusState {
                                    kind: FocusKind::Local as i32,
                                    peer_name: String::new(),
                                    peer_fingerprint: String::new(),
                                }),
                                ..Default::default()
                            }),
                        );
                    }
                    Some(client_message::Kind::GoPeer(gp)) if gp.target == "ambiguous" => {
                        req.reply.send_error_response(
                            id,
                            omniput_proto::ipc_wire::ipc::ErrorResponse {
                                message: "ambiguous PC `windows`".into(),
                                code: ErrorCode::AmbiguousTarget as i32,
                                query: "windows".into(),
                                candidates: vec![
                                    omniput_proto::ipc_wire::ipc::TargetCandidate {
                                        name: "windows".into(),
                                        fingerprint: "5e9b".repeat(8),
                                        online: true,
                                        is_local: false,
                                    },
                                    omniput_proto::ipc_wire::ipc::TargetCandidate {
                                        name: "windows".into(),
                                        fingerprint: "badd".repeat(8),
                                        online: false,
                                        is_local: false,
                                    },
                                ],
                                path: String::new(),
                            },
                        );
                    }
                    Some(client_message::Kind::GoPeer(_)) => {
                        req.reply.send_error(id, "unknown peer");
                    }
                    Some(client_message::Kind::SetPointerSpeed(sp)) if sp.target == "nopath" => {
                        req.reply.send_error_response(
                            id,
                            omniput_proto::ipc_wire::ipc::ErrorResponse {
                                message: "no config path".into(),
                                code: ErrorCode::ConfigPathUnavailable as i32,
                                ..Default::default()
                            },
                        );
                    }
                    Some(client_message::Kind::SetPointerSpeed(sp)) if sp.target == "badcfg" => {
                        req.reply.send_error_response(
                            id,
                            omniput_proto::ipc_wire::ipc::ErrorResponse {
                                message: "invalid config".into(),
                                code: ErrorCode::ConfigInvalid as i32,
                                path: "/tmp/config.ctmt".into(),
                                ..Default::default()
                            },
                        );
                    }
                    Some(client_message::Kind::SetPointerSpeed(sp)) if sp.target == "ioerr" => {
                        req.reply.send_error_response(
                            id,
                            omniput_proto::ipc_wire::ipc::ErrorResponse {
                                message: "permission denied".into(),
                                code: ErrorCode::ConfigWriteFailed as i32,
                                path: "/tmp/config.ctmt".into(),
                                ..Default::default()
                            },
                        );
                    }
                    _ => req.reply.send_ok(id),
                }
            }
        });

        let mut client = IpcClient::connect(&ep.endpoint).unwrap();
        let st = client.status().unwrap();
        assert_eq!(st.local_name, "laptop");

        let err = client.go_peer("missing").unwrap_err();
        assert!(matches!(err, IpcError::Remote(ref m) if m == "unknown peer"));

        let amb = client.go_peer("ambiguous").unwrap_err();
        assert!(matches!(
            amb,
            IpcError::AmbiguousTarget {
                ref query,
                ref candidates,
                ..
            } if query == "windows" && candidates.len() == 2 && candidates[0].online && !candidates[1].online
        ));

        assert!(matches!(
            client.set_pointer_speed("nopath", Some(1.5), true),
            Err(IpcError::ConfigPathUnavailable { ref message }) if message == "no config path"
        ));
        assert!(matches!(
            client.set_pointer_speed("badcfg", Some(1.5), true),
            Err(IpcError::ConfigInvalid { ref path, .. }) if path == "/tmp/config.ctmt"
        ));
        assert!(matches!(
            client.set_pointer_speed("ioerr", Some(1.5), true),
            Err(IpcError::ConfigWriteFailed { ref path, .. }) if path == "/tmp/config.ctmt"
        ));

        client.go_home().unwrap();
        drop(client);

        server.shutdown();
        let _ = handler.join();
    }

    #[test]
    fn subscription_demultiplexes_concurrent_requests_and_events_and_cleans_up_on_drop() {
        let ep = TempEndpoint::new("sub-split");
        let (req_tx, req_rx) = mpsc::channel::<IncomingRequest>();
        let mut server = IpcServer::bind(ep.endpoint.clone(), req_tx).unwrap();

        let handler = thread::spawn(move || {
            let mut sub_client = None;
            while let Ok(req) = req_rx.recv() {
                let id = req.message.request_id;
                match req.message.kind {
                    Some(client_message::Kind::Subscribe(_)) => {
                        req.reply.send_result(
                            id,
                            daemon_response::Result::Subscribe(SubscribeResponse {}),
                        );
                        // Push an event immediately after subscribing.
                        assert!(req.reply.send_event(&IpcEvent {
                            kind: Some(ipc_event::Kind::FocusChanged(FocusChangedEvent {
                                focus: Some(FocusState {
                                    kind: FocusKind::Remote as i32,
                                    peer_name: "desktop".into(),
                                    peer_fingerprint: "ff".into(),
                                }),
                                ..Default::default()
                            })),
                        }));
                        sub_client = Some(req.reply);
                    }
                    Some(client_message::Kind::GoHome(_)) => {
                        if let Some(c) = &sub_client {
                            c.send_event(&IpcEvent {
                                kind: Some(ipc_event::Kind::FocusChanged(FocusChangedEvent {
                                    focus: Some(FocusState {
                                        kind: FocusKind::Local as i32,
                                        peer_name: String::new(),
                                        peer_fingerprint: String::new(),
                                    }),
                                    ..Default::default()
                                })),
                            });
                        }
                        req.reply.send_ok(id);
                    }
                    _ => req.reply.send_ok(id),
                }
            }
        });

        let sub = IpcClient::connect(&ep.endpoint)
            .unwrap()
            .subscribe()
            .unwrap();
        let (writer, events) = sub.split();

        // First event pushed on subscribe must arrive cleanly on `events`.
        let ev1 = events
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .expect("expected initial FocusChanged event");
        assert!(matches!(
            ev1.kind,
            Some(ipc_event::Kind::FocusChanged(fc))
                if fc.focus.as_ref().is_some_and(|f| f.peer_name == "desktop")
        ));

        // Sending a request while an event is triggered in parallel must deliver both.
        let writer_thread = thread::spawn(move || {
            writer.go_home().unwrap();
            writer
        });
        let ev2 = events
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .expect("expected FocusChanged(Local) event");
        assert!(matches!(
            ev2.kind,
            Some(ipc_event::Kind::FocusChanged(fc))
                if fc.focus.as_ref().is_some_and(|f| f.kind == FocusKind::Local as i32)
        ));
        let writer = writer_thread.join().unwrap();

        // Dropping both halves must close the stream and join the reader thread without hanging.
        drop(writer);
        drop(events);

        server.shutdown();
        let _ = handler.join();
    }

    #[test]
    fn disconnect_channel_reports_closed_client_id() {
        let ep = TempEndpoint::new("disc-id");
        let (req_tx, req_rx) = mpsc::channel::<IncomingRequest>();
        let (disc_tx, disc_rx) = mpsc::channel::<u64>();
        let mut server =
            IpcServer::bind_with_disconnect(ep.endpoint.clone(), req_tx, Some(disc_tx)).unwrap();

        let responder = thread::spawn(move || {
            let req = req_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            let id = req.reply.id();
            req.reply.send_result(
                req.message.request_id,
                daemon_response::Result::Subscribe(SubscribeResponse {}),
            );
            id
        });

        let client = IpcClient::connect(&ep.endpoint).unwrap();
        let sub = client.subscribe().unwrap();
        let seen_id = responder.join().unwrap();

        drop(sub);
        let closed_id = disc_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(closed_id, seen_id);
        server.shutdown();
    }
}
