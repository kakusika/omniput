//! Declarative `tablet:` configuration parsing and validation.

use std::collections::BTreeMap;

use omniput_module_sdk::{ModuleConfigSection, ModuleValidationError};
use omniput_proto::KeyCode;
use serde::{Deserialize, Serialize};

pub const TABLET_MODULE_NAME: &str = "tablet";
/// Version of the messages in [`crate::wire`]. PCs exchange pens only when it
/// is the same on both.
pub const TABLET_PROTOCOL_VERSION: u32 = 2;
pub const DEFAULT_RING_STEP: i32 = 15;

const fn default_true() -> bool {
    true
}

const fn default_ring_step() -> i32 {
    DEFAULT_RING_STEP
}

fn default_match_pattern() -> String {
    "*".to_string()
}

/// Output pointer mode for a tablet pen device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PointerMode {
    /// Native tablet output (`BTN_TOOL_PEN`, pressure, tilt, `BTN_TOUCH`).
    #[default]
    Tablet,
    /// Absolute mouse emulation (`ABS_X`/`ABS_Y`, `BTN_TOUCH` -> `BTN_LEFT`).
    Mouse,
}

/// A display, optionally qualified with the PC it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayRef {
    /// `None` for this PC.
    pub pc: Option<String>,
    pub name: String,
}

/// What the tablet surface covers.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum MapTarget {
    /// Every display of this PC.
    #[default]
    All,
    /// The display that has keyboard focus.
    Focused,
    Display(DisplayRef),
}

impl MapTarget {
    /// Parses `all`, `focused`, `<display>` or `<pc>/<display>`.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let spec = spec.trim();
        match spec {
            "" => Err("display target cannot be empty".to_string()),
            "all" => Ok(Self::All),
            "focused" => Ok(Self::Focused),
            _ => {
                let (pc, name) = match spec.split_once('/') {
                    Some((pc, name)) => (Some(pc.trim()), name.trim()),
                    None => (None, spec),
                };
                if name.is_empty() || pc == Some("") {
                    return Err(format!(
                        "invalid display target '{spec}' (expected '<display>' or '<pc>/<display>')"
                    ));
                }
                Ok(Self::Display(DisplayRef {
                    pc: pc.map(str::to_string),
                    name: name.to_string(),
                }))
            }
        }
    }
}

/// How the tablet surface is fitted to its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fit {
    /// Keep the proportions of the drawing: use the largest centered part of
    /// the surface that has the shape of the target.
    #[default]
    Contain,
    /// Use the whole surface, distorting the drawing if the shapes differ.
    Stretch,
}

/// Raw `mapping: (...)` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MappingConfig {
    pub target: String,
    pub fit: Fit,
}

impl Default for MappingConfig {
    fn default() -> Self {
        Self {
            target: "all".to_string(),
            fit: Fit::default(),
        }
    }
}

/// Overlay trigger mode for tablet buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayTriggerMode {
    /// Press-and-hold opens in `Pending` (move to `Hold`, quick tap to `Toggle`).
    #[default]
    Hybrid,
    /// Press immediately toggles the overlay open/closed.
    Toggle,
}

/// Raw action entry in `tablet:` config.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ActionEntryConfig {
    pub keys: Option<String>,
    pub overlay: Option<String>,
    pub action: Option<String>,
    pub mode: OverlayTriggerMode,
}

/// Touch ring / dial configuration for a tablet device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RingConfig {
    pub cw: Option<ActionEntryConfig>,
    pub ccw: Option<ActionEntryConfig>,
    #[serde(default = "default_ring_step")]
    pub step: i32,
}

impl Default for RingConfig {
    fn default() -> Self {
        Self {
            cw: None,
            ccw: None,
            step: DEFAULT_RING_STEP,
        }
    }
}

