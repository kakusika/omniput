//! Protobuf wire representation and conversions for the input-event path.
//!
//! Generated from `proto/input.proto` (`omniput.input.v1`). Any future control
//! or local IPC messages live in separate `.proto` packages so the input hot
//! path remains isolated and replaceable.

use prost::Message;
use thiserror::Error;

use crate::event::{Event, KeyState};
use crate::key::{ButtonCode, KeyCode};

/// Generated protobuf types for package `omniput.input.v1`.
pub mod input {
    include!(concat!(env!("OUT_DIR"), "/omniput.input.v1.rs"));
}

/// Errors returned when converting between wire messages and hot-path events,
/// or encoding/decoding protobuf payloads.
#[derive(Debug, Error)]
pub enum WireError {
    #[error("missing required oneof field `{0}`")]
    MissingKind(&'static str),
    #[error("invalid key state value: {0}")]
    InvalidKeyState(i32),
    #[error("evdev code {0} exceeds u16 range")]
    CodeOutOfRange(u32),
    #[error("reliable event only carries key or button transitions")]
    NonKeyOrButtonEvent,
    #[error("protobuf encode error: {0}")]
    Encode(#[from] prost::EncodeError),
    #[error("protobuf decode error: {0}")]
    Decode(#[from] prost::DecodeError),
}

impl From<KeyState> for input::KeyState {
    fn from(state: KeyState) -> Self {
        match state {
            KeyState::Press => Self::Press,
            KeyState::Release => Self::Release,
        }
    }
}

impl TryFrom<input::KeyState> for KeyState {
    type Error = WireError;

    fn try_from(state: input::KeyState) -> Result<Self, Self::Error> {
        match state {
            input::KeyState::Press => Ok(Self::Press),
            input::KeyState::Release => Ok(Self::Release),
            input::KeyState::Unspecified => Err(WireError::InvalidKeyState(0)),
        }
    }
}

fn key_state_from_i32(raw: i32) -> Result<KeyState, WireError> {
    let wire_state = input::KeyState::try_from(raw).map_err(|_| WireError::InvalidKeyState(raw))?;
    KeyState::try_from(wire_state)
}

fn code_to_u16(raw: u32) -> Result<u16, WireError> {
    u16::try_from(raw).map_err(|_| WireError::CodeOutOfRange(raw))
}

impl From<Event> for input::InputEvent {
    fn from(ev: Event) -> Self {
        let kind = match ev {
            Event::Key { code, state } => input::input_event::Kind::Key(input::KeyEvent {
                code: u32::from(code.raw()),
                state: input::KeyState::from(state) as i32,
            }),
            Event::Button { code, state } => input::input_event::Kind::Button(input::ButtonEvent {
                code: u32::from(code.raw()),
                state: input::KeyState::from(state) as i32,
            }),
            Event::PointerMotion { dx, dy } => {
                input::input_event::Kind::PointerMotion(input::PointerMotion { dx, dy })
            }
            Event::Scroll {
                vertical,
                horizontal,
            } => input::input_event::Kind::Scroll(input::Scroll {
                vertical,
                horizontal,
            }),
        };
        Self { kind: Some(kind) }
    }
}

impl TryFrom<input::InputEvent> for Event {
    type Error = WireError;

    fn try_from(msg: input::InputEvent) -> Result<Self, Self::Error> {
        let kind = msg.kind.ok_or(WireError::MissingKind("InputEvent.kind"))?;
        match kind {
            input::input_event::Kind::Key(k) => Ok(Event::Key {
                code: KeyCode::from_raw(code_to_u16(k.code)?),
                state: key_state_from_i32(k.state)?,
            }),
            input::input_event::Kind::Button(b) => Ok(Event::Button {
                code: ButtonCode::from_raw(code_to_u16(b.code)?),
                state: key_state_from_i32(b.state)?,
            }),
            input::input_event::Kind::PointerMotion(m) => {
                Ok(Event::PointerMotion { dx: m.dx, dy: m.dy })
            }
            input::input_event::Kind::Scroll(s) => Ok(Event::Scroll {
                vertical: s.vertical,
                horizontal: s.horizontal,
            }),
        }
    }
}

/// Wraps a key or button [`Event`] with its delivery sequence number for
/// reliable transmission over UDP.
pub fn to_reliable_event(seq: u64, ev: Event) -> Result<input::ReliableEvent, WireError> {
    let kind = match ev {
        Event::Key { code, state } => input::reliable_event::Kind::Key(input::KeyEvent {
            code: u32::from(code.raw()),
            state: input::KeyState::from(state) as i32,
        }),
        Event::Button { code, state } => input::reliable_event::Kind::Button(input::ButtonEvent {
            code: u32::from(code.raw()),
            state: input::KeyState::from(state) as i32,
        }),
        Event::PointerMotion { .. } | Event::Scroll { .. } => {
            return Err(WireError::NonKeyOrButtonEvent);
        }
    };
    Ok(input::ReliableEvent {
        seq,
        kind: Some(kind),
    })
}

/// Extracts `(seq, Event)` from a wire [`input::ReliableEvent`].
pub fn from_reliable_event(msg: input::ReliableEvent) -> Result<(u64, Event), WireError> {
    let kind = msg
        .kind
        .ok_or(WireError::MissingKind("ReliableEvent.kind"))?;
    let ev = match kind {
        input::reliable_event::Kind::Key(k) => Event::Key {
            code: KeyCode::from_raw(code_to_u16(k.code)?),
            state: key_state_from_i32(k.state)?,
        },
        input::reliable_event::Kind::Button(b) => Event::Button {
            code: ButtonCode::from_raw(code_to_u16(b.code)?),
            state: key_state_from_i32(b.state)?,
        },
    };
    Ok((msg.seq, ev))
}

/// Encodes any protobuf message into a caller-provided buffer, reusing its
/// existing heap allocation (`buf.clear()` before encoding).
pub fn encode_message_into<M: Message>(msg: &M, buf: &mut Vec<u8>) -> Result<(), WireError> {
    buf.clear();
    msg.encode(buf)?;
    Ok(())
}

/// Encodes an [`Event`] directly into a caller-owned buffer without
/// reallocating once `buf` has sufficient capacity.
pub fn encode_event_into(ev: Event, buf: &mut Vec<u8>) -> Result<(), WireError> {
    let wire_ev = input::InputEvent::from(ev);
    encode_message_into(&wire_ev, buf)
}

/// Decodes an [`Event`] from serialized bytes.
pub fn decode_event(bytes: &[u8]) -> Result<Event, WireError> {
    let wire_ev = input::InputEvent::decode(bytes)?;
    Event::try_from(wire_ev)
}

/// Encodes an [`input::InputPacket`] into a caller-owned buffer without
/// reallocating once `buf` has sufficient capacity.
pub fn encode_packet_into(packet: &input::InputPacket, buf: &mut Vec<u8>) -> Result<(), WireError> {
    encode_message_into(packet, buf)
}

/// Decodes an [`input::InputPacket`] from serialized bytes.
pub fn decode_packet(bytes: &[u8]) -> Result<input::InputPacket, WireError> {
    Ok(input::InputPacket::decode(bytes)?)
}

/// Decodes an [`input::InputPacket`] into a caller-provided message struct,
/// reusing its internal buffers (`out.clear()` before decoding).
pub fn decode_packet_into(bytes: &[u8], out: &mut input::InputPacket) -> Result<(), WireError> {
    out.clear();
    out.merge(bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::SCROLL_DETENT;

    #[test]
    fn event_round_trip_all_variants() {
        let events = [
            Event::Key {
                code: KeyCode::CAPS_LOCK,
                state: KeyState::Press,
            },
            Event::Key {
                code: KeyCode::ESC,
                state: KeyState::Release,
            },
            Event::Button {
                code: ButtonCode::LEFT,
                state: KeyState::Press,
            },
            Event::Button {
                code: ButtonCode::EXTRA,
                state: KeyState::Release,
            },
            Event::PointerMotion { dx: -42, dy: 17 },
            Event::Scroll {
                vertical: SCROLL_DETENT / 8, // 15 (1/8 detent precision preserved)
                horizontal: -SCROLL_DETENT,
            },
        ];

        let mut buf = Vec::with_capacity(64);
        for ev in events {
            encode_event_into(ev, &mut buf).unwrap();
            let decoded = decode_event(&buf).unwrap();
            assert_eq!(decoded, ev);
        }
    }

    #[test]
    fn buffer_reuse_does_not_reallocate() {
        let mut buf = Vec::with_capacity(128);
        let initial_ptr = buf.as_ptr();
        let initial_cap = buf.capacity();

        for i in 0..50 {
            let ev = Event::PointerMotion { dx: i, dy: -i * 2 };
            encode_event_into(ev, &mut buf).unwrap();
            assert_eq!(buf.as_ptr(), initial_ptr);
            assert_eq!(buf.capacity(), initial_cap);
            assert_eq!(decode_event(&buf).unwrap(), ev);
        }
    }

    #[test]
    fn reliable_packet_ack_and_snapshot_round_trip() {
        let mut buf = Vec::with_capacity(128);
        let mut decoded = input::InputPacket::default();

        // Reliable key transition
        let reliable = to_reliable_event(
            42,
            Event::Key {
                code: KeyCode::LEFT_CTRL,
                state: KeyState::Press,
            },
        )
        .unwrap();
        let pkt = input::InputPacket {
            payload: Some(input::input_packet::Payload::Reliable(reliable)),
            focus_seq: 0,
        };
        encode_packet_into(&pkt, &mut buf).unwrap();
        decode_packet_into(&buf, &mut decoded).unwrap();
        assert_eq!(decoded, pkt);

        if let Some(input::input_packet::Payload::Reliable(rel)) = decoded.payload.clone() {
            let (seq, ev) = from_reliable_event(rel).unwrap();
            assert_eq!(seq, 42);
            assert_eq!(
                ev,
                Event::Key {
                    code: KeyCode::LEFT_CTRL,
                    state: KeyState::Press,
                }
            );
        } else {
            panic!("expected reliable payload");
        }

        // Ack
        let ack_pkt = input::InputPacket {
            payload: Some(input::input_packet::Payload::Ack(input::Ack { seq: 42 })),
            focus_seq: 0,
        };
        encode_packet_into(&ack_pkt, &mut buf).unwrap();
        assert_eq!(decode_packet(&buf).unwrap(), ack_pkt);

        // Held-state snapshot
        let snap_pkt = input::InputPacket {
            payload: Some(input::input_packet::Payload::HeldSnapshot(
                input::HeldStateSnapshot {
                    seq: 99,
                    held_keys: vec![
                        u32::from(KeyCode::LEFT_CTRL.raw()),
                        u32::from(KeyCode::A.raw()),
                    ],
                    held_buttons: vec![u32::from(ButtonCode::LEFT.raw())],
                },
            )),
            focus_seq: 0,
        };
        encode_packet_into(&snap_pkt, &mut buf).unwrap();
        assert_eq!(decode_packet(&buf).unwrap(), snap_pkt);
    }

    #[test]
    fn invalid_wire_values_are_rejected() {
        let out_of_range = input::InputEvent {
            kind: Some(input::input_event::Kind::Key(input::KeyEvent {
                code: u32::from(u16::MAX) + 1,
                state: input::KeyState::Press as i32,
            })),
        };
        assert!(matches!(
            Event::try_from(out_of_range),
            Err(WireError::CodeOutOfRange(_))
        ));

        let unspec_state = input::InputEvent {
            kind: Some(input::input_event::Kind::Button(input::ButtonEvent {
                code: u32::from(ButtonCode::LEFT.raw()),
                state: input::KeyState::Unspecified as i32,
            })),
        };
        assert!(matches!(
            Event::try_from(unspec_state),
            Err(WireError::InvalidKeyState(0))
        ));

        let missing_kind = input::InputEvent { kind: None };
        assert!(matches!(
            Event::try_from(missing_kind),
            Err(WireError::MissingKind(_))
        ));

        assert!(matches!(
            to_reliable_event(1, Event::PointerMotion { dx: 1, dy: 2 }),
            Err(WireError::NonKeyOrButtonEvent)
        ));
    }
}
