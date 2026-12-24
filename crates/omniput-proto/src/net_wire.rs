//! Protobuf wire representation for network control and handshake messages.
//!
//! Generated from `proto/net.proto` (`omniput.net.v1`). Kept strictly separate
//! from `omniput.input.v1` ([`crate::wire`]) so the input hot path stays
//! isolated and independently replaceable.

use prost::Message;

use crate::wire::{WireError, encode_message_into};

/// Generated protobuf types for package `omniput.net.v1`.
pub mod net {
    include!(concat!(env!("OUT_DIR"), "/omniput.net.v1.rs"));
}

/// Encodes a [`net::HandshakePacket`] into a caller-reused buffer.
pub fn encode_handshake_into(
    msg: &net::HandshakePacket,
    buf: &mut Vec<u8>,
) -> Result<(), WireError> {
    encode_message_into(msg, buf)
}

/// Decodes a [`net::HandshakePacket`] from serialized bytes.
pub fn decode_handshake(bytes: &[u8]) -> Result<net::HandshakePacket, WireError> {
    Ok(net::HandshakePacket::decode(bytes)?)
}

/// Encodes a [`net::HandshakeReject`] into a caller-reused buffer.
pub fn encode_handshake_reject_into(
    msg: &net::HandshakeReject,
    buf: &mut Vec<u8>,
) -> Result<(), WireError> {
    encode_message_into(msg, buf)
}

/// Decodes a [`net::HandshakeReject`] from serialized bytes.
pub fn decode_handshake_reject(bytes: &[u8]) -> Result<net::HandshakeReject, WireError> {
    Ok(net::HandshakeReject::decode(bytes)?)
}

/// Encodes [`net::PairMetadata`] into a caller-reused buffer.
pub fn encode_pair_metadata_into(
    msg: &net::PairMetadata,
    buf: &mut Vec<u8>,
) -> Result<(), WireError> {
    encode_message_into(msg, buf)
}

/// Decodes [`net::PairMetadata`] from serialized bytes.
pub fn decode_pair_metadata(bytes: &[u8]) -> Result<net::PairMetadata, WireError> {
    Ok(net::PairMetadata::decode(bytes)?)
}

/// Encodes a [`net::ControlPacket`] into a caller-reused buffer.
pub fn encode_control_into(msg: &net::ControlPacket, buf: &mut Vec<u8>) -> Result<(), WireError> {
    encode_message_into(msg, buf)
}

/// Decodes a [`net::ControlPacket`] from serialized bytes.
pub fn decode_control(bytes: &[u8]) -> Result<net::ControlPacket, WireError> {
    Ok(net::ControlPacket::decode(bytes)?)
}