/// Per-device tablet mapping rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TabletDeviceConfig {
    #[serde(rename = "match", default = "default_match_pattern")]
    pub match_pattern: String,
    pub pointer_mode: PointerMode,
    pub mapping: MappingConfig,
    pub stylus_buttons: BTreeMap<String, ActionEntryConfig>,
    pub pad_buttons: BTreeMap<String, ActionEntryConfig>,
    pub ring: Option<RingConfig>,
}

impl Default for TabletDeviceConfig {
    fn default() -> Self {
        Self {
            match_pattern: default_match_pattern(),
            pointer_mode: PointerMode::Tablet,
            mapping: MappingConfig::default(),
            stylus_buttons: BTreeMap::new(),
            pad_buttons: BTreeMap::new(),
            ring: None,
        }
    }
}

/// Top-level `tablet: (...)` configuration section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TabletConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub devices: Vec<TabletDeviceConfig>,
}

impl Default for TabletConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            devices: Vec::new(),
        }
    }
}

/// Changes what the tablet surface covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisplayCommand {
    Next,
    Previous,
    /// Switches between the whole desktop and the display used before it.
    ToggleAll,
    Set(MapTarget),
}

/// Command understood by the running module, whichever way it arrives: a
/// button, the ring, the control socket or `omniput-tablet --action`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabletCommand {
    TogglePointerMode,
    Display(DisplayCommand),
}

impl TabletCommand {
    pub fn parse(spec: &str) -> Result<Self, String> {
        let spec = spec.trim();
        Ok(match spec {
            "toggle_pointer_mode" => Self::TogglePointerMode,
            "next_display" => Self::Display(DisplayCommand::Next),
            "prev_display" => Self::Display(DisplayCommand::Previous),
            "toggle_all_displays" => Self::Display(DisplayCommand::ToggleAll),
            _ => match spec.strip_prefix("display:") {
                Some(target) => Self::Display(DisplayCommand::Set(MapTarget::parse(target)?)),
                None => return Err(format!("unknown tablet action '{spec}'")),
            },
        })
    }
}

/// Validated action bound to a tablet button or ring step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabletAction {
    Keys(Vec<KeyCode>),
    Overlay {
        id: String,
        mode: OverlayTriggerMode,
    },
    Command(TabletCommand),
}

/// Validated ring configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRing {
    pub cw: Option<TabletAction>,
    pub ccw: Option<TabletAction>,
    pub step: i32,
}

/// Validated per-device rules with resolved Linux evdev button codes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDeviceRules {
    pub match_pattern: String,
    pub pointer_mode: PointerMode,
    pub target: MapTarget,
    pub fit: Fit,
    pub stylus_buttons: BTreeMap<u16, TabletAction>,
    pub pad_buttons: BTreeMap<u16, TabletAction>,
    pub ring: Option<ResolvedRing>,
}

/// Validated runtime configuration for `omniput-tablet`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ResolvedTabletConfig {
    pub enabled: bool,
    pub devices: Vec<ResolvedDeviceRules>,
}

/// Parses a Linux evdev button name (e.g. `BTN_STYLUS`, `BTN_0`) or numeric code.
pub fn parse_button_code(name: &str) -> Option<u16> {
    let trimmed = name.trim();
    match trimmed {
        "BTN_0" => Some(0x100),
        "BTN_1" => Some(0x101),
        "BTN_2" => Some(0x102),
        "BTN_3" => Some(0x103),
        "BTN_4" => Some(0x104),
        "BTN_5" => Some(0x105),
        "BTN_6" => Some(0x106),
        "BTN_7" => Some(0x107),
        "BTN_8" => Some(0x108),
        "BTN_9" => Some(0x109),
        "BTN_LEFT" => Some(0x110),
        "BTN_RIGHT" => Some(0x111),
        "BTN_MIDDLE" => Some(0x112),
        "BTN_SIDE" => Some(0x113),
        "BTN_EXTRA" => Some(0x114),
        "BTN_FORWARD" => Some(0x115),
        "BTN_BACK" => Some(0x116),
        "BTN_TASK" => Some(0x117),
        "BTN_SOUTH" | "BTN_A" => Some(0x130),
        "BTN_EAST" | "BTN_B" => Some(0x131),
        "BTN_C" => Some(0x132),
        "BTN_NORTH" | "BTN_X" => Some(0x133),
        "BTN_WEST" | "BTN_Y" => Some(0x134),
        "BTN_Z" => Some(0x135),
        "BTN_STYLUS3" => Some(0x149),
        "BTN_STYLUS" => Some(0x14b),
        "BTN_STYLUS2" => Some(0x14c),
        _ => {
            if let Some(hex) = trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
            {
                u16::from_str_radix(hex, 16).ok()
            } else {
                trimmed.parse::<u16>().ok()
            }
        }
    }
}

