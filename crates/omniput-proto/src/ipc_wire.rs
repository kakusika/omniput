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
                    place: Some(ipc::set_layout_request::Place::Beside(ipc::LayoutBeside {
                        relation: ipc::LayoutRelation::LeftOf as i32,
                        anchor: "desktop".into(),
                    })),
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

    #[test]
    fn remap_rules_ipc_messages_round_trip() {
        let mut buf = Vec::new();
        let sample_rules = vec![
            ipc::RemapRule {
                name: "local-caps".into(),
                when: Vec::new(),
                actions: vec![ipc::RemapAction {
                    kind: Some(ipc::remap_action::Kind::Remap(ipc::RemapActionRemap {
                        from_key: "CapsLock".into(),
                        to_key: "Esc".into(),
                    })),
                }],
            },
            ipc::RemapRule {
                name: "win-mods".into(),
                when: vec![ipc::RemapCondition {
                    kind: Some(ipc::remap_condition::Kind::ToPc("windows".into())),
                }],
                actions: vec![ipc::RemapAction {
                    kind: Some(ipc::remap_action::Kind::Swap(ipc::RemapActionSwap {
                        key_a: "LeftCtrl".into(),
                        key_b: "LeftMeta".into(),
                    })),
                }],
            },
            ipc::RemapRule {
                name: "advanced".into(),
                when: vec![
                    ipc::RemapCondition {
                        kind: Some(ipc::remap_condition::Kind::App("firefox".into())),
                    },
                    ipc::RemapCondition {
                        kind: Some(ipc::remap_condition::Kind::NotCond(Box::new(
                            ipc::RemapCondition {
                                kind: Some(ipc::remap_condition::Kind::Device("Wacom*".into())),
                            },
                        ))),
                    },
                ],
                actions: vec![
                    ipc::RemapAction {
                        kind: Some(ipc::remap_action::Kind::Map(ipc::RemapActionMap {
                            chord: vec!["LeftCtrl".into(), "N".into()],
                            to_key: "Down".into(),
                        })),
                    },
                    ipc::RemapAction {
                        kind: Some(ipc::remap_action::Kind::TapHold(ipc::RemapActionTapHold {
                            from_key: "Space".into(),
                            tap_key: "Space".into(),
                            hold: Some(ipc::remap_action_tap_hold::Hold::HoldLayer("nav".into())),
                            ms: 200,
                            has_ms: true,
                        })),
                    },
                    ipc::RemapAction {
                        kind: Some(ipc::remap_action::Kind::LayerHold(
                            ipc::RemapActionLayerHold {
                                from_key: "RightAlt".into(),
                                layer: "nav".into(),
                            },
                        )),
                    },
                    ipc::RemapAction {
                        kind: Some(ipc::remap_action::Kind::LayerToggle(
                            ipc::RemapActionLayerToggle {
                                from_key: "ScrollLock".into(),
                                layer: "num".into(),
                            },
                        )),
                    },
                ],
            },
            ipc::RemapRule {
                name: "nav-arrows".into(),
                when: vec![ipc::RemapCondition {
                    kind: Some(ipc::remap_condition::Kind::Layer("nav".into())),
                }],
                actions: vec![ipc::RemapAction {
                    kind: Some(ipc::remap_action::Kind::Remap(ipc::RemapActionRemap {
                        from_key: "H".into(),
                        to_key: "Left".into(),
                    })),
                }],
            },
        ];

        let get_req = ipc::ClientMessage {
            request_id: 301,
            kind: Some(ipc::client_message::Kind::GetRemapRules(
                ipc::GetRemapRulesRequest {},
            )),
        };
        encode_client_message_into(&get_req, &mut buf).unwrap();
        assert_eq!(decode_client_message(&buf).unwrap(), get_req);

        let get_resp = ipc::DaemonMessage {
            kind: Some(ipc::daemon_message::Kind::Response(ipc::DaemonResponse {
                request_id: 301,
                result: Some(ipc::daemon_response::Result::GetRemapRules(
                    ipc::GetRemapRulesResponse {
                        rules_path: "/home/user/.config/omniput/rules.ctmt".into(),
                        paused: false,
                        rules: sample_rules.clone(),
                    },
                )),
            })),
        };
        encode_daemon_message_into(&get_resp, &mut buf).unwrap();
        assert_eq!(decode_daemon_message(&buf).unwrap(), get_resp);

        let set_req = ipc::ClientMessage {
            request_id: 302,
            kind: Some(ipc::client_message::Kind::SetRemapRules(
                ipc::SetRemapRulesRequest {
                    rules: sample_rules.clone(),
                },
            )),
        };
        encode_client_message_into(&set_req, &mut buf).unwrap();
        assert_eq!(decode_client_message(&buf).unwrap(), set_req);

        let set_resp = ipc::DaemonMessage {
            kind: Some(ipc::daemon_message::Kind::Response(ipc::DaemonResponse {
                request_id: 302,
                result: Some(ipc::daemon_response::Result::SetRemapRules(
                    ipc::SetRemapRulesResponse {
                        saved_path: "/home/user/.config/omniput/rules.ctmt".into(),
                        paused: false,
                        rules: sample_rules.clone(),
                    },
                )),
            })),
        };
        encode_daemon_message_into(&set_resp, &mut buf).unwrap();
        assert_eq!(decode_daemon_message(&buf).unwrap(), set_resp);

        let pause_req = ipc::ClientMessage {
            request_id: 303,
            kind: Some(ipc::client_message::Kind::SetRemapPaused(
                ipc::SetRemapPausedRequest { paused: true },
            )),
        };
        encode_client_message_into(&pause_req, &mut buf).unwrap();
        assert_eq!(decode_client_message(&buf).unwrap(), pause_req);

        let pause_resp = ipc::DaemonMessage {
            kind: Some(ipc::daemon_message::Kind::Response(ipc::DaemonResponse {
                request_id: 303,
                result: Some(ipc::daemon_response::Result::SetRemapPaused(
                    ipc::SetRemapPausedResponse { paused: true },
                )),
            })),
        };
        encode_daemon_message_into(&pause_resp, &mut buf).unwrap();
        assert_eq!(decode_daemon_message(&buf).unwrap(), pause_resp);

        let changed_ev = ipc::DaemonMessage {
            kind: Some(ipc::daemon_message::Kind::Event(ipc::IpcEvent {
                kind: Some(ipc::ipc_event::Kind::RemapRulesChanged(
                    ipc::RemapRulesChangedEvent {
                        rules_path: "/home/user/.config/omniput/rules.ctmt".into(),
                        paused: true,
                        rules: sample_rules,
                    },
                )),
            })),
        };
        encode_daemon_message_into(&changed_ev, &mut buf).unwrap();
        assert_eq!(decode_daemon_message(&buf).unwrap(), changed_ev);
    }

    #[test]
    fn inject_key_chord_ipc_message_round_trip() {
        let mut buf = Vec::new();
        let req = ipc::ClientMessage {
            request_id: 304,
            kind: Some(ipc::client_message::Kind::InjectKeyChord(
                ipc::InjectKeyChordRequest {
                    keys: vec!["LeftCtrl".into(), "LeftShift".into(), "P".into()],
                },
            )),
        };
        encode_client_message_into(&req, &mut buf).unwrap();
        assert_eq!(decode_client_message(&buf).unwrap(), req);

        let resp = ipc::DaemonMessage {
            kind: Some(ipc::daemon_message::Kind::Response(ipc::DaemonResponse {
                request_id: 304,
                result: Some(ipc::daemon_response::Result::Ok(ipc::OkResponse {})),
            })),
        };
        encode_daemon_message_into(&resp, &mut buf).unwrap();
        assert_eq!(decode_daemon_message(&buf).unwrap(), resp);
    }
}
