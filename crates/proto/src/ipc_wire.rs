//! Protobuf wire representation for local IPC (`omniput.ipc.v1`).
//!
//! Generated from `proto/ipc.proto`. Length-prefixed framing and local
//! transports live in `omniput-ipc`.

use prost::Message;

use crate::wire::{WireError, encode_message_into};

/// Generated protobuf types for package `omniput.ipc.v1`.
#[allow(clippy::large_enum_variant)]
pub mod ipc {
    include!(concat!(env!("OUT_DIR"), "/omniput.ipc.v1.rs"));
}

/// Encodes a [`ipc::ClientMessage`] into a caller-reused buffer.
pub fn encode_client_message_into(
    msg: &ipc::ClientMessage,
    buf: &mut Vec<u8>,
) -> Result<(), WireError> {
    encode_message_into(msg, buf)
}

/// Decodes a [`ipc::ClientMessage`] from serialized bytes.
pub fn decode_client_message(bytes: &[u8]) -> Result<ipc::ClientMessage, WireError> {
    Ok(ipc::ClientMessage::decode(bytes)?)
}

/// Encodes a [`ipc::DaemonMessage`] into a caller-reused buffer.
pub fn encode_daemon_message_into(
    msg: &ipc::DaemonMessage,
    buf: &mut Vec<u8>,
) -> Result<(), WireError> {
    encode_message_into(msg, buf)
}