/// Parses a `+`-separated key chord string (e.g. `"LeftCtrl+Z"`).
pub fn parse_key_chord(spec: &str) -> Result<Vec<KeyCode>, String> {
    let mut keys = Vec::new();
    for raw in spec.split('+') {
        let name = raw.trim();
        if name.is_empty() {
            return Err(format!("empty key name in chord '{spec}'"));
        }
        let code =
            KeyCode::from_name(name).ok_or_else(|| format!("unknown key '{name}' in '{spec}'"))?;
        keys.push(code);
    }
    if keys.is_empty() {
        return Err("key chord cannot be empty".to_string());
    }
    Ok(keys)
}

/// Simple `*` and `?` glob matcher for tablet device names.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub fn glob_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let (mut star_pi, mut star_ti) = (None, 0);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn validate_action(
    entry: &ActionEntryConfig,
    file: &str,
    path: &str,
) -> Result<TabletAction, ModuleValidationError> {
    let count = usize::from(entry.keys.is_some())
        + usize::from(entry.overlay.is_some())
        + usize::from(entry.action.is_some());
    if count != 1 {
        return Err(ModuleValidationError::new(
            file,
            path,
            "action must set exactly one of 'keys', 'overlay', or 'action'",
        ));
    }
    if let Some(keys_str) = &entry.keys {
        let keys =
            parse_key_chord(keys_str).map_err(|msg| ModuleValidationError::new(file, path, msg))?;
        return Ok(TabletAction::Keys(keys));
    }
    if let Some(overlay_id) = &entry.overlay {
        let id = overlay_id.trim();
        if id.is_empty() {
            return Err(ModuleValidationError::new(
                file,
                path,
                "overlay id cannot be empty",
            ));
        }
        return Ok(TabletAction::Overlay {
            id: id.to_string(),
            mode: entry.mode,
        });
    }
    let action = entry.action.as_deref().unwrap_or_default();
    TabletCommand::parse(action)
        .map(TabletAction::Command)
        .map_err(|msg| ModuleValidationError::new(file, path, msg))
}

