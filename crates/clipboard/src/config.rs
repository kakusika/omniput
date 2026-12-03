//! Configuration parsing and validation for the `clipboard` module.

use omniput_module_sdk::{MAX_BLOB_BYTES, ModuleConfigSection, ModuleValidationError};
use serde::Deserialize;

/// Registered module name for `omniput-clipboard`.
pub const CLIPBOARD_MODULE_NAME: &str = "clipboard";

/// Wire protocol version advertised to peers via `omniput-module-sdk`.
pub const CLIPBOARD_PROTOCOL_VERSION: u32 = 1;

/// Default maximum size per offered/fetched clipboard item (`32 MiB`).
pub const DEFAULT_MAX_BYTES: u64 = 33_554_432;

/// Default threshold below which clipboard payloads travel inline inside `Offer` (`64 KiB`).
pub const DEFAULT_INLINE_MAX_BYTES: u64 = 65_536;

/// Configuration for the `clipboard` section in `config.ctmt`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClipboardConfig {
    /// Whether offering and serving clipboard contents is active (`true` by default).
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Maximum allowed byte size per clipboard format item (default `32 MiB`, max `64 MiB`).
    #[serde(default = "default_max_bytes")]
    pub max_bytes: u64,
    /// Payloads at or below this size are sent inline with `Offer` (default `64 KiB`).
    #[serde(default = "default_inline_max_bytes")]
    pub inline_max_bytes: u64,
    /// Whether items marked secret (e.g. `x-kde-passwordManagerHint = secret`) are offered.
    #[serde(default = "default_send_secrets")]
    pub send_secrets: bool,
}

impl Default for ClipboardConfig {
    fn default() -> Self {
        Self {
            enabled: default_enabled(),
            max_bytes: default_max_bytes(),
            inline_max_bytes: default_inline_max_bytes(),
            send_secrets: default_send_secrets(),
        }
    }
}

const fn default_enabled() -> bool {
    true
}

const fn default_max_bytes() -> u64 {
    DEFAULT_MAX_BYTES
}

const fn default_inline_max_bytes() -> u64 {
    DEFAULT_INLINE_MAX_BYTES
}

const fn default_send_secrets() -> bool {
    true
}

/// Parses and validates a [`ModuleConfigSection`] for `clipboard`.
///
/// An absent section (`!sec.present`) resolves to [`ClipboardConfig::default()`]
/// with zero validation errors.
pub fn parse_and_validate_config(
    sec: &ModuleConfigSection,
) -> Result<ClipboardConfig, Vec<ModuleValidationError>> {
    if !sec.present {
        return Ok(ClipboardConfig::default());
    }
    let file = sec.primary_source_file().unwrap_or("").to_string();
    let parsed: ClipboardConfig = match sec.deserialize() {
        Ok(Some(v)) => v,
        Ok(None) => return Ok(ClipboardConfig::default()),
        Err(err) => {
            return Err(vec![ModuleValidationError::new(file, "", err.to_string())]);
        }
    };

    let mut errors = Vec::new();
    if parsed.max_bytes == 0 || parsed.max_bytes > MAX_BLOB_BYTES as u64 {
        errors.push(ModuleValidationError::new(
            file.clone(),
            "max_bytes",
            format!(
                "max_bytes must be between 1 and {} bytes (got {})",
                MAX_BLOB_BYTES, parsed.max_bytes
            ),
        ));
    }
    if parsed.inline_max_bytes > parsed.max_bytes {
        errors.push(ModuleValidationError::new(
            file,
            "inline_max_bytes",
            format!(
                "inline_max_bytes ({}) must not exceed max_bytes ({})",
                parsed.inline_max_bytes, parsed.max_bytes
            ),
        ));
    }

    if errors.is_empty() {
        Ok(parsed)
    } else {
        Err(errors)
    }
}

/// Validator callback suitable for [`omniput_module_sdk::ModuleOptions::with_validator`].
#[must_use]
pub fn validate_config_section(sec: &ModuleConfigSection) -> Vec<ModuleValidationError> {
    parse_and_validate_config(sec).err().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use omniput_module_sdk::{ConfigLayerSource, ModuleConfigLayer};

    fn make_section(ctmt: &str) -> ModuleConfigSection {
        let value = omniput_config::parse_module_section_value(CLIPBOARD_MODULE_NAME, ctmt).ok();
        ModuleConfigSection {
            module_name: CLIPBOARD_MODULE_NAME.to_string(),
            generation: 1,
            present: true,
            merged_ctmt: ctmt.to_string(),
            value,
            layers: vec![ModuleConfigLayer {
                source: ConfigLayerSource::Config,
                file_path: "/tmp/config.ctmt".to_string(),
                ctmt: ctmt.to_string(),
                value: None,
            }],
        }
    }

    #[test]
    fn absent_section_uses_defaults() {
        let sec = ModuleConfigSection {
            module_name: CLIPBOARD_MODULE_NAME.to_string(),
            generation: 1,
            present: false,
            merged_ctmt: String::new(),
            value: None,
            layers: Vec::new(),
        };
        let cfg = parse_and_validate_config(&sec).unwrap();
        assert_eq!(cfg, ClipboardConfig::default());
    }

    #[test]
    fn partial_section_fills_defaults() {
        let sec = make_section("clipboard: (send_secrets: false, inline_max_bytes: 1024)");
        let cfg = parse_and_validate_config(&sec).unwrap();
        assert!(cfg.enabled);
        assert_eq!(cfg.max_bytes, DEFAULT_MAX_BYTES);
        assert_eq!(cfg.inline_max_bytes, 1024);
        assert!(!cfg.send_secrets);
    }

    #[test]
    fn rejects_invalid_bounds_and_unknown_keys() {
        let too_big = make_section("clipboard: (max_bytes: 67108865)");
        let errs = parse_and_validate_config(&too_big).unwrap_err();
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0].key_path, "max_bytes");

        let zero_max = make_section("clipboard: (max_bytes: 0)");
        let errs = parse_and_validate_config(&zero_max).unwrap_err();
        assert!(errs.iter().any(|e| e.key_path == "max_bytes"));

        let inline_gt_max = make_section("clipboard: (max_bytes: 1024, inline_max_bytes: 2048)");
        let errs = parse_and_validate_config(&inline_gt_max).unwrap_err();
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0].key_path, "inline_max_bytes");

        let unknown = make_section("clipboard: (primary_selection: true)");
        let errs = parse_and_validate_config(&unknown).unwrap_err();
        assert_eq!(errs.len(), 1);
    }
}
