//! Lock-free global hotkey parser and detector for `omniput-overlay`.
//!
//! Parses the exact same hotkey chord syntax as `modules/overlay/src/config.rs`
//! and tracks physical modifier state on raw `evdev` input with zero heap
//! allocations and zero key logging on the hot path.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::sync::Arc;

use omniput_config::{cotomet, parse_module_section_value};
use omniput_proto::ipc_wire::ipc::StatusResponse;
use omniput_proto::{KeyCode, KeyState};
use serde::Deserialize;

/// Registered module name for `omniput-overlay`.
pub const OVERLAY_MODULE_NAME: &str = "overlay";

/// Default global hotkey chord when `overlay` is registered without an explicit
/// `hotkey` override.
pub const DEFAULT_OVERLAY_HOTKEY: &str = "ctrl+alt+space";

/// Default synthesized popup overlay ID for legacy flat configurations.
pub const DEFAULT_POPUP_ID: &str = "default-popup";

/// Logical modifier bitmask flags for [`OverlayHotkeySpec::mods`].
pub const MOD_CTRL: u8 = 1 << 0;
pub const MOD_ALT: u8 = 1 << 1;
pub const MOD_SHIFT: u8 = 1 << 2;
pub const MOD_META: u8 = 1 << 3;

/// Physical modifier bitmask flags (left and right tracked independently).
const BIT_LCTRL: u8 = 1 << 0;
const BIT_RCTRL: u8 = 1 << 1;
const BIT_LALT: u8 = 1 << 2;
const BIT_RALT: u8 = 1 << 3;
const BIT_LSHIFT: u8 = 1 << 4;
const BIT_RSHIFT: u8 = 1 << 5;
const BIT_LMETA: u8 = 1 << 6;
const BIT_RMETA: u8 = 1 << 7;

/// Parsed global hotkey chord for triggering `omniput-overlay`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverlayHotkeySpec {
    /// Required logical modifier bitmask (`MOD_CTRL | MOD_ALT | MOD_SHIFT | MOD_META`).
    pub mods: u8,
    /// Primary trigger key.
    pub key: KeyCode,
}

impl Default for OverlayHotkeySpec {
    fn default() -> Self {
        Self {
            mods: MOD_CTRL | MOD_ALT,
            key: KeyCode::SPACE,
        }
    }
}

/// Pre-allocated binding pairing an overlay entry `id` with its [`OverlayHotkeySpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayHotkeyBinding {
    pub id: Arc<str>,
    pub spec: OverlayHotkeySpec,
}

impl Default for OverlayHotkeyBinding {
    fn default() -> Self {
        Self {
            id: Arc::from(DEFAULT_POPUP_ID),
            spec: OverlayHotkeySpec::default(),
        }
    }
}

/// High-level overlay hotkey transition emitted off the input hot path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayHotkeyEvent {
    /// Configured overlay hotkey chord was pressed.
    Press,
    /// Active overlay hotkey chord was released (either the trigger key or a
    /// required modifier was released while the chord was active).
    Release,
}

/// Outcome of inspecting a single raw physical key transition in
/// [`OverlayHotkeyDetector::on_key`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayHotkeyOutcome {
    /// Not a suppressed overlay trigger; forward normally.
    Pass,
    /// Configured overlay hotkey at binding index matched on press; emit
    /// [`OverlayHotkeyEvent::Press`] off the hot path and suppress this key
    /// press from downstream stages/`uinput`.
    FirePressAndSuppress(usize),
    /// Suppressed trigger key was released while the hotkey chord at binding
    /// index was active; emit [`OverlayHotkeyEvent::Release`] off the hot path
    /// and suppress this key release from downstream stages/`uinput`.
    FireReleaseAndSuppress(usize),
    /// A required modifier was released while the hotkey chord at binding index
    /// was active; emit [`OverlayHotkeyEvent::Release`] off the hot path
    /// immediately, while forwarding the modifier release normally so the
    /// modifier never sticks down.
    FireReleaseAndPass(usize),
    /// Matching release for a previously suppressed trigger key whose hotkey
    /// release was already emitted (e.g. when a modifier was released first);
    /// suppress without emitting a duplicate release event.
    SuppressRelease,
}