/// Validates a parsed [`TabletConfig`] into [`ResolvedTabletConfig`].
pub fn validate_tablet_config(
    cfg: &TabletConfig,
    file: &str,
) -> Result<ResolvedTabletConfig, Vec<ModuleValidationError>> {
    let mut errors = Vec::new();
    let mut devices = Vec::with_capacity(cfg.devices.len());

    for (idx, dev) in cfg.devices.iter().enumerate() {
        let base = format!("devices[{idx}]");
        if dev.match_pattern.trim().is_empty() {
            errors.push(ModuleValidationError::new(
                file,
                format!("{base}.match"),
                "device match pattern cannot be empty",
            ));
        }

        let target = MapTarget::parse(&dev.mapping.target).unwrap_or_else(|msg| {
            errors.push(ModuleValidationError::new(
                file,
                format!("{base}.mapping.target"),
                msg,
            ));
            MapTarget::default()
        });

        let mut stylus_buttons = BTreeMap::new();
        for (btn_name, action_cfg) in &dev.stylus_buttons {
            let path = format!("{base}.stylus_buttons.{btn_name}");
            let Some(code) = parse_button_code(btn_name) else {
                errors.push(ModuleValidationError::new(
                    file,
                    path,
                    format!("unknown evdev button '{btn_name}'"),
                ));
                continue;
            };
            match validate_action(action_cfg, file, &path) {
                Ok(act) => {
                    stylus_buttons.insert(code, act);
                }
                Err(err) => errors.push(err),
            }
        }

        let mut pad_buttons = BTreeMap::new();
        for (btn_name, action_cfg) in &dev.pad_buttons {
            let path = format!("{base}.pad_buttons.{btn_name}");
            let Some(code) = parse_button_code(btn_name) else {
                errors.push(ModuleValidationError::new(
                    file,
                    path,
                    format!("unknown evdev button '{btn_name}'"),
                ));
                continue;
            };
            match validate_action(action_cfg, file, &path) {
                Ok(act) => {
                    pad_buttons.insert(code, act);
                }
                Err(err) => errors.push(err),
            }
        }

        let ring = if let Some(ring_cfg) = &dev.ring {
            if ring_cfg.step < 1 {
                errors.push(ModuleValidationError::new(
                    file,
                    format!("{base}.ring.step"),
                    "ring step must be >= 1",
                ));
            }
            let cw = match &ring_cfg.cw {
                Some(a) => match validate_action(a, file, &format!("{base}.ring.cw")) {
                    Ok(act) => Some(act),
                    Err(err) => {
                        errors.push(err);
                        None
                    }
                },
                None => None,
            };
            let ccw = match &ring_cfg.ccw {
                Some(a) => match validate_action(a, file, &format!("{base}.ring.ccw")) {
                    Ok(act) => Some(act),
                    Err(err) => {
                        errors.push(err);
                        None
                    }
                },
                None => None,
            };
            Some(ResolvedRing {
                cw,
                ccw,
                step: ring_cfg.step.max(1),
            })
        } else {
            None
        };

        devices.push(ResolvedDeviceRules {
            match_pattern: dev.match_pattern.trim().to_string(),
            pointer_mode: dev.pointer_mode,
            target,
            fit: dev.mapping.fit,
            stylus_buttons,
            pad_buttons,
            ring,
        });
    }

    if errors.is_empty() {
        Ok(ResolvedTabletConfig {
            enabled: cfg.enabled,
            devices,
        })
    } else {
        Err(errors)
    }
}

