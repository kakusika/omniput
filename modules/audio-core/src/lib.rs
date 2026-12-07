//! `omniput-audio-core`: OS-independent audio sharing configuration, encrypted
//! UDP packet framing, control negotiation, and jitter buffering.

pub mod config;
pub mod jitter;
pub mod wire;

pub use config::{
    AUDIO_MODULE_NAME, AUDIO_PROTOCOL_VERSION, AudioConfig, parse_and_validate_config,
};
pub use jitter::JitterBuffer;
pub use wire::{
    AUDIO_HEADER_LEN, AudioCodec, AudioControlHello, AudioPacket, AudioWireError,
    open_audio_packet, seal_audio_packet,
};