/// Allocation-free physical hotkey detector for `omniput-overlay`.
///
/// Supports multiple concurrent popup hotkey bindings (pre-allocated on config
/// reload) and tracks left and right physical modifiers independently in a
/// single `u8` bitmask so releasing one Ctrl while the other remains held keeps
/// Ctrl active.
#[derive(Debug, Clone, Default)]
pub struct OverlayHotkeyDetector {
    bindings: Vec<OverlayHotkeyBinding>,
    held_phys: u8,
    suppressed_trigger: Option<(usize, KeyCode)>,
    active_binding: Option<usize>,
}

impl OverlayHotkeyDetector {
    /// Creates a detector with no active hotkeys until configured from daemon status.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            bindings: Vec::new(),
            held_phys: 0,
            suppressed_trigger: None,
            active_binding: None,
        }
    }

    /// Returns the currently configured hotkey bindings.
    #[cfg(test)]
    #[must_use]
    pub fn bindings(&self) -> &[OverlayHotkeyBinding] {
        &self.bindings
    }

    /// Returns the pre-allocated overlay `id` for `binding_idx`, if valid.
    #[must_use]
    pub fn binding_id(&self, binding_idx: usize) -> Option<&Arc<str>> {
        self.bindings.get(binding_idx).map(|b| &b.id)
    }

    /// Replaces the active hotkey bindings, resetting tracked state if changed.
    pub fn set_bindings(&mut self, bindings: Vec<OverlayHotkeyBinding>) {
        if self.bindings != bindings {
            self.bindings = bindings;
            self.reset();
        }
    }

    /// Clears all tracked physical modifier and trigger suppression state.
    pub fn reset(&mut self) {
        self.held_phys = 0;
        self.suppressed_trigger = None;
        self.active_binding = None;
    }

    /// Evaluates a single raw physical key press or release with zero
    /// allocations and zero key logging.
    #[must_use]
    pub fn on_key(&mut self, code: KeyCode, state: KeyState) -> OverlayHotkeyOutcome {
        let is_modifier = if let Some(bit) = phys_modifier_bit(code) {
            if state.is_pressed() {
                self.held_phys |= bit;
            } else {
                self.held_phys &= !bit;
            }
            true
        } else {
            false
        };

        if state == KeyState::Release
            && let Some((idx, suppressed_code)) = self.suppressed_trigger
            && suppressed_code == code
        {
            self.suppressed_trigger = None;
            if self.active_binding == Some(idx) {
                self.active_binding = None;
                return OverlayHotkeyOutcome::FireReleaseAndSuppress(idx);
            }
            return OverlayHotkeyOutcome::SuppressRelease;
        }

        if self.bindings.is_empty() {
            return OverlayHotkeyOutcome::Pass;
        }

        // If a required modifier is released while the chord is still active
        // (trigger key still held), emit Release immediately while letting the
        // modifier Release pass through to uinput so it never sticks down.
        if is_modifier
            && state == KeyState::Release
            && let Some(idx) = self.active_binding
            && let Some(binding) = self.bindings.get(idx)
            && (active_logical_mods(self.held_phys) & binding.spec.mods) != binding.spec.mods
        {
            self.active_binding = None;
            return OverlayHotkeyOutcome::FireReleaseAndPass(idx);
        }

        if state == KeyState::Press && self.suppressed_trigger.is_none() {
            let logical = active_logical_mods(self.held_phys);
            for (idx, binding) in self.bindings.iter().enumerate() {
                if code == binding.spec.key && logical == binding.spec.mods {
                    self.suppressed_trigger = Some((idx, code));
                    self.active_binding = Some(idx);
                    return OverlayHotkeyOutcome::FirePressAndSuppress(idx);
                }
            }
        }

        OverlayHotkeyOutcome::Pass
    }
}

