//! Encrypted UDP audio packet format and `omniput-module-sdk` control greeting.

use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce};
use thiserror::Error;

const AUDIO_MAGIC: [u8; 2] = *b"OA";
const AUDIO_WIRE_VERSION: u8 = 1;
const CONTROL_HELLO_MAGIC: [u8; 4] = *b"OAC1";

/// Length of the authenticated cleartext UDP audio packet header in bytes.
pub const AUDIO_HEADER_LEN: usize = 16;

/// Supported audio payload codecs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum AudioCodec {
    /// Interleaved signed 16-bit little-endian PCM.
    PcmI16Le = 1,
}

impl TryFrom<u8> for AudioCodec {
    type Error = AudioWireError;

    fn try_from(v: u8) -> Result<Self, Self::Error> {
        match v {
            1 => Ok(Self::PcmI16Le),
            other => Err(AudioWireError::UnsupportedCodec(other)),
        }
    }
}

/// Small control message exchanged over `omniput-module-sdk` (`send_message`)
/// to advertise a peer's UDP audio socket port and capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioControlHello {
    pub udp_port: u16,
    pub sample_rate: u32,
    pub channels: u16,
    pub send: bool,
    pub listen: bool,
}

impl AudioControlHello {
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(14);
        out.extend_from_slice(&CONTROL_HELLO_MAGIC);
        out.extend_from_slice(&self.udp_port.to_le_bytes());
        out.extend_from_slice(&self.sample_rate.to_le_bytes());
        out.extend_from_slice(&self.channels.to_le_bytes());
        let flags = u8::from(self.send) | (u8::from(self.listen) << 1);
        out.push(flags);
        out.push(0);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, AudioWireError> {
        if bytes.len() < 14 || bytes[0..4] != CONTROL_HELLO_MAGIC {
            return Err(AudioWireError::InvalidControlMessage);
        }
        let udp_port = u16::from_le_bytes([bytes[4], bytes[5]]);
        let sample_rate = u32::from_le_bytes([bytes[6], bytes[7], bytes[8], bytes[9]]);
        let channels = u16::from_le_bytes([bytes[10], bytes[11]]);
        let flags = bytes[12];
        Ok(Self {
            udp_port,
            sample_rate,
            channels,
            send: (flags & 0x01) != 0,
            listen: (flags & 0x02) != 0,
        })
    }
}

/// Decoded audio frame packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPacket {
    pub codec: AudioCodec,
    pub channels: u8,
    pub seq: u64,
    pub samples: Vec<i16>,
}

/// Errors produced when encoding or decrypting audio packets.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum AudioWireError {
    #[error("packet shorter than 16-byte header")]
    Truncated,
    #[error("invalid audio packet magic")]
    BadMagic,
    #[error("unsupported audio wire version {0}")]
    UnsupportedVersion(u8),
    #[error("unsupported audio codec {0}")]
    UnsupportedCodec(u8),
    #[error("audio packet authentication failed")]
    AuthFailed,
    #[error("decoded PCM payload has odd byte length")]
    InvalidPcmLength,
    #[error("invalid audio control message")]
    InvalidControlMessage,
}

fn build_nonce(seq: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[4..12].copy_from_slice(&seq.to_le_bytes());
    nonce
}

fn build_header(codec: AudioCodec, channels: u8, seq: u64) -> [u8; AUDIO_HEADER_LEN] {
    let mut hdr = [0u8; AUDIO_HEADER_LEN];
    hdr[0..2].copy_from_slice(&AUDIO_MAGIC);
    hdr[2] = AUDIO_WIRE_VERSION;
    hdr[3] = codec as u8;
    hdr[4] = channels;
    hdr[8..16].copy_from_slice(&seq.to_le_bytes());
    hdr
}

/// Encrypts and authenticates an `i16` PCM audio frame with `key` (32 bytes).
pub fn seal_audio_packet(
    key: &[u8; 32],
    codec: AudioCodec,
    channels: u8,
    seq: u64,
    samples: &[i16],
) -> Result<Vec<u8>, AudioWireError> {
    let hdr = build_header(codec, channels, seq);
    let mut pcm_bytes = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        pcm_bytes.extend_from_slice(&s.to_le_bytes());
    }
    let cipher = ChaCha20Poly1305::new(key.into());
    let nonce = Nonce::from(build_nonce(seq));
    let ciphertext = cipher
        .encrypt(
            &nonce,
            Payload {
                msg: &pcm_bytes,
                aad: &hdr,
            },
        )
        .map_err(|_| AudioWireError::AuthFailed)?;
    let mut out = Vec::with_capacity(AUDIO_HEADER_LEN + ciphertext.len());
    out.extend_from_slice(&hdr);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// Decrypts and authenticates an incoming UDP audio packet.
pub fn open_audio_packet(key: &[u8; 32], packet: &[u8]) -> Result<AudioPacket, AudioWireError> {
    if packet.len() < AUDIO_HEADER_LEN {
        return Err(AudioWireError::Truncated);
    }
    let (hdr, ciphertext) = packet.split_at(AUDIO_HEADER_LEN);
    if hdr[0..2] != AUDIO_MAGIC {
        return Err(AudioWireError::BadMagic);
    }
    if hdr[2] != AUDIO_WIRE_VERSION {
        return Err(AudioWireError::UnsupportedVersion(hdr[2]));
    }
    let codec = AudioCodec::try_from(hdr[3])?;
    let channels = hdr[4];
    let seq = u64::from_le_bytes(hdr[8..16].try_into().unwrap());

    let cipher = ChaCha20Poly1305::new(key.into());
    let nonce = Nonce::from(build_nonce(seq));
    let plain = cipher
        .decrypt(
            &nonce,
            Payload {
                msg: ciphertext,
                aad: hdr,
            },
        )
        .map_err(|_| AudioWireError::AuthFailed)?;
    if plain.len() % 2 != 0 {
        return Err(AudioWireError::InvalidPcmLength);
    }
    let mut samples = Vec::with_capacity(plain.len() / 2);
    for chunk in plain.chunks_exact(2) {
        samples.push(i16::from_le_bytes([chunk[0], chunk[1]]));
    }
    Ok(AudioPacket {
        codec,
        channels,
        seq,
        samples,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_and_open_round_trip_and_reject_tamper_or_wrong_key() {
        let key = [0x5Au8; 32];
        let samples = vec![0, 1200, -1200, i16::MAX, i16::MIN];
        let mut wire = seal_audio_packet(&key, AudioCodec::PcmI16Le, 2, 42, &samples).unwrap();

        let decoded = open_audio_packet(&key, &wire).unwrap();
        assert_eq!(decoded.codec, AudioCodec::PcmI16Le);
        assert_eq!(decoded.channels, 2);
        assert_eq!(decoded.seq, 42);
        assert_eq!(decoded.samples, samples);

        let wrong_key = [0x11u8; 32];
        assert_eq!(
            open_audio_packet(&wrong_key, &wire).unwrap_err(),
            AudioWireError::AuthFailed
        );

        wire[4] ^= 1;
        assert_eq!(
            open_audio_packet(&key, &wire).unwrap_err(),
            AudioWireError::AuthFailed
        );
    }

    #[test]
    fn control_hello_round_trips() {
        let hello = AudioControlHello {
            udp_port: 49152,
            sample_rate: 48_000,
            channels: 2,
            send: true,
            listen: false,
        };
        let bytes = hello.encode();
        assert_eq!(AudioControlHello::decode(&bytes).unwrap(), hello);
    }
}
