//! Versioned protobuf wire encoding (`omniput.clipboard.v1`) for clipboard
//! module-to-module messages and blobs.
//!
//! `Debug` implementations intentionally redact all clipboard payload bytes,
//! printing only byte lengths and format names.

use std::collections::BTreeMap;
use std::fmt;

use omniput_module_sdk::MAX_MODULE_MESSAGE_BYTES;
use prost::Message;
use thiserror::Error;

use crate::config::CLIPBOARD_PROTOCOL_VERSION;
use crate::format::ClipboardFormat;

/// Generated protobuf types for `omniput.clipboard.v1`.
pub mod pb {
    include!(concat!(env!("OUT_DIR"), "/omniput.clipboard.v1.rs"));
}

/// Typed refusal reasons for [`ClipboardPacket::FetchResponse`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchRefusal {
    StaleSeq,
    Gone,
    TooLarge,
}

impl FetchRefusal {
    #[must_use]
    pub const fn as_code(self) -> &'static str {
        match self {
            Self::StaleSeq => "stale_seq",
            Self::Gone => "gone",
            Self::TooLarge => "too_large",
        }
    }

    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::StaleSeq => "clipboard offer sequence number is stale",
            Self::Gone => "requested clipboard content is no longer available",
            Self::TooLarge => "requested clipboard item exceeds size limit",
        }
    }
}

/// Clipboard metadata and small inline payloads sent when focus leaves a PC.
#[derive(Clone, PartialEq, Eq)]
pub struct OfferPacket {
    pub seq: u64,
    pub formats: Vec<(ClipboardFormat, u64)>,
    pub secret: bool,
    pub inline_payloads: BTreeMap<ClipboardFormat, Vec<u8>>,
}

impl fmt::Debug for OfferPacket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inline_lens: Vec<(ClipboardFormat, usize)> = self
            .inline_payloads
            .iter()
            .map(|(fmt, data)| (*fmt, data.len()))
            .collect();
        f.debug_struct("OfferPacket")
            .field("seq", &self.seq)
            .field("formats", &self.formats)
            .field("secret", &self.secret)
            .field("inline_lens", &inline_lens)
            .finish()
    }
}

/// Request for a lazily fetched clipboard format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FetchPacket {
    pub seq: u64,
    pub format: ClipboardFormat,
}

/// Outcome of a [`FetchPacket`] request.
#[derive(Clone, PartialEq, Eq)]
pub enum FetchOutcome {
    Data(Vec<u8>),
    Refused(FetchRefusal),
}

impl fmt::Debug for FetchOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Data(bytes) => f.debug_tuple("Data").field(&bytes.len()).finish(),
            Self::Refused(reason) => f.debug_tuple("Refused").field(reason).finish(),
        }
    }
}

/// Response to a [`FetchPacket`] request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchResponsePacket {
    pub seq: u64,
    pub format: ClipboardFormat,
    pub outcome: FetchOutcome,
}

/// Notification that a previously offered secret clipboard entry was cleared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClearPacket {
    pub seq: u64,
}

/// Versioned clipboard module protocol packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardPacket {
    Offer(OfferPacket),
    Fetch(FetchPacket),
    FetchResponse(FetchResponsePacket),
    Clear(ClearPacket),
}

/// Wire encoding/decoding errors for clipboard packets.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WireError {
    #[error("protobuf decode error: {0}")]
    Decode(String),
    #[error("unsupported clipboard protocol version {0}")]
    UnsupportedVersion(u32),
    #[error("missing or unknown packet kind")]
    MissingKind,
    #[error("unknown clipboard format enum {0}")]
    UnknownFormat(i32),
    #[error("unknown refusal reason enum {0}")]
    UnknownRefusal(i32),
}

