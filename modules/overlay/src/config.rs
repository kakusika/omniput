//! Configuration parsing, hotkey syntax parsing, action parsing, and validation
//! for the `overlay` module.

use omniput_module_sdk::{ModuleConfigSection, ModuleValidationError};
use omniput_proto::KeyCode;
use serde::Deserialize;

/// Registered module name for `omniput-overlay`.
pub const OVERLAY_MODULE_NAME: &str = "overlay";

/// Wire protocol version advertised via `omniput-module-sdk`.
pub const OVERLAY_PROTOCOL_VERSION: u32 = 1;

/// Default global hotkey used to summon the overlay menu.
pub const DEFAULT_HOTKEY: &str = "ctrl+alt+space";

/// Minimum and maximum allowed grid columns.
pub const MIN_GRID_COLUMNS: u32 = 1;
pub const MAX_GRID_COLUMNS: u32 = 6;

/// Maximum allowed pinned margin in logical pixels.
pub const MAX_PINNED_MARGIN: u32 = 200;

/// Visual layout style for an overlay surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayStyle {
    /// Circular radial wheel (popup only).
    #[default]
    Radial,
    /// Flat rectangular tile grid.
    Grid,
    /// Rectangular tile grid grouped by section headers and horizontal separators.
    SectionedGrid,
}

/// Screen edge or corner anchor for the persistent pinned overlay HUD.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PinnedAnchor {
    TopLeft,
    TopRight,
    BottomLeft,
    #[default]
    BottomRight,
    Top,
    Bottom,
    Left,
    Right,
}

/// Configuration for the persistent non-focus-stealing pinned overlay HUD.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinnedOverlayConfig {
    /// Whether the persistent pinned HUD is shown (`false` by default).
    #[serde(default)]
    pub enabled: bool,
    /// Layout style for the pinned HUD (`"sectioned_grid"` by default; `"radial"` is invalid).
    #[serde(default = "default_pinned_style")]
    pub style: OverlayStyle,
    /// Screen edge or corner anchor (`"bottom-right"` by default).
    #[serde(default)]
    pub anchor: PinnedAnchor,
    /// Margin from anchored screen edge(s) in logical pixels (`16` by default, max `200`).
    #[serde(default = "default_pinned_margin")]
    pub margin: u32,
    /// Number of tile columns (`2` by default, `1..=6`).
    #[serde(default = "default_pinned_columns")]
    pub columns: u32,
}

impl Default for PinnedOverlayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            style: default_pinned_style(),
            anchor: PinnedAnchor::default(),
            margin: default_pinned_margin(),
            columns: default_pinned_columns(),
        }
    }
}

const fn default_pinned_style() -> OverlayStyle {
    OverlayStyle::SectionedGrid
}

const fn default_pinned_margin() -> u32 {
    16
}

const fn default_pinned_columns() -> u32 {
    2
}

/// Single custom item configured under `overlay.sections`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverlayItemConfig {
    pub label: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    pub action: String,
}

/// Custom user-defined section under `overlay.sections`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverlaySectionConfig {
    pub title: String,
    #[serde(default)]
    pub items: Vec<OverlayItemConfig>,
}

/// Configuration for the `overlay` section in `config.ctmt`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverlayConfig {
    /// Whether the overlay module is active (`true` by default).
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Global hotkey chord (e.g. `"ctrl+alt+space"`, `"alt+shift+f1"`).
    #[serde(default = "default_hotkey")]
    pub hotkey: String,
    /// Popup layout style (`"radial"` by default).
    #[serde(default)]
    pub style: OverlayStyle,
    /// Number of tile columns for grid / sectioned_grid popups (`3` by default, `1..=6`).
    #[serde(default = "default_columns")]
    pub columns: u32,
    /// Persistent pinned HUD configuration.
    #[serde(default)]
    pub pinned: PinnedOverlayConfig,
    /// Additional user-defined action sections (e.g. shortcuts).
    #[serde(default)]
    pub sections: Vec<OverlaySectionConfig>,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            enabled: default_enabled(),
            hotkey: default_hotkey(),
            style: OverlayStyle::default(),
            columns: default_columns(),
            pinned: PinnedOverlayConfig::default(),
            sections: Vec::new(),
        }
    }
}