/// Decodes a [`ipc::DaemonMessage`] from serialized bytes.
pub fn decode_daemon_message(bytes: &[u8]) -> Result<ipc::DaemonMessage, WireError> {
    Ok(ipc::DaemonMessage::decode(bytes)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_and_daemon_messages_round_trip() {
        let mut buf = Vec::new();
        let req = ipc::ClientMessage {
            request_id: 42,
            kind: Some(ipc::client_message::Kind::SetLayout(
                ipc::SetLayoutRequest {
                    subject: "laptop".into(),
                    relation: ipc::LayoutRelation::LeftOf as i32,
                    anchor: "desktop".into(),
                },
            )),
        };
        encode_client_message_into(&req, &mut buf).unwrap();
        assert_eq!(decode_client_message(&buf).unwrap(), req);

        let resp = ipc::DaemonMessage {
            kind: Some(ipc::daemon_message::Kind::Event(ipc::IpcEvent {
                kind: Some(ipc::ipc_event::Kind::PairingRequested(
                    ipc::PairingRequestedEvent {
                        pairing_id: 7,
                        peer_name: "desktop".into(),
                        peer_fingerprint: "aa".repeat(16),
                        addr: "127.0.0.1:24950".into(),
                        code: "123456".into(),
                        replaces: vec![ipc::PairingReplacement {
                            name: "desktop".into(),
                            fingerprint: "bb".repeat(16),
                            online: false,
                        }],
                    },
                )),
            })),
        };
        encode_daemon_message_into(&resp, &mut buf).unwrap();
        assert_eq!(decode_daemon_message(&buf).unwrap(), resp);

        let mreq = ipc::ClientMessage {
            request_id: 99,
            kind: Some(ipc::client_message::Kind::MeasurePointer(
                ipc::MeasurePointerRequest {
                    target: "desktop".into(),
                    duration_secs: 10,
                },
            )),
        };
        encode_client_message_into(&mreq, &mut buf).unwrap();
        assert_eq!(decode_client_message(&buf).unwrap(), mreq);

        let mresp = ipc::DaemonMessage {
            kind: Some(ipc::daemon_message::Kind::Response(ipc::DaemonResponse {
                request_id: 99,
                result: Some(ipc::daemon_response::Result::MeasurePointer(
                    ipc::MeasurePointerResponse {
                        peer_name: "desktop".into(),
                        peer_fingerprint: "bb".repeat(16),
                        duration_ms: 10_000,
                        total_samples: 25,
                        excluded_clamped_samples: 1,
                        buckets: Vec::new(),
                        verdict: ipc::AccelVerdict::AccelerationApplied as i32,
                        slow_px_per_count: 0.8,
                        has_slow_ratio: true,
                        fast_px_per_count: 2.1,
                        has_fast_ratio: true,
                        tolerance_ratio: 0.15,
                        outputs: Vec::new(),
                        pointer_settings: None,
                    },
                )),
            })),
        };
        encode_daemon_message_into(&mresp, &mut buf).unwrap();
        assert_eq!(decode_daemon_message(&buf).unwrap(), mresp);

        let err_resp = ipc::DaemonMessage {
            kind: Some(ipc::daemon_message::Kind::Response(ipc::DaemonResponse {
                request_id: 100,
                result: Some(ipc::daemon_response::Result::Error(ipc::ErrorResponse {
                    message: "ambiguous".into(),
                    code: ipc::ErrorCode::AmbiguousTarget as i32,
                    query: "windows".into(),
                    candidates: vec![ipc::TargetCandidate {
                        name: "windows".into(),
                        fingerprint: "5e9b".repeat(8),
                        online: true,
                        is_local: false,
                    }],
                    path: String::new(),
                })),
            })),
        };
        encode_daemon_message_into(&err_resp, &mut buf).unwrap();
        assert_eq!(decode_daemon_message(&buf).unwrap(), err_resp);

        let cfg_err_resp = ipc::DaemonMessage {
            kind: Some(ipc::daemon_message::Kind::Response(ipc::DaemonResponse {
                request_id: 102,
                result: Some(ipc::daemon_response::Result::Error(ipc::ErrorResponse {
                    message: "cannot save config".into(),
                    code: ipc::ErrorCode::ConfigPathUnavailable as i32,
                    query: String::new(),
                    candidates: Vec::new(),
                    path: "/tmp/config.ctmt".into(),
                })),
            })),
        };
        encode_daemon_message_into(&cfg_err_resp, &mut buf).unwrap();
        assert_eq!(decode_daemon_message(&buf).unwrap(), cfg_err_resp);

        let ret_ev = ipc::DaemonMessage {
            kind: Some(ipc::daemon_message::Kind::Event(ipc::IpcEvent {
                kind: Some(ipc::ipc_event::Kind::FocusReturned(
                    ipc::FocusReturnedEvent {
                        from_peer_name: "winbox".into(),
                        from_peer_fingerprint: "cc".repeat(16),
                        reason: ipc::FocusReturnReason::TargetHigherIntegrity as i32,
                        detail: "foreground process has higher integrity level".into(),
                        centered_cursor: true,
                    },
                )),
            })),
        };
        encode_daemon_message_into(&ret_ev, &mut buf).unwrap();
        assert_eq!(decode_daemon_message(&buf).unwrap(), ret_ev);

        let speed_req = ipc::ClientMessage {
            request_id: 101,
            kind: Some(ipc::client_message::Kind::SetPointerSpeed(
                ipc::SetPointerSpeedRequest {
                    target: "windows".into(),
                    reset: false,
                    factor: 1.4,
                    save: true,
                },
            )),
        };
        encode_client_message_into(&speed_req, &mut buf).unwrap();
        assert_eq!(decode_client_message(&buf).unwrap(), speed_req);

        let speed_resp = ipc::DaemonMessage {
            kind: Some(ipc::daemon_message::Kind::Response(ipc::DaemonResponse {
                request_id: 101,
                result: Some(ipc::daemon_response::Result::SetPointerSpeed(
                    ipc::SetPointerSpeedResponse {
                        peer_name: "windows".into(),
                        peer_fingerprint: "cc".repeat(16),
                        effective_factor: 1.4,
                        source: ipc::ConfigValueSource::Base as i32,
                        config_factor: 1.4,
                        has_config_factor: true,
                        saved: false,
                        saved_path: String::new(),
                        source_file: "/nix/store/aaa-omniput-base.ctmt".into(),
                    },
                )),
            })),
        };
        encode_daemon_message_into(&speed_resp, &mut buf).unwrap();
        assert_eq!(decode_daemon_message(&buf).unwrap(), speed_resp);

        let cfg_err = ipc::DaemonMessage {
            kind: Some(ipc::daemon_message::Kind::Event(ipc::IpcEvent {
                kind: Some(ipc::ipc_event::Kind::ConfigReloadFailed(
                    ipc::ConfigReloadFailedEvent {
                        file_path: "/tmp/config.ctmt".into(),
                        line: 3,
                        column: 5,
                        has_location: true,
                        message: "unexpected token".into(),
                    },
                )),
            })),
        };
        encode_daemon_message_into(&cfg_err, &mut buf).unwrap();
        assert_eq!(decode_daemon_message(&buf).unwrap(), cfg_err);

        let reg_req = ipc::ClientMessage {
            request_id: 201,
            kind: Some(ipc::client_message::Kind::RegisterModule(
                ipc::RegisterModuleRequest {
                    name: "clipboard".into(),
                    protocol_version: 1,
                    max_blob_bytes: 32 * 1024 * 1024,
                },
            )),
        };
        encode_client_message_into(&reg_req, &mut buf).unwrap();
        assert_eq!(decode_client_message(&buf).unwrap(), reg_req);

        let focus_ev = ipc::DaemonMessage {
            kind: Some(ipc::daemon_message::Kind::Event(ipc::IpcEvent {
                kind: Some(ipc::ipc_event::Kind::FocusChanged(ipc::FocusChangedEvent {
                    focus: Some(ipc::FocusState {
                        kind: ipc::FocusKind::Remote as i32,
                        peer_name: "desktop".into(),
                        peer_fingerprint: "bb".repeat(16),
                    }),
                    from: Some(ipc::FocusEndpoint {
                        name: "laptop".into(),
                        fingerprint: "aa".repeat(16),
                        is_local: true,
                    }),
                    to: Some(ipc::FocusEndpoint {
                        name: "desktop".into(),
                        fingerprint: "bb".repeat(16),
                        is_local: false,
                    }),
                    reason: ipc::FocusChangeReason::EdgeCrossing as i32,
                    detail: String::new(),
                })),
            })),
        };
        encode_daemon_message_into(&focus_ev, &mut buf).unwrap();
        assert_eq!(decode_daemon_message(&buf).unwrap(), focus_ev);
    }
}