impl ClipboardPacket {
    /// Serializes this packet with protocol version envelope `1`.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let kind = match self {
            Self::Offer(offer) => pb::clipboard_packet::Kind::Offer(pb::ClipboardOffer {
                seq: offer.seq,
                formats: offer
                    .formats
                    .iter()
                    .map(|(fmt, size)| pb::FormatEntry {
                        format: format_to_pb(*fmt) as i32,
                        size: *size,
                    })
                    .collect(),
                secret: offer.secret,
                inline_payloads: offer
                    .inline_payloads
                    .iter()
                    .map(|(fmt, data)| pb::InlinePayload {
                        format: format_to_pb(*fmt) as i32,
                        data: data.clone(),
                    })
                    .collect(),
            }),
            Self::Fetch(fetch) => pb::clipboard_packet::Kind::Fetch(pb::ClipboardFetch {
                seq: fetch.seq,
                format: format_to_pb(fetch.format) as i32,
            }),
            Self::FetchResponse(resp) => {
                pb::clipboard_packet::Kind::FetchResponse(pb::ClipboardFetchResponse {
                    seq: resp.seq,
                    format: format_to_pb(resp.format) as i32,
                    outcome: Some(match &resp.outcome {
                        FetchOutcome::Data(bytes) => {
                            pb::clipboard_fetch_response::Outcome::Data(bytes.clone())
                        }
                        FetchOutcome::Refused(reason) => {
                            pb::clipboard_fetch_response::Outcome::Refusal(
                                refusal_to_pb(*reason) as i32
                            )
                        }
                    }),
                })
            }
            Self::Clear(clr) => {
                pb::clipboard_packet::Kind::Clear(pb::ClipboardClear { seq: clr.seq })
            }
        };

        let pb_pkt = pb::ClipboardPacket {
            version: CLIPBOARD_PROTOCOL_VERSION,
            kind: Some(kind),
        };
        pb_pkt.encode_to_vec()
    }

    /// Returns `true` when the encoded packet fits in a small module message
    /// (`<= MAX_MODULE_MESSAGE_BYTES`); larger packets must use `send_blob`.
    #[must_use]
    pub fn fits_in_message(encoded: &[u8]) -> bool {
        encoded.len() <= MAX_MODULE_MESSAGE_BYTES
    }

    /// Decodes a serialized [`ClipboardPacket`].
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        let pkt =
            pb::ClipboardPacket::decode(bytes).map_err(|e| WireError::Decode(e.to_string()))?;
        if pkt.version != CLIPBOARD_PROTOCOL_VERSION {
            return Err(WireError::UnsupportedVersion(pkt.version));
        }
        let kind = pkt.kind.ok_or(WireError::MissingKind)?;
        match kind {
            pb::clipboard_packet::Kind::Offer(offer) => {
                let mut formats = Vec::with_capacity(offer.formats.len());
                for f in offer.formats {
                    formats.push((pb_to_format(f.format)?, f.size));
                }
                let mut inline_payloads = BTreeMap::new();
                for p in offer.inline_payloads {
                    inline_payloads.insert(pb_to_format(p.format)?, p.data);
                }
                Ok(Self::Offer(OfferPacket {
                    seq: offer.seq,
                    formats,
                    secret: offer.secret,
                    inline_payloads,
                }))
            }
            pb::clipboard_packet::Kind::Fetch(fetch) => Ok(Self::Fetch(FetchPacket {
                seq: fetch.seq,
                format: pb_to_format(fetch.format)?,
            })),
            pb::clipboard_packet::Kind::FetchResponse(resp) => {
                let format = pb_to_format(resp.format)?;
                let outcome = match resp.outcome.ok_or(WireError::MissingKind)? {
                    pb::clipboard_fetch_response::Outcome::Data(data) => FetchOutcome::Data(data),
                    pb::clipboard_fetch_response::Outcome::Refusal(r) => {
                        FetchOutcome::Refused(pb_to_refusal(r)?)
                    }
                };
                Ok(Self::FetchResponse(FetchResponsePacket {
                    seq: resp.seq,
                    format,
                    outcome,
                }))
            }
            pb::clipboard_packet::Kind::Clear(clr) => Ok(Self::Clear(ClearPacket { seq: clr.seq })),
        }
    }
}

