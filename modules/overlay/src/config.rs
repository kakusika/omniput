//! Configuration parsing, hotkey syntax parsing, and validation for the `overlay` module.

use omniput_module_sdk::{ModuleConfigSection, ModuleValidationError};
use serde::Deserialize;

/// Registered module name for `omniput-overlay`.
pub const OVERLAY_MODULE_NAME: &str = "overlay";

/// Wire protocol version advertised via `omniput-module-sdk`.
pub const OVERLAY_PROTOCOL_VERSION: u32 = 1;

/// Default global hotkey used to summon the radial menu.
pub const DEFAULT_HOTKEY: &str = "ctrl+alt+space";

/// Configuration for the `overlay` section in `config.ctmt`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverlayConfig {
    /// Whether the global radial menu hotkey is active (`true` by default).
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Global hotkey chord (e.g. `"ctrl+alt+space"`, `"alt+shift+f1"`).
    #[serde(default = "default_hotkey")]
    pub hotkey: String,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            enabled: default_enabled(),
            hotkey: default_hotkey(),
        }
    }
}

const fn default_enabled() -> bool {
    true
}

fn default_hotkey() -> String {
    DEFAULT_HOTKEY.to_string()
}

/// Primary key supported by the overlay hotkey parser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyKey {
    Space,
    Tab,
    Escape,
    Enter,
    Letter(u8),
    Digit(u8),
    Function(u8),
}

/// Parsed global hotkey chord.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotkeySpec {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    pub key: HotkeyKey,
}

impl Default for HotkeySpec {
    fn default() -> Self {
        Self {
            ctrl: true,
            alt: true,
            shift: false,
            win: false,
            key: HotkeyKey::Space,
        }
    }
}

/// Parses a hotkey chord string such as `"ctrl+alt+space"` or `"alt+f1"`.
pub fn parse_hotkey(spec: &str) -> Result<HotkeySpec, String> {
    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut win = false;
    let mut key: Option<HotkeyKey> = None;

    for raw in spec.split('+') {
        let tok = raw.trim().to_ascii_lowercase();
        if tok.is_empty() {
            return Err(format!("empty token in hotkey '{spec}'"));
        }
        match tok.as_str() {
            "ctrl" | "control" => ctrl = true,
            "alt" => alt = true,
            "shift" => shift = true,
            "win" | "super" | "meta" => win = true,
            _ => {
                let parsed = parse_primary_key(&tok)
                    .ok_or_else(|| format!("unknown key '{tok}' in hotkey '{spec}'"))?;
                if key.replace(parsed).is_some() {
                    return Err(format!("multiple primary keys in hotkey '{spec}'"));
                }
            }
        }
    }

    let key = key.ok_or_else(|| format!("missing primary key in hotkey '{spec}'"))?;
    let has_mod = ctrl || alt || shift || win;
    if !has_mod && !matches!(key, HotkeyKey::Function(_)) {
        return Err(format!(
            "hotkey '{spec}' must include a modifier (ctrl, alt, shift, win) or be F1-F12"
        ));
    }

    Ok(HotkeySpec {
        ctrl,
        alt,
        shift,
        win,
        key,
    })
}

fn parse_primary_key(tok: &str) -> Option<HotkeyKey> {
    match tok {
        "space" => Some(HotkeyKey::Space),
        "tab" => Some(HotkeyKey::Tab),
        "esc" | "escape" => Some(HotkeyKey::Escape),
        "enter" | "return" => Some(HotkeyKey::Enter),
        _ if tok.len() == 1 => {
            let b = tok.as_bytes()[0];
            if b.is_ascii_lowercase() {
                Some(HotkeyKey::Letter(b.to_ascii_uppercase()))
            } else if b.is_ascii_digit() {
                Some(HotkeyKey::Digit(b))
            } else {
                None
            }
        }
        _ if tok.starts_with('f') => {
            let num: u8 = tok[1..].parse().ok()?;
            if (1..=12).contains(&num) {
                Some(HotkeyKey::Function(num))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Parses and validates a [`ModuleConfigSection`] for `overlay`.
///
/// An absent section (`!sec.present`) resolves to [`OverlayConfig::default()`]
/// with zero validation errors.
pub fn parse_and_validate_config(
    sec: &ModuleConfigSection,
) -> Result<(OverlayConfig, HotkeySpec), Vec<ModuleValidationError>> {
    if !sec.present {
        let cfg = OverlayConfig::default();
        return Ok((cfg, HotkeySpec::default()));
    }
    let file = sec.primary_source_file().unwrap_or("").to_string();
    let parsed: OverlayConfig = match sec.deserialize() {
        Ok(Some(v)) => v,
        Ok(None) => return Ok((OverlayConfig::default(), HotkeySpec::default())),
        Err(err) => {
            return Err(vec![ModuleValidationError::new(file, "", err.to_string())]);
        }
    };
    match parse_hotkey(&parsed.hotkey) {
        Ok(spec) => Ok((parsed, spec)),
        Err(err) => Err(vec![ModuleValidationError::new(
            file,
            "overlay.hotkey",
            err,
        )]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hotkey_accepts_modifiers_and_keys() {
        assert_eq!(parse_hotkey("ctrl+alt+space").unwrap(), HotkeySpec::default());
        assert_eq!(
            parse_hotkey(" Shift + Super + K ").unwrap(),
            HotkeySpec {
                ctrl: false,
                alt: false,
                shift: true,
                win: true,
                key: HotkeyKey::Letter(b'K'),
            }
        );
        assert_eq!(
            parse_hotkey("F8").unwrap(),
            HotkeySpec {
                ctrl: false,
                alt: false,
                shift: false,
                win: false,
                key: HotkeyKey::Function(8),
            }
        );
    }

    #[test]
    fn parse_hotkey_rejects_invalid_specs() {
        assert!(parse_hotkey("").is_err());
        assert!(parse_hotkey("ctrl+alt").is_err());
        assert!(parse_hotkey("space").is_err());
        assert!(parse_hotkey("ctrl+a+b").is_err());
        assert!(parse_hotkey("ctrl+unknownkey").is_err());
    }
}
