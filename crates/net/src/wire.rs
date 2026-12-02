//! Outer UDP datagram framing and zero-allocation Noise transport helpers.
//!
//! # Datagram Layout
//!
//! - Byte `0`: `WIRE_VERSION` (`1`)
//! - Byte `1`: [`PacketKind`]
//!   - `0x01` (`Handshake`): `[version, 0x01, HandshakePacket protobuf...]`
//!   - `0x02` (`HandshakeReject`): `[version, 0x02, HandshakeReject protobuf...]`
//!   - `0x03` (`Input`): `[version, 0x03, dst_session_id: u32 BE, counter: u64 BE, Noise AEAD(InputPacket)...]`
//!   - `0x04` (`Control`): `[version, 0x04, dst_session_id: u32 BE, counter: u64 BE, Noise AEAD(ControlPacket)...]`
//!
//! For transport frames (`Input` and `Control`), the entire 14-byte header is
//! passed as `authtext` (AAD) to `snow::StatelessTransportState`, binding
//! version, packet kind, destination session ID, and 64-bit counter under the
//! ChaCha20-Poly1305 authentication tag.

use snow::StatelessTransportState;

use crate::NetError;

/// Outer framing version byte.
pub const WIRE_VERSION: u8 = 1;

/// Length in bytes of the authenticated transport outer header.
pub const TRANSPORT_HEADER_LEN: usize = 14;

/// Length in bytes of the ChaCha20-Poly1305 authentication tag appended by Noise.
pub const NOISE_TAG_LEN: usize = 16;

/// Maximum Noise message length per the Noise specification.
pub const MAX_NOISE_MSG_LEN: usize = 65535;

/// Outer UDP packet discriminator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PacketKind {
    Handshake = 0x01,
    HandshakeReject = 0x02,
    Input = 0x03,
    Control = 0x04,
}

impl PacketKind {
    /// Parses a wire packet kind byte.
    pub const fn from_byte(byte: u8) -> Result<Self, NetError> {
        match byte {
            0x01 => Ok(Self::Handshake),
            0x02 => Ok(Self::HandshakeReject),
            0x03 => Ok(Self::Input),
            0x04 => Ok(Self::Control),
            _ => Err(NetError::InvalidFrame("unknown packet kind")),
        }
    }
}

/// Decoded outer header of an incoming datagram.
#[derive(Debug)]
pub enum DecodedDatagram<'a> {
    Handshake(&'a [u8]),
    HandshakeReject(&'a [u8]),
    Transport(TransportHeader<'a>),
}

/// Parsed 14-byte transport header and ciphertext slice.
#[derive(Debug, Clone, Copy)]
pub struct TransportHeader<'a> {
    pub kind: PacketKind,
    pub dst_session_id: u32,
    pub counter: u64,
    pub aad: &'a [u8],
    pub ciphertext: &'a [u8],
}

/// Parses an incoming UDP datagram's outer framing without copying or allocating.
pub fn parse_datagram(datagram: &[u8]) -> Result<DecodedDatagram<'_>, NetError> {
    if datagram.len() < 2 {
        return Err(NetError::InvalidFrame("datagram shorter than 2 bytes"));
    }
    if datagram[0] != WIRE_VERSION {
        return Err(NetError::InvalidFrame("unsupported wire version"));
    }
    let kind = PacketKind::from_byte(datagram[1])?;
    match kind {
        PacketKind::Handshake => Ok(DecodedDatagram::Handshake(&datagram[2..])),
        PacketKind::HandshakeReject => Ok(DecodedDatagram::HandshakeReject(&datagram[2..])),
        PacketKind::Input | PacketKind::Control => {
            if datagram.len() < TRANSPORT_HEADER_LEN + NOISE_TAG_LEN {
                return Err(NetError::InvalidFrame(
                    "transport datagram shorter than header + Noise tag",
                ));
            }
            let mut sid_bytes = [0u8; 4];
            sid_bytes.copy_from_slice(&datagram[2..6]);
            let dst_session_id = u32::from_be_bytes(sid_bytes);

            let mut ctr_bytes = [0u8; 8];
            ctr_bytes.copy_from_slice(&datagram[6..14]);
            let counter = u64::from_be_bytes(ctr_bytes);

            Ok(DecodedDatagram::Transport(TransportHeader {
                kind,
                dst_session_id,
                counter,
                aad: &datagram[..TRANSPORT_HEADER_LEN],
                ciphertext: &datagram[TRANSPORT_HEADER_LEN..],
            }))
        }
    }
}

/// Encodes an unencrypted handshake or reject payload into `wire_buf` without
/// reallocating once `wire_buf` has capacity.
pub fn encode_unencrypted_frame_into(
    kind: PacketKind,
    body: &[u8],
    wire_buf: &mut Vec<u8>,
) -> Result<(), NetError> {
    if matches!(kind, PacketKind::Input | PacketKind::Control) {
        return Err(NetError::InvalidFrame(
            "transport packet kind requires encryption",
        ));
    }
    wire_buf.clear();
    wire_buf.reserve(2 + body.len());
    wire_buf.push(WIRE_VERSION);
    wire_buf.push(kind as u8);
    wire_buf.extend_from_slice(body);
    Ok(())
}