const fn phys_modifier_bit(code: KeyCode) -> Option<u8> {
    match code {
        KeyCode::LEFT_CTRL => Some(BIT_LCTRL),
        KeyCode::RIGHT_CTRL => Some(BIT_RCTRL),
        KeyCode::LEFT_ALT => Some(BIT_LALT),
        KeyCode::RIGHT_ALT => Some(BIT_RALT),
        KeyCode::LEFT_SHIFT => Some(BIT_LSHIFT),
        KeyCode::RIGHT_SHIFT => Some(BIT_RSHIFT),
        KeyCode::LEFT_META => Some(BIT_LMETA),
        KeyCode::RIGHT_META => Some(BIT_RMETA),
        _ => None,
    }
}

const fn active_logical_mods(held_phys: u8) -> u8 {
    let mut mods = 0u8;
    if held_phys & (BIT_LCTRL | BIT_RCTRL) != 0 {
        mods |= MOD_CTRL;
    }
    if held_phys & (BIT_LALT | BIT_RALT) != 0 {
        mods |= MOD_ALT;
    }
    if held_phys & (BIT_LSHIFT | BIT_RSHIFT) != 0 {
        mods |= MOD_SHIFT;
    }
    if held_phys & (BIT_LMETA | BIT_RMETA) != 0 {
        mods |= MOD_META;
    }
    mods
}

const fn is_function_key(code: KeyCode) -> bool {
    matches!(
        code,
        KeyCode::F1
            | KeyCode::F2
            | KeyCode::F3
            | KeyCode::F4
            | KeyCode::F5
            | KeyCode::F6
            | KeyCode::F7
            | KeyCode::F8
            | KeyCode::F9
            | KeyCode::F10
            | KeyCode::F11
            | KeyCode::F12
    )
}

