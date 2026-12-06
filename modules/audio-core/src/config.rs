//! Configuration parsing and validation for the `audio` module.

use omniput_module_sdk::{ModuleConfigSection, ModuleValidationError};
use serde::Deserialize;

/// Registered module name for `omniput-audio`.
pub const AUDIO_MODULE_NAME: &str = "audio";

/// Wire protocol version advertised via `omniput-module-sdk`.
pub const AUDIO_PROTOCOL_VERSION: u32 = 1;

/// Default PCM sample rate (48 kHz).
pub const DEFAULT_SAMPLE_RATE: u32 = 48_000;

/// Default channel count (stereo).
pub const DEFAULT_CHANNELS: u16 = 2;

/// Default frame duration in milliseconds.
pub const DEFAULT_FRAME_MS: u16 = 20;

/// Default jitter buffer target depth in frames.
pub const DEFAULT_JITTER_FRAMES: u16 = 3;

/// Configuration for the `audio` section in `config.ctmt`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AudioConfig {
    /// Whether the audio module is active (`true` by default).
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Whether to play audio received from remote peers (`true` by default).
    #[serde(default = "default_listen")]
    pub listen: bool,
    /// Whether to capture and stream local audio to remote peers (`false` by default
    /// to avoid feedback loops when loopback capture is active).
    #[serde(default = "default_send")]
    pub send: bool,
    /// UDP port to bind locally (`0` = OS-assigned ephemeral port).
    #[serde(default)]
    pub listen_port: u16,
    /// PCM sample rate in Hz (`8000..=192000`, default `48000`).
    #[serde(default = "default_sample_rate")]
    pub sample_rate: u32,
    /// Channel count (`1` or `2`, default `2`).
    #[serde(default = "default_channels")]
    pub channels: u16,
    /// Frame duration in ms (`5..=60`, default `20`).
    #[serde(default = "default_frame_ms")]
    pub frame_ms: u16,
    /// Jitter buffer target depth in frames (`1..=20`, default `3`).
    #[serde(default = "default_jitter_frames")]
    pub jitter_frames: u16,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            enabled: default_enabled(),
            listen: default_listen(),
            send: default_send(),
            listen_port: 0,
            sample_rate: default_sample_rate(),
            channels: default_channels(),
            frame_ms: default_frame_ms(),
            jitter_frames: default_jitter_frames(),
        }
    }
}

impl AudioConfig {
    /// Number of interleaved `i16` samples in one frame.
    #[must_use]
    pub fn frame_samples(&self) -> usize {
        (self.sample_rate as usize * self.frame_ms as usize / 1000) * self.channels as usize
    }
}

const fn default_enabled() -> bool {
    true
}

const fn default_listen() -> bool {
    true
}

const fn default_send() -> bool {
    false
}

const fn default_sample_rate() -> u32 {
    DEFAULT_SAMPLE_RATE
}

const fn default_channels() -> u16 {
    DEFAULT_CHANNELS
}

const fn default_frame_ms() -> u16 {
    DEFAULT_FRAME_MS
}

const fn default_jitter_frames() -> u16 {
    DEFAULT_JITTER_FRAMES
}

/// Parses and validates a [`ModuleConfigSection`] for `audio`.
pub fn parse_and_validate_config(
    sec: &ModuleConfigSection,
) -> Result<AudioConfig, Vec<ModuleValidationError>> {
    if !sec.present {
        return Ok(AudioConfig::default());
    }
    let file = sec.primary_source_file().unwrap_or("").to_string();
    let parsed: AudioConfig = match sec.deserialize() {
        Ok(Some(v)) => v,
        Ok(None) => return Ok(AudioConfig::default()),
        Err(err) => {
            return Err(vec![ModuleValidationError::new(file, "", err.to_string())]);
        }
    };

    let mut errors = Vec::new();
    if !(8_000..=192_000).contains(&parsed.sample_rate) {
        errors.push(ModuleValidationError::new(
            file.clone(),
            "audio.sample_rate",
            "sample_rate must be between 8000 and 192000 Hz",
        ));
    }
    if !(1..=2).contains(&parsed.channels) {
        errors.push(ModuleValidationError::new(
            file.clone(),
            "audio.channels",
            "channels must be 1 or 2",
        ));
    }
    if !(5..=60).contains(&parsed.frame_ms) {
        errors.push(ModuleValidationError::new(
            file.clone(),
            "audio.frame_ms",
            "frame_ms must be between 5 and 60",
        ));
    }
    if !(1..=20).contains(&parsed.jitter_frames) {
        errors.push(ModuleValidationError::new(
            file,
            "audio.jitter_frames",
            "jitter_frames must be between 1 and 20",
        ));
    }

    if errors.is_empty() {
        Ok(parsed)
    } else {
        Err(errors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_computes_20ms_stereo_48khz_frame_size() {
        let cfg = AudioConfig::default();
        assert!(cfg.enabled);
        assert!(cfg.listen);
        assert!(!cfg.send);
        assert_eq!(cfg.frame_samples(), 1920);
    }

    #[test]
    fn invalid_audio_ranges_are_rejected() {
        let ctmt = "audio: (sample_rate: 1000, channels: 5, frame_ms: 1, jitter_frames: 0)";
        let sec = ModuleConfigSection {
            module_name: "audio".into(),
            generation: 1,
            present: true,
            merged_ctmt: ctmt.into(),
            value: omniput_config::parse_module_section_value("audio", ctmt).ok(),
            layers: vec![],
        };
        let errs = parse_and_validate_config(&sec).unwrap_err();
        assert_eq!(errs.len(), 4);
    }
}
