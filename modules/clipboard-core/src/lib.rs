//! `omniput-clipboard-core`: OS-independent clipboard synchronization protocol,
//! format normalization, secret handling, config validation, and state machine.
//!
//! # Architecture & Design Decisions
//!
//! - **Library crate separation (`omniput-clipboard-core`) vs binary (`omniput-clipboard`):**
//!   Keeping the protocol, config validation, PNG normalization, and sync state
//!   machine in `omniput-clipboard-core` enforces OS-independence at the Cargo
//!   dependency boundary (no `wayland-client`, `rustix`, or `windows-sys`
//!   dependencies here) and lets integration tests exercise two full in-process
//!   `omniput-core` daemons and [`FakeClipboardBackend`] without spawning
//!   subprocesses or touching the host clipboard. `omniput-clipboard` adds only
//!   process startup and platform backends (`wayland` now, `windows` in P9c).
//! - **Versioned protobuf wire protocol (`omniput.clipboard.v1`):**
//!   Matches the workspace's `prost` convention (`omniput-proto`). Every
//!   packet is wrapped in `ClipboardPacket { version = 1, kind }` with native
//!   `bytes` fields for payloads. Packets `<= MAX_MODULE_MESSAGE_BYTES`
//!   (`4096 B`) travel via `ModuleHandle::send_message`, while larger Offers
//!   (up to `inline_max_bytes`, default `64 KiB`) and lazy `FetchResponse`
//!   blobs (up to `max_bytes`, default `32 MiB`) travel seamlessly via
//!   `ModuleHandle::send_blob`.
//! - **Sync rules & sequence numbers:**
//!   Each source maintains a monotonic `seq` incremented on non-echo local
//!   changes. `Offer` is sent *only* when focus moves from this PC to an online
//!   peer running `clipboard` (`from.is_local && !to.is_local`) and the local
//!   clipboard changed since the last offer to that peer. `Clear { seq }` is
//!   sent when an already-offered secret entry is cleared or replaced; the
//!   receiver clears its clipboard only if it still holds that exact
//!   `(peer_fp, seq)` offer. Content placed by the module never triggers
//!   re-offers (no echo).
//! - **Confidentiality:**
//!   Clipboard payload bytes are never logged (`Debug` impls redact payloads)
//!   and never written to disk; all received payloads live in memory only.

pub mod backend;
pub mod config;
pub mod engine;
pub mod format;
pub mod wire;

pub use backend::{
    BackendEvent, ClipboardBackend, FakeClipboardBackend, FakeClipboardHandle, FakeClipboardOwner,
    FetchFailure, LocalClipboardData, OutboundOsOffer, ReadSelectionError,
};
pub use config::{
    CLIPBOARD_MODULE_NAME, CLIPBOARD_PROTOCOL_VERSION, ClipboardConfig, DEFAULT_INLINE_MAX_BYTES,
    DEFAULT_MAX_BYTES, parse_and_validate_config, validate_config_section,
};
pub use engine::{
    ClipboardEngine, ClipboardRunner, DEFAULT_FETCH_TIMEOUT, LogSink, clipboard_module_options,
};
pub use format::{
    ClipboardFormat, FormatError, LINUX_HTML_READ_PRIORITY, LINUX_TEXT_MIME_ALIASES,
    LINUX_TEXT_READ_PRIORITY, MIME_HTML, MIME_IMAGE_PNG, MIME_SECRET_HINT, MIME_TEXT_UTF8,
    SECRET_HINT_VALUE, image_format_from_mime, is_secret_hint_value, normalize_html,
    normalize_image_to_png, normalize_text, validate_png_bytes,
};
pub use omniput_module_sdk::IpcError;
pub use wire::{
    ClearPacket, ClipboardPacket, FetchOutcome, FetchPacket, FetchRefusal, FetchResponsePacket,
    OfferPacket, WireError,
};
