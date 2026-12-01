//! `omniput-proto`: the single shared crate for hot-path input events,
//! named evdev key/button codes, and protobuf wire encoding.
//!
//! # Design
//!
//! - [`event`] defines [`Event`], a `Copy`, allocation-free representation of
//!   keyboard transitions (Linux evdev `KEY_*` codes), pointer button
//!   transitions (`BTN_*` codes), unaccelerated relative pointer motion (`dx`,
//!   `dy` as `i32` so wire encoding uses compact `sint32` varints and `Event`
//!   implements `Eq`/`Hash`), and high-resolution scroll deltas in
//!   1/120-detent units ([`SCROLL_DETENT`](event::SCROLL_DETENT) = `120`).
//! - [`key`] provides [`KeyCode`](key::KeyCode) and
//!   [`ButtonCode`](key::ButtonCode) with bidirectional canonical PascalCase
//!   name resolution so configuration files never use numeric codes.
//! - [`wire`] contains `prost`-generated messages from `proto/input.proto`
//!   (`omniput.input.v1`), covering unreliable events (motion/scroll), reliable
//!   sequenced key/button events, acknowledgements, and periodic held-state
//!   snapshots. Control-plane and local IPC packages stay in separate `.proto`
//!   packages (absent in P2) so the input hot path can be swapped to a fixed
//!   binary layout later without disturbing control messages.
//! - All hot-path encoding functions write into a caller-provided `&mut Vec<u8>`
//!   (`clear()` + encode), avoiding per-event heap allocation.

pub mod event;
pub mod key;
pub mod wire;

pub use event::{Event, KeyState, SCROLL_DETENT};
pub use key::{ButtonCode, KeyCode};
pub use wire::{
    WireError, decode_event, decode_packet, decode_packet_into, encode_event_into,
    encode_packet_into, from_reliable_event, to_reliable_event,
};
