//! Length-prefixed framing for local IPC (`omniput.ipc.v1`).
//!
//! Frames are encoded as a 4-byte big-endian payload length followed by the
//! serialized protobuf message, bounded by [`MAX_IPC_FRAME_BYTES`].

use std::io::{self, Read, Write};

use omniput_proto::WireError;
use prost::Message;
use thiserror::Error;

/// Maximum permitted length of a single IPC protobuf frame (1 MiB).
pub const MAX_IPC_FRAME_BYTES: usize = 1024 * 1024;

/// Errors produced when reading or writing length-prefixed IPC frames.
#[derive(Debug, Error)]
pub enum IpcFrameError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("wire codec error: {0}")]
    Wire(#[from] WireError),
    #[error("IPC frame size {0} exceeds maximum {MAX_IPC_FRAME_BYTES} bytes")]
    FrameTooLarge(usize),
}

/// Encodes any `prost::Message` with a 4-byte big-endian length prefix into `out`.
pub fn encode_ipc_frame_into<M: Message>(msg: &M, out: &mut Vec<u8>) -> Result<(), IpcFrameError> {
    let payload_len = msg.encoded_len();
    if payload_len > MAX_IPC_FRAME_BYTES {
        return Err(IpcFrameError::FrameTooLarge(payload_len));
    }
    out.clear();
    out.reserve(4 + payload_len);
    out.extend_from_slice(&(payload_len as u32).to_be_bytes());
    msg.encode(out).map_err(WireError::from)?;
    Ok(())
}

/// Writes a length-prefixed IPC frame to `writer` and flushes it.
pub fn write_ipc_frame<M: Message, W: Write>(
    writer: &mut W,
    msg: &M,
    scratch: &mut Vec<u8>,
) -> Result<(), IpcFrameError> {
    encode_ipc_frame_into(msg, scratch)?;
    writer.write_all(scratch)?;
    writer.flush()?;
    Ok(())
}

/// Reads a single length-prefixed IPC payload into `buf`, returning `Ok(false)`
/// on clean EOF before the length prefix.
pub fn read_ipc_frame_bytes<R: Read>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> Result<bool, IpcFrameError> {
    let mut len_bytes = [0u8; 4];
    let mut read = 0usize;
    while read < 4 {
        match reader.read(&mut len_bytes[read..]) {
            Ok(0) if read == 0 => return Ok(false),
            Ok(0) => {
                return Err(IpcFrameError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated IPC frame length prefix",
                )));
            }
            Ok(n) => read += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(IpcFrameError::Io(err)),
        }
    }

    let len = u32::from_be_bytes(len_bytes) as usize;
    if len > MAX_IPC_FRAME_BYTES {
        return Err(IpcFrameError::FrameTooLarge(len));
    }
    buf.resize(len, 0);
    reader.read_exact(buf)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use omniput_proto::ipc_wire::ipc;
    use omniput_proto::{decode_client_message, decode_daemon_message};

    use super::*;

    #[test]
    fn client_and_daemon_frames_round_trip_with_length_prefix() {
        let mut scratch = Vec::new();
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

        let mut wire = Vec::new();
        write_ipc_frame(&mut wire, &req, &mut scratch).unwrap();

        let mut cursor = Cursor::new(wire);
        let mut payload = Vec::new();
        assert!(read_ipc_frame_bytes(&mut cursor, &mut payload).unwrap());
        let decoded_req = decode_client_message(&payload).unwrap();
        assert_eq!(decoded_req, req);
        assert!(!read_ipc_frame_bytes(&mut cursor, &mut payload).unwrap());

        let resp = ipc::DaemonMessage {
            kind: Some(ipc::daemon_message::Kind::Event(ipc::IpcEvent {
                kind: Some(ipc::ipc_event::Kind::PairingRequested(
                    ipc::PairingRequestedEvent {
                        pairing_id: 7,
                        peer_name: "desktop".into(),
                        peer_fingerprint: "aa".repeat(16),
                        addr: "127.0.0.1:24950".into(),
                        code: "123456".into(),
                        replaces: Vec::new(),
                    },
                )),
            })),
        };
        let mut wire2 = Vec::new();
        write_ipc_frame(&mut wire2, &resp, &mut scratch).unwrap();
        let mut cursor2 = Cursor::new(wire2);
        assert!(read_ipc_frame_bytes(&mut cursor2, &mut payload).unwrap());
        assert_eq!(decode_daemon_message(&payload).unwrap(), resp);
    }

    #[test]
    fn oversized_frame_is_rejected_before_allocation() {
        let header = ((MAX_IPC_FRAME_BYTES as u32) + 1).to_be_bytes();
        let mut cursor = Cursor::new(header);
        let mut payload = Vec::new();
        let err = read_ipc_frame_bytes(&mut cursor, &mut payload).unwrap_err();
        assert!(matches!(err, IpcFrameError::FrameTooLarge(_)));
    }

    #[test]
    fn truncated_length_prefix_returns_unexpected_eof() {
        let mut cursor = Cursor::new([0u8, 1]);
        let mut payload = Vec::new();
        let err = read_ipc_frame_bytes(&mut cursor, &mut payload).unwrap_err();
        assert!(matches!(
            err,
            IpcFrameError::Io(ref io_err) if io_err.kind() == io::ErrorKind::UnexpectedEof
        ));
    }
}