/// Encrypts `plaintext` with `cipher` at `counter` and writes the 14-byte outer
/// header + ciphertext + tag into `wire_buf` without reallocating once
/// `wire_buf` has sufficient capacity.
pub fn encode_transport_frame_into(
    kind: PacketKind,
    dst_session_id: u32,
    counter: u64,
    plaintext: &[u8],
    cipher: &StatelessTransportState,
    wire_buf: &mut Vec<u8>,
) -> Result<(), NetError> {
    if !matches!(kind, PacketKind::Input | PacketKind::Control) {
        return Err(NetError::InvalidFrame(
            "expected Input or Control transport packet kind",
        ));
    }
    let encrypted_len = plaintext.len() + NOISE_TAG_LEN;
    if encrypted_len > MAX_NOISE_MSG_LEN {
        return Err(NetError::InvalidFrame(
            "payload exceeds Noise maximum message size",
        ));
    }

    wire_buf.clear();
    wire_buf.resize(TRANSPORT_HEADER_LEN + encrypted_len, 0);
    wire_buf[0] = WIRE_VERSION;
    wire_buf[1] = kind as u8;
    wire_buf[2..6].copy_from_slice(&dst_session_id.to_be_bytes());
    wire_buf[6..14].copy_from_slice(&counter.to_be_bytes());

    let (aad, out) = wire_buf.split_at_mut(TRANSPORT_HEADER_LEN);
    let written = cipher.write_message_with_additional_data(counter, aad, plaintext, out)?;
    wire_buf.truncate(TRANSPORT_HEADER_LEN + written);
    Ok(())
}

/// Decrypts a parsed transport frame into `plain_buf` without reallocating once
/// `plain_buf` has sufficient capacity.
pub fn decrypt_transport_into(
    header: &TransportHeader<'_>,
    cipher: &StatelessTransportState,
    plain_buf: &mut Vec<u8>,
) -> Result<(), NetError> {
    if header.ciphertext.len() < NOISE_TAG_LEN || header.ciphertext.len() > MAX_NOISE_MSG_LEN {
        return Err(NetError::InvalidFrame("invalid ciphertext length"));
    }
    plain_buf.clear();
    plain_buf.resize(header.ciphertext.len(), 0);
    let plain_len = cipher.read_message_with_additional_data(
        header.counter,
        header.aad,
        header.ciphertext,
        plain_buf,
    )?;
    plain_buf.truncate(plain_len);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NOISE_KK_PATTERN, NOISE_PROLOGUE};

    fn make_stateless_pair() -> (StatelessTransportState, StatelessTransportState) {
        let params: snow::params::NoiseParams = NOISE_KK_PATTERN.parse().unwrap();
        let kp_i = snow::Builder::new(params.clone())
            .generate_keypair()
            .unwrap();
        let kp_r = snow::Builder::new(params.clone())
            .generate_keypair()
            .unwrap();

        let mut i = snow::Builder::new(params.clone())
            .local_private_key(&kp_i.private)
            .unwrap()
            .remote_public_key(&kp_r.public)
            .unwrap()
            .prologue(NOISE_PROLOGUE)
            .unwrap()
            .build_initiator()
            .unwrap();
        let mut r = snow::Builder::new(params)
            .local_private_key(&kp_r.private)
            .unwrap()
            .remote_public_key(&kp_i.public)
            .unwrap()
            .prologue(NOISE_PROLOGUE)
            .unwrap()
            .build_responder()
            .unwrap();

        let mut buf1 = [0u8; 256];
        let mut buf2 = [0u8; 256];
        let mut scratch = [0u8; 256];
        let n1 = i.write_message(&[], &mut buf1).unwrap();
        r.read_message(&buf1[..n1], &mut scratch).unwrap();
        let n2 = r.write_message(&[], &mut buf2).unwrap();
        i.read_message(&buf2[..n2], &mut scratch).unwrap();

        (
            i.into_stateless_transport_mode().unwrap(),
            r.into_stateless_transport_mode().unwrap(),
        )
    }

    #[test]
    fn transport_frame_authenticates_header_and_reuses_buffers() {
        let (tx, rx) = make_stateless_pair();
        let mut wire_buf = Vec::with_capacity(512);
        let mut plain_buf = Vec::with_capacity(512);
        let wire_ptr = wire_buf.as_ptr();
        let plain_ptr = plain_buf.as_ptr();

        for counter in 0..20u64 {
            let payload = format!("payload-{counter}");
            encode_transport_frame_into(
                PacketKind::Input,
                0xCAFE_BABE,
                counter,
                payload.as_bytes(),
                &tx,
                &mut wire_buf,
            )
            .unwrap();
            assert_eq!(wire_buf.as_ptr(), wire_ptr);

            let DecodedDatagram::Transport(hdr) = parse_datagram(&wire_buf).unwrap() else {
                panic!("expected transport datagram");
            };
            assert_eq!(hdr.kind, PacketKind::Input);
            assert_eq!(hdr.dst_session_id, 0xCAFE_BABE);
            assert_eq!(hdr.counter, counter);

            decrypt_transport_into(&hdr, &rx, &mut plain_buf).unwrap();
            assert_eq!(plain_buf.as_ptr(), plain_ptr);
            assert_eq!(plain_buf, payload.as_bytes());
        }

        // Tampering with packet kind or session ID in the outer header must fail AEAD.
        wire_buf[1] = PacketKind::Control as u8;
        let DecodedDatagram::Transport(tampered) = parse_datagram(&wire_buf).unwrap() else {
            panic!("expected transport datagram");
        };
        assert!(decrypt_transport_into(&tampered, &rx, &mut plain_buf).is_err());
    }
}