const fn format_to_pb(fmt: ClipboardFormat) -> pb::ClipboardFormat {
    match fmt {
        ClipboardFormat::Text => pb::ClipboardFormat::Text,
        ClipboardFormat::Html => pb::ClipboardFormat::Html,
        ClipboardFormat::ImagePng => pb::ClipboardFormat::ImagePng,
    }
}

fn pb_to_format(raw: i32) -> Result<ClipboardFormat, WireError> {
    match pb::ClipboardFormat::try_from(raw) {
        Ok(pb::ClipboardFormat::Text) => Ok(ClipboardFormat::Text),
        Ok(pb::ClipboardFormat::Html) => Ok(ClipboardFormat::Html),
        Ok(pb::ClipboardFormat::ImagePng) => Ok(ClipboardFormat::ImagePng),
        _ => Err(WireError::UnknownFormat(raw)),
    }
}

const fn refusal_to_pb(r: FetchRefusal) -> pb::FetchRefusalReason {
    match r {
        FetchRefusal::StaleSeq => pb::FetchRefusalReason::StaleSeq,
        FetchRefusal::Gone => pb::FetchRefusalReason::Gone,
        FetchRefusal::TooLarge => pb::FetchRefusalReason::TooLarge,
    }
}

fn pb_to_refusal(raw: i32) -> Result<FetchRefusal, WireError> {
    match pb::FetchRefusalReason::try_from(raw) {
        Ok(pb::FetchRefusalReason::StaleSeq) => Ok(FetchRefusal::StaleSeq),
        Ok(pb::FetchRefusalReason::Gone) => Ok(FetchRefusal::Gone),
        Ok(pb::FetchRefusalReason::TooLarge) => Ok(FetchRefusal::TooLarge),
        _ => Err(WireError::UnknownRefusal(raw)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_round_trip_and_redact_debug() {
        let secret_bytes = b"SUPER_SECRET_PASSWORD_12345".to_vec();
        let mut inline = BTreeMap::new();
        inline.insert(ClipboardFormat::Text, secret_bytes.clone());

        let offer = ClipboardPacket::Offer(OfferPacket {
            seq: 7,
            formats: vec![
                (ClipboardFormat::Text, secret_bytes.len() as u64),
                (ClipboardFormat::ImagePng, 2_000_000),
            ],
            secret: true,
            inline_payloads: inline,
        });
        assert!(!format!("{offer:?}").contains("SUPER_SECRET"));
        let enc = offer.encode();
        assert_eq!(ClipboardPacket::decode(&enc).unwrap(), offer);

        let fetch = ClipboardPacket::Fetch(FetchPacket {
            seq: 7,
            format: ClipboardFormat::ImagePng,
        });
        assert_eq!(ClipboardPacket::decode(&fetch.encode()).unwrap(), fetch);

        let resp_ok = ClipboardPacket::FetchResponse(FetchResponsePacket {
            seq: 7,
            format: ClipboardFormat::ImagePng,
            outcome: FetchOutcome::Data(secret_bytes),
        });
        assert!(!format!("{resp_ok:?}").contains("SUPER_SECRET"));
        assert_eq!(ClipboardPacket::decode(&resp_ok.encode()).unwrap(), resp_ok);

        let resp_err = ClipboardPacket::FetchResponse(FetchResponsePacket {
            seq: 7,
            format: ClipboardFormat::ImagePng,
            outcome: FetchOutcome::Refused(FetchRefusal::StaleSeq),
        });
        assert_eq!(
            ClipboardPacket::decode(&resp_err.encode()).unwrap(),
            resp_err
        );

        let clear = ClipboardPacket::Clear(ClearPacket { seq: 7 });
        assert_eq!(ClipboardPacket::decode(&clear.encode()).unwrap(), clear);
    }

    #[test]
    fn rejects_wrong_protocol_version() {
        let pkt = pb::ClipboardPacket {
            version: 99,
            kind: Some(pb::clipboard_packet::Kind::Clear(pb::ClipboardClear {
                seq: 1,
            })),
        };
        let err = ClipboardPacket::decode(&pkt.encode_to_vec()).unwrap_err();
        assert_eq!(err, WireError::UnsupportedVersion(99));
    }
}