/// Parses a hotkey chord string matching `modules/overlay/src/config.rs`
/// (`ctrl|control|alt|shift|win|super|meta` + `space|tab|esc|escape|enter|return|a-z|0-9|f1-f12`,
/// case-insensitive, `+`-separated).
pub fn parse_hotkey_spec(spec: &str) -> Result<OverlayHotkeySpec, String> {
    let mut mods = 0u8;
    let mut key: Option<KeyCode> = None;

    for raw in spec.split('+') {
        let tok = raw.trim().to_ascii_lowercase();
        if tok.is_empty() {
            return Err(format!("empty token in hotkey '{spec}'"));
        }
        match tok.as_str() {
            "ctrl" | "control" => mods |= MOD_CTRL,
            "alt" => mods |= MOD_ALT,
            "shift" => mods |= MOD_SHIFT,
            "win" | "super" | "meta" => mods |= MOD_META,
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
    if mods == 0 && !is_function_key(key) {
        return Err(format!(
            "hotkey '{spec}' must include a modifier (ctrl, alt, shift, win) or be F1-F12"
        ));
    }

    Ok(OverlayHotkeySpec { mods, key })
}

fn parse_primary_key(tok: &str) -> Option<KeyCode> {
    match tok {
        "space" => Some(KeyCode::SPACE),
        "tab" => Some(KeyCode::TAB),
        "esc" | "escape" => Some(KeyCode::ESC),
        "enter" | "return" => Some(KeyCode::ENTER),
        "a" => Some(KeyCode::A),
        "b" => Some(KeyCode::B),
        "c" => Some(KeyCode::C),
        "d" => Some(KeyCode::D),
        "e" => Some(KeyCode::E),
        "f" => Some(KeyCode::F),
        "g" => Some(KeyCode::G),
        "h" => Some(KeyCode::H),
        "i" => Some(KeyCode::I),
        "j" => Some(KeyCode::J),
        "k" => Some(KeyCode::K),
        "l" => Some(KeyCode::L),
        "m" => Some(KeyCode::M),
        "n" => Some(KeyCode::N),
        "o" => Some(KeyCode::O),
        "p" => Some(KeyCode::P),
        "q" => Some(KeyCode::Q),
        "r" => Some(KeyCode::R),
        "s" => Some(KeyCode::S),
        "t" => Some(KeyCode::T),
        "u" => Some(KeyCode::U),
        "v" => Some(KeyCode::V),
        "w" => Some(KeyCode::W),
        "x" => Some(KeyCode::X),
        "y" => Some(KeyCode::Y),
        "z" => Some(KeyCode::Z),
        "0" => Some(KeyCode::KEY_0),
        "1" => Some(KeyCode::KEY_1),
        "2" => Some(KeyCode::KEY_2),
        "3" => Some(KeyCode::KEY_3),
        "4" => Some(KeyCode::KEY_4),
        "5" => Some(KeyCode::KEY_5),
        "6" => Some(KeyCode::KEY_6),
        "7" => Some(KeyCode::KEY_7),
        "8" => Some(KeyCode::KEY_8),
        "9" => Some(KeyCode::KEY_9),
        "f1" => Some(KeyCode::F1),
        "f2" => Some(KeyCode::F2),
        "f3" => Some(KeyCode::F3),
        "f4" => Some(KeyCode::F4),
        "f5" => Some(KeyCode::F5),
        "f6" => Some(KeyCode::F6),
        "f7" => Some(KeyCode::F7),
        "f8" => Some(KeyCode::F8),
        "f9" => Some(KeyCode::F9),
        "f10" => Some(KeyCode::F10),
        "f11" => Some(KeyCode::F11),
        "f12" => Some(KeyCode::F12),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct OverlayEntryModuleConfig {
    #[serde(default)]
    id: String,
    #[serde(default = "default_enabled")]
    enabled: bool,
    #[serde(default = "default_mode")]
    mode: String,
    #[serde(default)]
    hotkey: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct OverlayModuleConfig {
    #[serde(default = "default_enabled")]
    enabled: bool,
    #[serde(default = "default_hotkey")]
    hotkey: String,
    #[serde(default)]
    overlays: Vec<OverlayEntryModuleConfig>,
}

const fn default_enabled() -> bool {
    true
}

fn default_hotkey() -> String {
    DEFAULT_OVERLAY_HOTKEY.to_string()
}

fn default_mode() -> String {
    "popup".to_string()
}

/// Parses an `overlay` module `.ctmt` snippet (either wrapped as
/// `overlay: (...)` or as bare fields) into the list of enabled popup
/// [`OverlayHotkeyBinding`]s.
///
/// - Empty input resolves to the legacy default (`"default-popup"` -> `"ctrl+alt+space"`).
/// - `enabled: false` resolves to an empty `Vec`.
/// - Non-empty `overlays:` extracts all enabled `mode == "popup"` entries.
pub fn parse_overlay_config_cotomet(
    raw_cotomet: &str,
) -> Result<Vec<OverlayHotkeyBinding>, String> {
    let trimmed = raw_cotomet.trim();
    if trimmed.is_empty() {
        return Ok(vec![OverlayHotkeyBinding::default()]);
    }

    let value = match parse_module_section_value(OVERLAY_MODULE_NAME, trimmed) {
        Ok(val) => val,
        Err(_) => cotomet::parse_file(trimmed)
            .map(|parsed| parsed.body)
            .map_err(|err| format!("failed to parse overlay config cotomet: {err}"))?,
    };

    let cfg: OverlayModuleConfig = cotomet::from_value(value)
        .map_err(|err| format!("invalid overlay module config: {err}"))?;

    if !cfg.enabled {
        return Ok(Vec::new());
    }

    if !cfg.overlays.is_empty() {
        let mut bindings = Vec::new();
        for entry in cfg.overlays {
            if !entry.enabled || entry.mode.trim() != "popup" {
                continue;
            }
            let id = entry.id.trim();
            if id.is_empty() {
                continue;
            }
            let spec = parse_hotkey_spec(&entry.hotkey)?;
            bindings.push(OverlayHotkeyBinding {
                id: Arc::from(id),
                spec,
            });
        }
        return Ok(bindings);
    }

    let spec = parse_hotkey_spec(&cfg.hotkey)?;
    Ok(vec![OverlayHotkeyBinding {
        id: Arc::from(DEFAULT_POPUP_ID),
        spec,
    }])
}

/// Extracts all effective `overlay` popup hotkey bindings from a daemon
/// [`StatusResponse`].
///
/// Returns an empty `Vec` when the `overlay` module is not currently registered
/// or when `overlay.enabled` is `false`.
#[must_use]
pub fn extract_overlay_hotkeys_from_status(status: &StatusResponse) -> Vec<OverlayHotkeyBinding> {
    let Some(module) = status
        .local_modules
        .iter()
        .find(|m| m.name == OVERLAY_MODULE_NAME)
    else {
        return Vec::new();
    };

    let Some(cfg) = module.config.as_ref() else {
        return vec![OverlayHotkeyBinding::default()];
    };
    if !cfg.present || cfg.merged_ctmt.trim().is_empty() {
        return vec![OverlayHotkeyBinding::default()];
    }

    match parse_overlay_config_cotomet(&cfg.merged_ctmt) {
        Ok(bindings) => bindings,
        Err(err) => {
            eprintln!("omniput-inputd: ignoring invalid overlay module config: {err}");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use omniput_proto::ipc_wire::ipc::{ModuleConfigSection, ModuleStatusInfo};

    use super::*;

    #[test]
    fn parses_supported_hotkey_specs() {
        assert_eq!(
            parse_hotkey_spec("ctrl+alt+space").unwrap(),
            OverlayHotkeySpec {
                mods: MOD_CTRL | MOD_ALT,
                key: KeyCode::SPACE,
            }
        );
        assert_eq!(
            parse_hotkey_spec("Super + Shift + F1").unwrap(),
            OverlayHotkeySpec {
                mods: MOD_META | MOD_SHIFT,
                key: KeyCode::F1,
            }
        );
        assert_eq!(
            parse_hotkey_spec("win+tab").unwrap(),
            OverlayHotkeySpec {
                mods: MOD_META,
                key: KeyCode::TAB,
            }
        );
        assert_eq!(
            parse_hotkey_spec("F12").unwrap(),
            OverlayHotkeySpec {
                mods: 0,
                key: KeyCode::F12,
            }
        );
        assert_eq!(
            parse_hotkey_spec("control+meta+9").unwrap(),
            OverlayHotkeySpec {
                mods: MOD_CTRL | MOD_META,
                key: KeyCode::KEY_9,
            }
        );
    }

    #[test]
    fn rejects_invalid_hotkey_specs() {
        assert!(parse_hotkey_spec("").is_err());
        assert!(parse_hotkey_spec("ctrl+alt").is_err());
        assert!(parse_hotkey_spec("space").is_err());
        assert!(parse_hotkey_spec("ctrl++space").is_err());
        assert!(parse_hotkey_spec("ctrl+a+b").is_err());
        assert!(parse_hotkey_spec("ctrl+f13").is_err());
        assert!(parse_hotkey_spec("ctrl+unknown").is_err());
    }

    #[test]
    fn parses_overlay_cotomet_configs() {
        // Empty config falls back to default (enabled: true, default-popup -> ctrl+alt+space).
        assert_eq!(
            parse_overlay_config_cotomet("").unwrap(),
            vec![OverlayHotkeyBinding::default()]
        );

        // Disabled overlay module returns empty vec.
        assert_eq!(
            parse_overlay_config_cotomet("overlay: (enabled: false, hotkey: \"ctrl+alt+space\")")
                .unwrap(),
            Vec::new()
        );

        // Custom hotkey wrapped in overlay: (...) section.
        assert_eq!(
            parse_overlay_config_cotomet("overlay: (enabled: true, hotkey: \"super+shift+f1\")")
                .unwrap(),
            vec![OverlayHotkeyBinding {
                id: Arc::from(DEFAULT_POPUP_ID),
                spec: OverlayHotkeySpec {
                    mods: MOD_META | MOD_SHIFT,
                    key: KeyCode::F1,
                },
            }]
        );

        // Custom hotkey without explicit `enabled` defaults to enabled = true.
        assert_eq!(
            parse_overlay_config_cotomet("overlay: (hotkey: \"win+tab\")").unwrap(),
            vec![OverlayHotkeyBinding {
                id: Arc::from(DEFAULT_POPUP_ID),
                spec: OverlayHotkeySpec {
                    mods: MOD_META,
                    key: KeyCode::TAB,
                },
            }]
        );

        // Bare fields without outer `overlay:` wrapper also parse cleanly.
        assert_eq!(
            parse_overlay_config_cotomet("enabled: false").unwrap(),
            Vec::new()
        );

        // Multi-overlay config extracts only enabled popup entries and skips pinned/disabled.
        let multi = r#"overlay: (
            enabled: true,
            overlays: (
                (id: "quick", mode: "popup", style: "radial", hotkey: "ctrl+alt+space"),
                (id: "macros", mode: "popup", style: "grid", hotkey: "ctrl+alt+m"),
                (id: "disabled-pop", enabled: false, mode: "popup", hotkey: "ctrl+alt+x"),
                (id: "hud", mode: "pinned", style: "sectioned_grid", anchor: "top-right")
            )
        )"#;
        let parsed = parse_overlay_config_cotomet(multi).unwrap();
        assert_eq!(
            parsed,
            vec![
                OverlayHotkeyBinding {
                    id: Arc::from("quick"),
                    spec: OverlayHotkeySpec::default(),
                },
                OverlayHotkeyBinding {
                    id: Arc::from("macros"),
                    spec: OverlayHotkeySpec {
                        mods: MOD_CTRL | MOD_ALT,
                        key: KeyCode::M,
                    },
                },
            ]
        );
    }

    #[test]
    fn extracts_overlay_hotkeys_from_daemon_status() {
        // Absent overlay module disables hotkeys.
        let empty = StatusResponse::default();
        assert!(extract_overlay_hotkeys_from_status(&empty).is_empty());

        // Registered overlay module without config section uses default hotkey.
        let registered_default = StatusResponse {
            local_modules: vec![ModuleStatusInfo {
                name: "overlay".to_string(),
                protocol_version: 1,
                config_errors: vec![],
                config: None,
            }],
            ..Default::default()
        };
        assert_eq!(
            extract_overlay_hotkeys_from_status(&registered_default),
            vec![OverlayHotkeyBinding::default()]
        );

        // Registered overlay module with custom config section.
        let registered_custom = StatusResponse {
            local_modules: vec![ModuleStatusInfo {
                name: "overlay".to_string(),
                protocol_version: 1,
                config_errors: vec![],
                config: Some(ModuleConfigSection {
                    module_name: "overlay".to_string(),
                    present: true,
                    merged_ctmt: "overlay: (enabled: true, hotkey: \"win+tab\")".to_string(),
                    layers: vec![],
                }),
            }],
            ..Default::default()
        };
        assert_eq!(
            extract_overlay_hotkeys_from_status(&registered_custom),
            vec![OverlayHotkeyBinding {
                id: Arc::from(DEFAULT_POPUP_ID),
                spec: OverlayHotkeySpec {
                    mods: MOD_META,
                    key: KeyCode::TAB,
                },
            }]
        );
    }

    #[test]
    fn detector_fires_for_left_and_right_modifiers_and_suppresses_press_and_release() {
        let mut detector = OverlayHotkeyDetector::new();
        detector.set_bindings(vec![OverlayHotkeyBinding::default()]);

        // LeftCtrl + LeftAlt + Space fires Press and suppresses press + release.
        assert_eq!(
            detector.on_key(KeyCode::LEFT_CTRL, KeyState::Press),
            OverlayHotkeyOutcome::Pass
        );
        assert_eq!(
            detector.on_key(KeyCode::LEFT_ALT, KeyState::Press),
            OverlayHotkeyOutcome::Pass
        );
        assert_eq!(
            detector.on_key(KeyCode::SPACE, KeyState::Press),
            OverlayHotkeyOutcome::FirePressAndSuppress(0)
        );
        // Repeat press while held does not re-fire.
        assert_eq!(
            detector.on_key(KeyCode::SPACE, KeyState::Press),
            OverlayHotkeyOutcome::Pass
        );
        assert_eq!(
            detector.on_key(KeyCode::SPACE, KeyState::Release),
            OverlayHotkeyOutcome::FireReleaseAndSuppress(0)
        );
        assert_eq!(
            detector.on_key(KeyCode::LEFT_ALT, KeyState::Release),
            OverlayHotkeyOutcome::Pass
        );
        assert_eq!(
            detector.on_key(KeyCode::LEFT_CTRL, KeyState::Release),
            OverlayHotkeyOutcome::Pass
        );

        // RightCtrl + RightAlt + Space also fires Press and Release.
        assert_eq!(
            detector.on_key(KeyCode::RIGHT_CTRL, KeyState::Press),
            OverlayHotkeyOutcome::Pass
        );
        assert_eq!(
            detector.on_key(KeyCode::RIGHT_ALT, KeyState::Press),
            OverlayHotkeyOutcome::Pass
        );
        assert_eq!(
            detector.on_key(KeyCode::SPACE, KeyState::Press),
            OverlayHotkeyOutcome::FirePressAndSuppress(0)
        );
        assert_eq!(
            detector.on_key(KeyCode::SPACE, KeyState::Release),
            OverlayHotkeyOutcome::FireReleaseAndSuppress(0)
        );
    }

    #[test]
    fn detector_emits_release_immediately_when_modifier_released_first_without_duplicate() {
        let mut detector = OverlayHotkeyDetector::new();
        detector.set_bindings(vec![OverlayHotkeyBinding::default()]);

        assert_eq!(
            detector.on_key(KeyCode::LEFT_CTRL, KeyState::Press),
            OverlayHotkeyOutcome::Pass
        );
        assert_eq!(
            detector.on_key(KeyCode::LEFT_ALT, KeyState::Press),
            OverlayHotkeyOutcome::Pass
        );
        assert_eq!(
            detector.on_key(KeyCode::SPACE, KeyState::Press),
            OverlayHotkeyOutcome::FirePressAndSuppress(0)
        );

        // Releasing a required modifier before Space emits Release immediately
        // while passing the modifier release through so it does not stick.
        assert_eq!(
            detector.on_key(KeyCode::LEFT_ALT, KeyState::Release),
            OverlayHotkeyOutcome::FireReleaseAndPass(0)
        );
        // Releasing the other modifier does not emit a second Release.
        assert_eq!(
            detector.on_key(KeyCode::LEFT_CTRL, KeyState::Release),
            OverlayHotkeyOutcome::Pass
        );
        // Subsequent physical Space release is still suppressed without
        // emitting a duplicate Release.
        assert_eq!(
            detector.on_key(KeyCode::SPACE, KeyState::Release),
            OverlayHotkeyOutcome::SuppressRelease
        );
    }

    #[test]
    fn detector_distinguishes_multiple_distinct_hotkeys() {
        let mut detector = OverlayHotkeyDetector::new();
        detector.set_bindings(vec![
            OverlayHotkeyBinding {
                id: Arc::from("quick"),
                spec: OverlayHotkeySpec::default(),
            },
            OverlayHotkeyBinding {
                id: Arc::from("macros"),
                spec: OverlayHotkeySpec {
                    mods: MOD_CTRL | MOD_ALT,
                    key: KeyCode::M,
                },
            },
        ]);

        assert_eq!(
            detector.on_key(KeyCode::LEFT_CTRL, KeyState::Press),
            OverlayHotkeyOutcome::Pass
        );
        assert_eq!(
            detector.on_key(KeyCode::LEFT_ALT, KeyState::Press),
            OverlayHotkeyOutcome::Pass
        );
        assert_eq!(
            detector.on_key(KeyCode::M, KeyState::Press),
            OverlayHotkeyOutcome::FirePressAndSuppress(1)
        );
        assert_eq!(detector.binding_id(1).map(|s| s.as_ref()), Some("macros"));
        assert_eq!(
            detector.on_key(KeyCode::M, KeyState::Release),
            OverlayHotkeyOutcome::FireReleaseAndSuppress(1)
        );

        assert_eq!(
            detector.on_key(KeyCode::SPACE, KeyState::Press),
            OverlayHotkeyOutcome::FirePressAndSuppress(0)
        );
        assert_eq!(detector.binding_id(0).map(|s| s.as_ref()), Some("quick"));
        assert_eq!(
            detector.on_key(KeyCode::SPACE, KeyState::Release),
            OverlayHotkeyOutcome::FireReleaseAndSuppress(0)
        );
    }

    #[test]
    fn detector_tracks_left_and_right_modifiers_independently_and_respects_disabled() {
        let mut detector = OverlayHotkeyDetector::new();
        detector.set_bindings(vec![OverlayHotkeyBinding::default()]);

        // Hold both LeftCtrl and RightCtrl, release LeftCtrl: Ctrl must remain active.
        assert_eq!(
            detector.on_key(KeyCode::LEFT_CTRL, KeyState::Press),
            OverlayHotkeyOutcome::Pass
        );
        assert_eq!(
            detector.on_key(KeyCode::RIGHT_CTRL, KeyState::Press),
            OverlayHotkeyOutcome::Pass
        );
        assert_eq!(
            detector.on_key(KeyCode::LEFT_CTRL, KeyState::Release),
            OverlayHotkeyOutcome::Pass
        );
        assert_eq!(
            detector.on_key(KeyCode::LEFT_ALT, KeyState::Press),
            OverlayHotkeyOutcome::Pass
        );
        assert_eq!(
            detector.on_key(KeyCode::SPACE, KeyState::Press),
            OverlayHotkeyOutcome::FirePressAndSuppress(0)
        );
        assert_eq!(
            detector.on_key(KeyCode::SPACE, KeyState::Release),
            OverlayHotkeyOutcome::FireReleaseAndSuppress(0)
        );

        // Extra unexpected modifier (Shift) does not match ctrl+alt+space.
        assert_eq!(
            detector.on_key(KeyCode::LEFT_SHIFT, KeyState::Press),
            OverlayHotkeyOutcome::Pass
        );
        assert_eq!(
            detector.on_key(KeyCode::SPACE, KeyState::Press),
            OverlayHotkeyOutcome::Pass
        );
        assert_eq!(
            detector.on_key(KeyCode::SPACE, KeyState::Release),
            OverlayHotkeyOutcome::Pass
        );
        assert_eq!(
            detector.on_key(KeyCode::LEFT_SHIFT, KeyState::Release),
            OverlayHotkeyOutcome::Pass
        );

        // Disabling clears state and never fires.
        detector.set_bindings(Vec::new());
        assert!(detector.bindings().is_empty());
        assert_eq!(
            detector.on_key(KeyCode::LEFT_CTRL, KeyState::Press),
            OverlayHotkeyOutcome::Pass
        );
        assert_eq!(
            detector.on_key(KeyCode::LEFT_ALT, KeyState::Press),
            OverlayHotkeyOutcome::Pass
        );
        assert_eq!(
            detector.on_key(KeyCode::SPACE, KeyState::Press),
            OverlayHotkeyOutcome::Pass
        );
    }
}