/// Decodes a [`net::ControlPacket`] into a caller-provided struct, reusing its
/// internal allocations (`out.clear()` before decoding).
pub fn decode_control_into(bytes: &[u8], out: &mut net::ControlPacket) -> Result<(), WireError> {
    out.clear();
    out.merge(bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_and_control_round_trip() {
        let mut buf = Vec::with_capacity(128);

        let hs = net::HandshakePacket {
            protocol_version: 1,
            pattern: net::HandshakePattern::Kk as i32,
            step: 1,
            sender_session_id: 0x1234_5678,
            target_session_id: 0,
            sender_static_key: vec![0xAB; 32],
            noise_payload: vec![1, 2, 3, 4],
        };
        encode_handshake_into(&hs, &mut buf).unwrap();
        assert_eq!(decode_handshake(&buf).unwrap(), hs);

        let rej = net::HandshakeReject {
            protocol_version: 1,
            target_session_id: 0x1234_5678,
            reason: net::RejectReason::PairingClosed as i32,
        };
        encode_handshake_reject_into(&rej, &mut buf).unwrap();
        assert_eq!(decode_handshake_reject(&buf).unwrap(), rej);

        let meta = net::PairMetadata {
            protocol_version: 1,
            device_name: "workstation".to_string(),
            group_id: "grp-1".to_string(),
            group_name: "default".to_string(),
        };
        encode_pair_metadata_into(&meta, &mut buf).unwrap();
        assert_eq!(decode_pair_metadata(&buf).unwrap(), meta);

        let sync = net::ControlPacket {
            kind: Some(net::control_packet::Kind::StateSync(net::GroupStateSync {
                sync_seq: 3,
                group: Some(net::NetGroupInfo {
                    id: "grp-1".to_string(),
                    name: "default".to_string(),
                }),
                lamport: 5,
                members: vec![net::NetGroupMember {
                    fingerprint: "aa".repeat(16),
                    name: "workstation".to_string(),
                    public_key: vec![0x33; 32],
                    introduced_by: String::new(),
                    removed: false,
                    stamp: Some(net::NetSyncStamp {
                        seq: 2,
                        actor: "aa".repeat(16),
                    }),
                    addr_hints: vec!["127.0.0.1:24950".to_string()],
                    addrs_stamp: Some(net::NetSyncStamp {
                        seq: 2,
                        actor: "aa".repeat(16),
                    }),
                    position: Some(net::NetMemberPosition {
                        x: -1920,
                        y: 40,
                        stamp: None,
                    }),
                    displays: Some(net::NetMemberDisplays {
                        list: vec![net::NetMemberDisplay {
                            name: "DP-1".to_string(),
                            x: -1920,
                            y: 0,
                            width: 1920,
                            height: 1080,
                        }],
                        stamp: None,
                    }),
                }],
            })),
        };
        encode_control_into(&sync, &mut buf).unwrap();
        let mut decoded_sync = net::ControlPacket::default();
        decode_control_into(&buf, &mut decoded_sync).unwrap();
        assert_eq!(decoded_sync, sync);

        let ctrl = net::ControlPacket {
            kind: Some(net::control_packet::Kind::Ping(net::Ping {
                seq: 7,
                timestamp_nanos: 999_000,
            })),
        };
        encode_control_into(&ctrl, &mut buf).unwrap();
        let mut decoded = net::ControlPacket::default();
        decode_control_into(&buf, &mut decoded).unwrap();
        assert_eq!(decoded, ctrl);

        let enter = net::ControlPacket {
            kind: Some(net::control_packet::Kind::FocusEnter(net::FocusEnter {
                seq: 11,
                entry: Some(net::NetBorderPoint {
                    edge: net::NetEdge::Left as i32,
                    x: -1920,
                    y: 375,
                }),
            })),
        };
        encode_control_into(&enter, &mut buf).unwrap();
        decode_control_into(&buf, &mut decoded).unwrap();
        assert_eq!(decoded, enter);

        let reached = net::ControlPacket {
            kind: Some(net::control_packet::Kind::EdgeReached(net::EdgeReached {
                seq: 4,
                at: Some(net::NetBorderPoint {
                    edge: net::NetEdge::Left as i32,
                    x: 0,
                    y: 625,
                }),
            })),
        };
        encode_control_into(&reached, &mut buf).unwrap();
        decode_control_into(&buf, &mut decoded).unwrap();
        assert_eq!(decoded, reached);

        let ptr_settings = net::ControlPacket {
            kind: Some(net::control_packet::Kind::PointerSettingsUpdate(
                net::PointerSettingsUpdate {
                    seq: 3,
                    settings: Some(net::NetPointerSettings {
                        os: "hyprland".to_string(),
                        windows: None,
                        hyprland: Some(net::NetHyprlandPointerSettings {
                            sensitivity: -0.25,
                            sensitivity_set: true,
                            accel_profile: "flat".to_string(),
                            accel_profile_set: true,
                            devices: vec![net::NetHyprlandDevicePointer {
                                name: "logitech-mouse".to_string(),
                                default_speed: 0.0,
                                has_default_speed: true,
                                sensitivity: 0.1,
                                sensitivity_set: true,
                                accel_profile: "flat".to_string(),
                                accel_profile_set: true,
                            }],
                        }),
                        outputs: vec![net::NetScreenOutput {
                            name: "DP-1".to_string(),
                            x: 0,
                            y: 0,
                            width: 2560,
                            height: 1440,
                            scale: 1.25,
                            dpi: 120,
                            primary: true,
                        }],
                    }),
                },
            )),
        };
        encode_control_into(&ptr_settings, &mut buf).unwrap();
        decode_control_into(&buf, &mut decoded).unwrap();
        assert_eq!(decoded, ptr_settings);

        let measure_res = net::ControlPacket {
            kind: Some(net::control_packet::Kind::PointerMeasureResult(
                net::PointerMeasureResult {
                    session_id: 9,
                    ok: true,
                    error: String::new(),
                    duration_ms: 10_000,
                    total_samples: 42,
                    excluded_clamped_samples: 2,
                    buckets: vec![net::NetPointerSpeedBucket {
                        label: "slow (<0.5)".to_string(),
                        min_cps: 0.0,
                        max_cps: 0.5,
                        has_max: true,
                        sample_count: 10,
                        x_samples: 10,
                        y_samples: 4,
                        x_px_per_count: 1.0,
                        has_x_ratio: true,
                        y_px_per_count: 1.0,
                        has_y_ratio: true,
                        overall_px_per_count: 1.0,
                        has_overall_ratio: true,
                    }],
                    verdict: net::NetAccelVerdict::NoAcceleration as i32,
                    slow_px_per_count: 1.0,
                    has_slow_ratio: true,
                    fast_px_per_count: 1.02,
                    has_fast_ratio: true,
                    tolerance_ratio: 0.15,
                    outputs: Vec::new(),
                    settings: None,
                },
            )),
        };
        encode_control_into(&measure_res, &mut buf).unwrap();
        decode_control_into(&buf, &mut decoded).unwrap();
        assert_eq!(decoded, measure_res);

        let prep = net::ControlPacket {
            kind: Some(net::control_packet::Kind::PairPrepare(net::PairPrepare {
                refused: false,
                refuse_reason: String::new(),
                replaces: vec![net::PairConflictMember {
                    name: "windows".to_string(),
                    fingerprint: "ba".repeat(16),
                    online: false,
                }],
            })),
        };
        encode_control_into(&prep, &mut buf).unwrap();
        decode_control_into(&buf, &mut decoded).unwrap();
        assert_eq!(decoded, prep);

        let fret = net::ControlPacket {
            kind: Some(net::control_packet::Kind::FocusReturn(net::FocusReturn {
                seq: 12,
                reason: net::FocusReturnReason::HigherIntegrityForeground as i32,
            })),
        };
        encode_control_into(&fret, &mut buf).unwrap();
        decode_control_into(&buf, &mut decoded).unwrap();
        assert_eq!(decoded, fret);

        let fret_ack = net::ControlPacket {
            kind: Some(net::control_packet::Kind::FocusReturnAck(
                net::FocusReturnAck { seq: 12 },
            )),
        };
        encode_control_into(&fret_ack, &mut buf).unwrap();
        decode_control_into(&buf, &mut decoded).unwrap();
        assert_eq!(decoded, fret_ack);

        let mod_presence = net::ControlPacket {
            kind: Some(net::control_packet::Kind::ModulePresenceUpdate(
                net::ModulePresenceUpdate {
                    seq: 4,
                    modules: vec![net::NetModuleInfo {
                        name: "clipboard".into(),
                        protocol_version: 1,
                    }],
                },
            )),
        };
        encode_control_into(&mod_presence, &mut buf).unwrap();
        decode_control_into(&buf, &mut decoded).unwrap();
        assert_eq!(decoded, mod_presence);

        let blob_chunk = net::ControlPacket {
            kind: Some(net::control_packet::Kind::ModuleBlobChunk(
                net::ModuleBlobChunk {
                    transfer_id: 99,
                    chunk_index: 3,
                    data: vec![0x5A; 16],
                },
            )),
        };
        encode_control_into(&blob_chunk, &mut buf).unwrap();
        decode_control_into(&buf, &mut decoded).unwrap();
        assert_eq!(decoded, blob_chunk);
    }
}