/// Parses and validates the `tablet:` section delivered by `omniput-module-sdk`.
pub fn parse_and_validate_config(
    sec: &ModuleConfigSection,
) -> Result<ResolvedTabletConfig, Vec<ModuleValidationError>> {
    if !sec.present {
        return Ok(ResolvedTabletConfig {
            enabled: true,
            devices: Vec::new(),
        });
    }
    let file = sec.primary_source_file().unwrap_or("").to_string();
    let parsed: TabletConfig = match sec.deserialize() {
        Ok(Some(v)) => v,
        Ok(None) => {
            return Ok(ResolvedTabletConfig {
                enabled: true,
                devices: Vec::new(),
            });
        }
        Err(err) => {
            return Err(vec![ModuleValidationError::new(file, "", err.to_string())]);
        }
    };
    validate_tablet_config(&parsed, &file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_matches_device_names() {
        assert!(glob_matches("Wacom*", "Wacom Intuos Pro M Pen"));
        assert!(glob_matches("Wacom*Pad", "Wacom Intuos Pro M Pad"));
        assert!(!glob_matches("Wacom*Pad", "Wacom Intuos Pro M Pen"));
        assert!(glob_matches("*", "Anything"));
        assert!(glob_matches("XP-Pen ?", "XP-Pen 1"));
    }

    #[test]
    fn parse_buttons_and_chords() {
        assert_eq!(parse_button_code("BTN_STYLUS"), Some(0x14b));
        assert_eq!(parse_button_code("BTN_STYLUS2"), Some(0x14c));
        assert_eq!(parse_button_code("BTN_0"), Some(0x100));
        assert_eq!(parse_button_code("0x10a"), Some(0x10a));
        assert_eq!(parse_button_code("UNKNOWN"), None);

        let chord = parse_key_chord("LeftCtrl+Z").unwrap();
        assert_eq!(chord, vec![KeyCode::LEFT_CTRL, KeyCode::Z]);
        assert!(parse_key_chord("LeftCtrl+BogusKey").is_err());
    }

    #[test]
    fn validate_valid_and_invalid_configs() {
        let valid = TabletConfig {
            enabled: true,
            devices: vec![TabletDeviceConfig {
                match_pattern: "Wacom*".into(),
                pointer_mode: PointerMode::Mouse,
                mapping: MappingConfig {
                    target: "win/DP-1".into(),
                    fit: Fit::Stretch,
                },
                stylus_buttons: BTreeMap::from([(
                    "BTN_STYLUS".into(),
                    ActionEntryConfig {
                        keys: None,
                        overlay: Some("main".into()),
                        action: None,
                        mode: OverlayTriggerMode::Hybrid,
                    },
                )]),
                pad_buttons: BTreeMap::from([(
                    "BTN_0".into(),
                    ActionEntryConfig {
                        keys: Some("LeftCtrl+Z".into()),
                        overlay: None,
                        action: None,
                        mode: OverlayTriggerMode::Hybrid,
                    },
                )]),
                ring: Some(RingConfig {
                    cw: Some(ActionEntryConfig {
                        keys: Some("RightBrace".into()),
                        overlay: None,
                        action: None,
                        mode: OverlayTriggerMode::Hybrid,
                    }),
                    ccw: Some(ActionEntryConfig {
                        keys: Some("LeftBrace".into()),
                        overlay: None,
                        action: None,
                        mode: OverlayTriggerMode::Hybrid,
                    }),
                    step: 15,
                }),
            }],
        };

        let resolved = validate_tablet_config(&valid, "config.ctmt").unwrap();
        assert!(resolved.enabled);
        assert_eq!(resolved.devices.len(), 1);
        assert_eq!(resolved.devices[0].pointer_mode, PointerMode::Mouse);
        assert_eq!(
            resolved.devices[0].target,
            MapTarget::Display(DisplayRef {
                pc: Some("win".into()),
                name: "DP-1".into(),
            })
        );
        assert_eq!(resolved.devices[0].fit, Fit::Stretch);
        assert_eq!(
            resolved.devices[0].stylus_buttons.get(&0x14b),
            Some(&TabletAction::Overlay {
                id: "main".into(),
                mode: OverlayTriggerMode::Hybrid,
            })
        );

        let invalid = TabletConfig {
            enabled: true,
            devices: vec![TabletDeviceConfig {
                match_pattern: "".into(),
                pointer_mode: PointerMode::Tablet,
                mapping: MappingConfig {
                    target: "win/".into(),
                    fit: Fit::Contain,
                },
                stylus_buttons: BTreeMap::from([(
                    "BAD_BTN".into(),
                    ActionEntryConfig {
                        keys: Some("Z".into()),
                        overlay: Some("main".into()),
                        action: None,
                        mode: OverlayTriggerMode::Hybrid,
                    },
                )]),
                pad_buttons: BTreeMap::new(),
                ring: Some(RingConfig {
                    cw: None,
                    ccw: None,
                    step: 0,
                }),
            }],
        };
        let errs = validate_tablet_config(&invalid, "config.ctmt").unwrap_err();
        assert_eq!(errs.len(), 4);
    }

    #[test]
    fn commands_parse_from_their_written_form() {
        assert_eq!(
            TabletCommand::parse(" next_display "),
            Ok(TabletCommand::Display(DisplayCommand::Next))
        );
        assert_eq!(
            TabletCommand::parse("display:focused"),
            Ok(TabletCommand::Display(DisplayCommand::Set(
                MapTarget::Focused
            )))
        );
        assert!(TabletCommand::parse("display:").is_err());
        assert!(TabletCommand::parse("").is_err());
        assert!(TabletCommand::parse("displays").is_err());
    }
}
