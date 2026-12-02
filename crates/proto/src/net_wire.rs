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
                }],
                layout_entries: vec![net::NetLayoutEntry {
                    first: "laptop".to_string(),
                    axis: net::NetLayoutAxis::Horizontal as i32,
                    second: "workstation".to_string(),
                    active: true,
                    stamp: Some(net::NetSyncStamp {
                        seq: 5,
                        actor: "aa".repeat(16),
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
                exit_edge: net::NetEdge::Right as i32,
                position: 0.375,
            })),
        };
        encode_control_into(&enter, &mut buf).unwrap();
        decode_control_into(&buf, &mut decoded).unwrap();
        assert_eq!(decoded, enter);

        let reached = net::ControlPacket {
            kind: Some(net::control_packet::Kind::EdgeReached(net::EdgeReached {
                seq: 4,
                edge: net::NetEdge::Left as i32,
                position: 0.625,
            })),
        };
        encode_control_into(&reached, &mut buf).unwrap();
        decode_control_into(&buf, &mut decoded).unwrap();
        assert_eq!(decoded, reached);
    }
}
