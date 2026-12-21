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
//!   snapshots.
//! - [`net_wire`] contains `prost`-generated network handshake and
//!   control-plane messages from `proto/net.proto` (`omniput.net.v1`),
//!   including screen-edge focus-crossing notifications (`FocusEnter`,
//!   `FocusLeave`, `EdgeReached`, and their acknowledgements), kept strictly
//!   separate from `omniput.input.v1` so the input hot path can be swapped to
//!   a fixed binary layout later without disturbing control messages.
//! - [`ipc_wire`] contains `prost`-generated local IPC messages from
//!   `proto/ipc.proto` (`omniput.ipc.v1`). Length-prefixed framing and
//!   transports live in `omniput-ipc`.
//! - All hot-path encoding functions write into a caller-provided `&mut Vec<u8>`
//!   (`clear()` + encode), avoiding per-event heap allocation.

pub mod bitset;
pub mod event;
pub mod ipc_wire;
pub mod key;
pub mod module;
pub mod net_wire;
pub mod wire;

pub use bitset::EvdevBitset;
pub use event::{Event, KeyState, SCROLL_DETENT};
pub use ipc_wire::{
    decode_client_message, decode_daemon_message, encode_client_message_into,
    encode_daemon_message_into,
};
pub use key::{ButtonCode, KeyCode};
pub use module::{
    BLOB_CHUNK_BYTES, IPC_BLOB_CHUNK_BYTES, MAX_BLOB_BYTES, MAX_MODULE_MESSAGE_BYTES,
    MAX_MODULE_NAME_LEN, ModuleNameError, validate_module_name,
};
pub use net_wire::{
    decode_control, decode_control_into, decode_handshake, decode_handshake_reject,
    decode_pair_metadata, encode_control_into, encode_handshake_into, encode_handshake_reject_into,
    encode_pair_metadata_into,
};
pub use wire::{
    WireError, decode_event, decode_packet, decode_packet_into, encode_event_into,
    encode_packet_into, from_reliable_event, to_reliable_event,
};
