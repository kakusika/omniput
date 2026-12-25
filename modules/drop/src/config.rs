//! Declarative `drop: (...)` module configuration parsing and validation.

use omniput_module_sdk::{ModuleConfigSection, ModuleValidationError};
use serde::Deserialize;

use crate::protocol::MAX_FILE_BYTES;

pub const DROP_MODULE_NAME: &str = "drop";
/// Version of [`crate::protocol`]. PCs exchange files only when it is the same
/// on both.
pub const DROP_PROTOCOL_VERSION: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DropConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub auto_send_single_peer: bool,
    #[serde(default = "default_max_bytes")]
    pub max_bytes: u64,
}

const fn default_true() -> bool {
    true
}

const fn default_max_bytes() -> u64 {
    MAX_FILE_BYTES as u64
}

impl Default for DropConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_send_single_peer: true,
            max_bytes: default_max_bytes(),
        }
    }
}

/// Parses and validates the `drop:` config section from core.
pub fn parse_and_validate_config(
    sec: &ModuleConfigSection,
) -> Result<DropConfig, Vec<ModuleValidationError>> {
    if !sec.present {
        return Ok(DropConfig::default());
    }
    let file = sec.primary_source_file().unwrap_or("config.ctmt");
    let cfg: DropConfig = match sec.deserialize() {
        Ok(Some(c)) => c,
        Ok(None) => return Ok(DropConfig::default()),
        Err(err) => {
            return Err(vec![ModuleValidationError::new(
                file,
                "drop",
                err.to_string(),
            )]);
        }
    };

    let mut errors = Vec::new();
    if cfg.max_bytes == 0 || cfg.max_bytes > MAX_FILE_BYTES as u64 {
        errors.push(ModuleValidationError::new(
            file,
            "drop.max_bytes",
            format!("must be between 1 and {} bytes", MAX_FILE_BYTES),
        ));
    }
    if errors.is_empty() {
        Ok(cfg)
    } else {
        Err(errors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_config_sends_at_once() {
        let cfg = DropConfig::default();
        assert!(cfg.enabled);
        assert!(cfg.auto_send_single_peer);
        assert_eq!(cfg.max_bytes, MAX_FILE_BYTES as u64);
    }
}
