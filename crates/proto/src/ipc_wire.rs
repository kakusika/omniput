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
                    },
                )),
            })),
        };
        encode_daemon_message_into(&resp, &mut buf).unwrap();
        assert_eq!(decode_daemon_message(&buf).unwrap(), resp);
    }
}