const fn default_enabled() -> bool {
    true
}

fn default_hotkey() -> String {
    DEFAULT_HOTKEY.to_string()
}

const fn default_columns() -> u32 {
    3
}

/// Action attached to an overlay sector or tile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayAction {
    /// Return input focus to the local PC.
    ReturnHome,
    /// Move input focus to the named remote peer.
    GoToPeer(String),
    /// Toggle remap paused/active state on `omniput-daemon`.
    ToggleRemapPaused,
    /// Inject a key chord on the currently focused PC.
    ///
    /// Safety: key names must never be logged or persisted.
    SendKeys(Vec<String>),
    /// Placeholder/demo action when no daemon is connected.
    Demo(String),
}

/// Parses an overlay action specifier string.
///
/// Supported forms:
/// - `"home"` -> [`OverlayAction::ReturnHome`]
/// - `"go:<pc>"` -> [`OverlayAction::GoToPeer`] (non-empty peer name)
/// - `"toggle_remap"` -> [`OverlayAction::ToggleRemapPaused`]
/// - `"keys:<Key1>+<Key2>+..."` -> [`OverlayAction::SendKeys`] (1..=8 valid canonical key names)
pub fn parse_overlay_action(spec: &str) -> Result<OverlayAction, String> {
    let trimmed = spec.trim();
    if trimmed == "home" {
        return Ok(OverlayAction::ReturnHome);
    }
    if trimmed == "toggle_remap" {
        return Ok(OverlayAction::ToggleRemapPaused);
    }
    if let Some(peer) = trimmed.strip_prefix("go:") {
        let peer = peer.trim();
        if peer.is_empty() {
            return Err("overlay action 'go:' requires a non-empty peer name".to_string());
        }
        return Ok(OverlayAction::GoToPeer(peer.to_string()));
    }
    if let Some(chord) = trimmed.strip_prefix("keys:") {
        let mut keys = Vec::new();
        for raw in chord.split('+') {
            let key = raw.trim();
            if key.is_empty() {
                return Err(
                    "overlay action 'keys:' must contain 1 to 8 non-empty key names".to_string(),
                );
            }
            keys.push(key.to_string());
        }
        if !(1..=8).contains(&keys.len()) {
            return Err(format!(
                "overlay action 'keys:' requires 1 to 8 keys (got {})",
                keys.len()
            ));
        }
        for (idx, key) in keys.iter().enumerate() {
            if KeyCode::from_name(key).is_none() {
                // Safety: do not echo key names into error messages or logs.
                return Err(format!(
                    "overlay action 'keys:' contains an unknown key name at position {}",
                    idx + 1
                ));
            }
        }
        return Ok(OverlayAction::SendKeys(keys));
    }
    Err(
        "unknown overlay action (expected 'home', 'go:<pc>', 'toggle_remap', or 'keys:<Key1>+...')"
            .to_string(),
    )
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

/// Validates an already-deserialized [`OverlayConfig`], returning the parsed
/// [`HotkeySpec`] on success or all validation errors on failure.
pub fn validate_overlay_config(
    parsed: &OverlayConfig,
    file: &str,
) -> Result<HotkeySpec, Vec<ModuleValidationError>> {
    let mut errors = Vec::new();

    let hotkey_spec = match parse_hotkey(&parsed.hotkey) {
        Ok(spec) => Some(spec),
        Err(err) => {
            errors.push(ModuleValidationError::new(
                file.to_string(),
                "overlay.hotkey",
                err,
            ));
            None
        }
    };

    if !(MIN_GRID_COLUMNS..=MAX_GRID_COLUMNS).contains(&parsed.columns) {
        errors.push(ModuleValidationError::new(
            file.to_string(),
            "overlay.columns",
            format!(
                "columns must be between {MIN_GRID_COLUMNS} and {MAX_GRID_COLUMNS} (got {})",
                parsed.columns
            ),
        ));
    }

    if parsed.pinned.style == OverlayStyle::Radial {
        errors.push(ModuleValidationError::new(
            file.to_string(),
            "overlay.pinned.style",
            "pinned overlay style cannot be 'radial' (use 'grid' or 'sectioned_grid')",
        ));
    }

    if parsed.pinned.margin > MAX_PINNED_MARGIN {
        errors.push(ModuleValidationError::new(
            file.to_string(),
            "overlay.pinned.margin",
            format!(
                "pinned margin must be at most {MAX_PINNED_MARGIN} (got {})",
                parsed.pinned.margin
            ),
        ));
    }

    if !(MIN_GRID_COLUMNS..=MAX_GRID_COLUMNS).contains(&parsed.pinned.columns) {
        errors.push(ModuleValidationError::new(
            file.to_string(),
            "overlay.pinned.columns",
            format!(
                "pinned columns must be between {MIN_GRID_COLUMNS} and {MAX_GRID_COLUMNS} (got {})",
                parsed.pinned.columns
            ),
        ));
    }

    for (sec_idx, section) in parsed.sections.iter().enumerate() {
        for (item_idx, item) in section.items.iter().enumerate() {
            if item.label.trim().is_empty() {
                errors.push(ModuleValidationError::new(
                    file.to_string(),
                    format!("overlay.sections[{sec_idx}].items[{item_idx}].label"),
                    "overlay item label must not be empty",
                ));
            }
            if let Err(err) = parse_overlay_action(&item.action) {
                errors.push(ModuleValidationError::new(
                    file.to_string(),
                    format!("overlay.sections[{sec_idx}].items[{item_idx}].action"),
                    err,
                ));
            }
        }
    }

    if errors.is_empty() {
        Ok(hotkey_spec.unwrap_or_default())
    } else {
        Err(errors)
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
    let spec = validate_overlay_config(&parsed, &file)?;
    Ok((parsed, spec))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hotkey_accepts_modifiers_and_keys() {
        assert_eq!(
            parse_hotkey("ctrl+alt+space").unwrap(),
            HotkeySpec::default()
        );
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

    #[test]
    fn parse_overlay_action_accepts_all_valid_forms() {
        assert_eq!(
            parse_overlay_action("home").unwrap(),
            OverlayAction::ReturnHome
        );
        assert_eq!(
            parse_overlay_action("go:windows").unwrap(),
            OverlayAction::GoToPeer("windows".to_string())
        );
        assert_eq!(
            parse_overlay_action("toggle_remap").unwrap(),
            OverlayAction::ToggleRemapPaused
        );
        assert_eq!(
            parse_overlay_action("keys:LeftCtrl+C").unwrap(),
            OverlayAction::SendKeys(vec!["LeftCtrl".to_string(), "C".to_string()])
        );
        assert_eq!(
            parse_overlay_action("keys:LeftCtrl+LeftShift+V").unwrap(),
            OverlayAction::SendKeys(vec![
                "LeftCtrl".to_string(),
                "LeftShift".to_string(),
                "V".to_string(),
            ])
        );
    }

    #[test]
    fn parse_overlay_action_rejects_invalid_forms() {
        assert!(parse_overlay_action("").is_err());
        assert!(parse_overlay_action("go:").is_err());
        assert!(parse_overlay_action("go:   ").is_err());
        assert!(parse_overlay_action("keys:").is_err());
        assert!(parse_overlay_action("keys:LeftCtrl+").is_err());
        assert!(parse_overlay_action("keys:NotARealKey").is_err());
        assert!(
            parse_overlay_action("keys:A+B+C+D+E+F+G+H+I").is_err(),
            "more than 8 keys should be rejected"
        );
        assert!(parse_overlay_action("unknown_action").is_err());
    }

    #[test]
    fn deserialize_minimal_and_full_overlay_config() {
        // Existing minimal config continues to deserialize with defaults.
        let minimal_json = r#"{"enabled": true, "hotkey": "ctrl+alt+space"}"#;
        let minimal: OverlayConfig = serde_json::from_str(minimal_json).unwrap();
        assert_eq!(minimal.style, OverlayStyle::Radial);
        assert_eq!(minimal.columns, 3);
        assert!(!minimal.pinned.enabled);
        assert_eq!(minimal.pinned.style, OverlayStyle::SectionedGrid);
        assert_eq!(minimal.pinned.anchor, PinnedAnchor::BottomRight);
        assert_eq!(minimal.pinned.margin, 16);
        assert_eq!(minimal.pinned.columns, 2);
        assert!(minimal.sections.is_empty());
        assert!(validate_overlay_config(&minimal, "config.ctmt").is_ok());

        // Full config with grid/sectioned_grid, pinned, and custom sections.
        let full_json = r#"{
            "enabled": true,
            "hotkey": "ctrl+alt+space",
            "style": "sectioned_grid",
            "columns": 4,
            "pinned": {
                "enabled": true,
                "style": "grid",
                "anchor": "top-right",
                "margin": 24,
                "columns": 2
            },
            "sections": [
                {
                    "title": "Shortcuts",
                    "items": [
                        {"label": "Copy", "subtitle": "Ctrl+C", "action": "keys:LeftCtrl+C"},
                        {"label": "Home", "action": "home"},
                        {"label": "Win", "action": "go:windows"},
                        {"label": "Pause", "action": "toggle_remap"}
                    ]
                }
            ]
        }"#;
        let full: OverlayConfig = serde_json::from_str(full_json).unwrap();
        assert_eq!(full.style, OverlayStyle::SectionedGrid);
        assert_eq!(full.columns, 4);
        assert!(full.pinned.enabled);
        assert_eq!(full.pinned.style, OverlayStyle::Grid);
        assert_eq!(full.pinned.anchor, PinnedAnchor::TopRight);
        assert_eq!(full.pinned.margin, 24);
        assert_eq!(full.pinned.columns, 2);
        assert_eq!(full.sections.len(), 1);
        assert_eq!(full.sections[0].items.len(), 4);
        assert!(validate_overlay_config(&full, "config.ctmt").is_ok());
    }

    #[test]
    fn reject_invalid_anchor_and_validation_constraints() {
        // Invalid anchor fails serde deserialization.
        let bad_anchor = r#"{"pinned": {"anchor": "center-middle"}}"#;
        assert!(serde_json::from_str::<OverlayConfig>(bad_anchor).is_err());

        // pinned.style == radial fails validation.
        let mut cfg = OverlayConfig::default();
        cfg.pinned.style = OverlayStyle::Radial;
        let errs = validate_overlay_config(&cfg, "config.ctmt").unwrap_err();
        assert!(errs.iter().any(|e| e.key_path == "overlay.pinned.style"));

        // Out-of-range columns and margin fail validation.
        let cfg2 = OverlayConfig {
            columns: 0,
            pinned: PinnedOverlayConfig {
                columns: 7,
                margin: 201,
                ..PinnedOverlayConfig::default()
            },
            ..OverlayConfig::default()
        };
        let errs2 = validate_overlay_config(&cfg2, "config.ctmt").unwrap_err();
        assert!(errs2.iter().any(|e| e.key_path == "overlay.columns"));
        assert!(errs2.iter().any(|e| e.key_path == "overlay.pinned.columns"));
        assert!(errs2.iter().any(|e| e.key_path == "overlay.pinned.margin"));

        // Invalid custom section item action fails validation.
        let mut cfg3 = OverlayConfig::default();
        cfg3.sections.push(OverlaySectionConfig {
            title: "Bad".to_string(),
            items: vec![OverlayItemConfig {
                label: "Broken".to_string(),
                subtitle: None,
                action: "keys:NotAKey".to_string(),
            }],
        });
        let errs3 = validate_overlay_config(&cfg3, "config.ctmt").unwrap_err();
        assert!(
            errs3
                .iter()
                .any(|e| e.key_path == "overlay.sections[0].items[0].action")
        );
    }
}
