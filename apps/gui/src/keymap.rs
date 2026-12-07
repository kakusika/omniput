//! Data-driven keyboard geometry, QMK preset loading, and remap rule helpers.
//!
//! All built-in and user-supplied keyboard layouts are loaded from standard QMK
//! `info.json` (and optional `keymap.json`) files via [`origiri_keyboard`], so
//! the Slint UI renders any physical layout with a single unified canvas.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use omniput_proto::KeyCode;
use omniput_proto::ipc_wire::ipc::{
    RemapAction, RemapActionLayerHold, RemapActionLayerToggle, RemapActionRemap,
    RemapActionTapHold, RemapCondition, RemapRule, remap_action, remap_action_tap_hold,
    remap_condition,
};
use origiri_keyboard::{KeyboardLayout, QmkKeymapJson, parse_info_json, parse_keymap_json};

/// Single physical keycap positioned in key-unit (`u`) coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct PhysicalKeyDef {
    /// Canonical `omniput_proto::KeyCode` name (e.g. `"CapsLock"`, `"A"`),
    /// or `None` if the key has no resolved base keycode yet.
    pub code: Option<String>,
    /// Primary legend shown on the keycap.
    pub label: String,
    /// Left edge in key units (`u`).
    pub x: f32,
    /// Top edge in key units (`u`).
    pub y: f32,
    /// Width in key units (`u`).
    pub w: f32,
    /// Height in key units (`u`).
    pub h: f32,
    /// Clockwise rotation angle in degrees (`0.0` when unrotated).
    pub r: f32,
}

/// Runtime keyboard geometry preset loaded from a QMK `info.json` layout.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyboardPreset {
    pub id: String,
    pub name: String,
    pub width_u: f32,
    pub height_u: f32,
    pub keys: Vec<PhysicalKeyDef>,
}

/// Entry in the target-key picker catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetKeyDef {
    pub code: &'static str,
    pub label: &'static str,
}

/// Scope for single-key remap editing in the GUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemapScope {
    /// Applies locally with no conditions (`when: []`).
    Local,
    /// Applies when controlling a specific peer PC (`when: [ToPc(name)]`).
    Peer(String),
}

impl RemapScope {
    pub fn from_id(id: &str) -> Self {
        match id.strip_prefix("pc:") {
            Some(name) if !name.is_empty() => Self::Peer(name.to_string()),
            _ => Self::Local,
        }
    }

    pub fn to_id(&self) -> String {
        match self {
            Self::Local => "local".to_string(),
            Self::Peer(name) => format!("pc:{name}"),
        }
    }

    /// Returns `Some(layer)` when `when` belongs exclusively to this scope
    /// (with no extra `app`/`device`/`not` conditions), where `layer` is `None`
    /// for the Base layer or `Some(layer_name)` for a named layer.
    fn extract_scope_layer<'a>(&self, when: &'a [RemapCondition]) -> Option<Option<&'a str>> {
        match self {
            Self::Local => match when {
                [] => Some(None),
                [cond] => match cond.kind.as_ref() {
                    Some(remap_condition::Kind::Layer(layer)) if !layer.is_empty() => {
                        Some(Some(layer.as_str()))
                    }
                    _ => None,
                },
                _ => None,
            },
            Self::Peer(name) => match when {
                [cond] => match cond.kind.as_ref() {
                    Some(remap_condition::Kind::ToPc(pc)) if pc == name => Some(None),
                    _ => None,
                },
                [c0, c1] => match (c0.kind.as_ref(), c1.kind.as_ref()) {
                    (
                        Some(remap_condition::Kind::ToPc(pc)),
                        Some(remap_condition::Kind::Layer(layer)),
                    )
                    | (
                        Some(remap_condition::Kind::Layer(layer)),
                        Some(remap_condition::Kind::ToPc(pc)),
                    ) if pc == name && !layer.is_empty() => Some(Some(layer.as_str())),
                    _ => None,
                },
                _ => None,
            },
        }
    }

    fn matches_conditions_for_layer(&self, when: &[RemapCondition], layer: Option<&str>) -> bool {
        self.extract_scope_layer(when) == Some(layer)
    }

    fn to_conditions_for_layer(&self, layer: Option<&str>) -> Vec<RemapCondition> {
        let mut conds = Vec::with_capacity(2);
        if let Self::Peer(name) = self {
            conds.push(RemapCondition {
                kind: Some(remap_condition::Kind::ToPc(name.clone())),
            });
        }
        if let Some(layer_name) = layer {
            conds.push(RemapCondition {
                kind: Some(remap_condition::Kind::Layer(layer_name.to_string())),
            });
        }
        conds
    }
}

pub const DEFAULT_PRESET_ID: &str = "corne_6col";

/// File name for persisted user-learned base-key overrides inside `keyboards/`.
pub const BASE_KEYS_FILENAME: &str = "base-keys.json";

/// Persisted base-key overrides: `preset_id -> (slot_index -> canonical KeyCode name)`.
pub type BaseKeyOverrides = BTreeMap<String, BTreeMap<usize, String>>;

/// Maps a standard QMK `KC_*` keycode name (case-insensitive) to a canonical
/// `omniput_proto::KeyCode` name.
pub fn qmk_keycode_to_omniput(kc: &str) -> Option<&'static str> {
    let trimmed = kc.trim();
    if trimmed.is_empty() {
        return None;
    }
    let upper = trimmed.to_ascii_uppercase();
    let mapped = match upper.as_str() {
        // Letters
        "KC_A" => "A",
        "KC_B" => "B",
        "KC_C" => "C",
        "KC_D" => "D",
        "KC_E" => "E",
        "KC_F" => "F",
        "KC_G" => "G",
        "KC_H" => "H",
        "KC_I" => "I",
        "KC_J" => "J",
        "KC_K" => "K",
        "KC_L" => "L",
        "KC_M" => "M",
        "KC_N" => "N",
        "KC_O" => "O",
        "KC_P" => "P",
        "KC_Q" => "Q",
        "KC_R" => "R",
        "KC_S" => "S",
        "KC_T" => "T",
        "KC_U" => "U",
        "KC_V" => "V",
        "KC_W" => "W",
        "KC_X" => "X",
        "KC_Y" => "Y",
        "KC_Z" => "Z",
        // Number row
        "KC_1" => "Key1",
        "KC_2" => "Key2",
        "KC_3" => "Key3",
        "KC_4" => "Key4",
        "KC_5" => "Key5",
        "KC_6" => "Key6",
        "KC_7" => "Key7",
        "KC_8" => "Key8",
        "KC_9" => "Key9",
        "KC_0" => "Key0",
        // Function keys
        "KC_F1" => "F1",
        "KC_F2" => "F2",
        "KC_F3" => "F3",
        "KC_F4" => "F4",
        "KC_F5" => "F5",
        "KC_F6" => "F6",
        "KC_F7" => "F7",
        "KC_F8" => "F8",
        "KC_F9" => "F9",
        "KC_F10" => "F10",
        "KC_F11" => "F11",
        "KC_F12" => "F12",
        "KC_F13" => "F13",
        "KC_F14" => "F14",
        "KC_F15" => "F15",
        "KC_F16" => "F16",
        "KC_F17" => "F17",
        "KC_F18" => "F18",
        "KC_F19" => "F19",
        "KC_F20" => "F20",
        "KC_F21" => "F21",
        "KC_F22" => "F22",
        "KC_F23" => "F23",
        "KC_F24" => "F24",
        // Control & editing
        "KC_ESC" | "KC_ESCAPE" => "Esc",
        "KC_TAB" => "Tab",
        "KC_BSPC" | "KC_BACKSPACE" => "Backspace",
        "KC_ENT" | "KC_ENTER" => "Enter",
        "KC_SPC" | "KC_SPACE" => "Space",
        "KC_CAPS" | "KC_CAPS_LOCK" | "KC_CAPSLOCK" => "CapsLock",
        "KC_DEL" | "KC_DELETE" => "Delete",
        "KC_INS" | "KC_INSERT" => "Insert",
        "KC_HOME" => "Home",
        "KC_END" => "End",
        "KC_PGUP" | "KC_PAGE_UP" => "PageUp",
        "KC_PGDN" | "KC_PAGE_DOWN" => "PageDown",
        "KC_PSCR" | "KC_PRINT_SCREEN" => "Print",
        "KC_SCRL" | "KC_SCROLL_LOCK" | "KC_SLCK" => "ScrollLock",
        "KC_PAUS" | "KC_PAUSE" | "KC_BRK" => "Pause",
        "KC_APP" | "KC_APPLICATION" | "KC_MENU" => "Menu",
        "KC_NUM" | "KC_NUM_LOCK" | "KC_NLCK" => "NumLock",
        // Modifiers
        "KC_LCTL" | "KC_LEFT_CTRL" | "KC_LCTRL" => "LeftCtrl",
        "KC_RCTL" | "KC_RIGHT_CTRL" | "KC_RCTRL" => "RightCtrl",
        "KC_LSFT" | "KC_LEFT_SHIFT" | "KC_LSHIFT" => "LeftShift",
        "KC_RSFT" | "KC_RIGHT_SHIFT" | "KC_RSHIFT" => "RightShift",
        "KC_LALT" | "KC_LEFT_ALT" | "KC_LOPT" => "LeftAlt",
        "KC_RALT" | "KC_RIGHT_ALT" | "KC_ROPT" | "KC_ALGR" => "RightAlt",
        "KC_LGUI" | "KC_LEFT_GUI" | "KC_LCMD" | "KC_LWIN" => "LeftMeta",
        "KC_RGUI" | "KC_RIGHT_GUI" | "KC_RCMD" | "KC_RWIN" => "RightMeta",
        // Navigation arrows
        "KC_LEFT" => "Left",
        "KC_RGHT" | "KC_RIGHT" => "Right",
        "KC_UP" => "Up",
        "KC_DOWN" => "Down",
        // Punctuation & symbols
        "KC_MINS" | "KC_MINUS" => "Minus",
        "KC_EQL" | "KC_EQUAL" => "Equal",
        "KC_LBRC" | "KC_LEFT_BRACKET" => "LeftBrace",
        "KC_RBRC" | "KC_RIGHT_BRACKET" => "RightBrace",
        "KC_BSLS" | "KC_BACKSLASH" | "KC_NUHS" | "KC_NONUS_HASH" => "Backslash",
        "KC_NUBS" | "KC_NONUS_BACKSLASH" => "Iso102nd",
        "KC_SCLN" | "KC_SEMICOLON" => "Semicolon",
        "KC_QUOT" | "KC_QUOTE" => "Apostrophe",
        "KC_GRV" | "KC_GRAVE" => "Grave",
        "KC_COMM" | "KC_COMMA" => "Comma",
        "KC_DOT" => "Dot",
        "KC_SLSH" | "KC_SLASH" => "Slash",
        // International / JIS / IME
        "KC_INT1" | "KC_INTERNATIONAL_1" | "KC_RO" => "Ro",
        "KC_INT2" | "KC_INTERNATIONAL_2" | "KC_KANA" => "KatakanaHiragana",
        "KC_INT3" | "KC_INTERNATIONAL_3" | "KC_JYEN" => "Yen",
        "KC_INT4" | "KC_INTERNATIONAL_4" | "KC_HENK" => "Henkan",
        "KC_INT5" | "KC_INTERNATIONAL_5" | "KC_MHEN" => "Muhenkan",
        "KC_LNG1" | "KC_LANGUAGE_1" | "KC_HAEN" => "Hangeul",
        "KC_LNG2" | "KC_LANGUAGE_2" | "KC_HANJ" => "Hanja",
        // Numpad
        "KC_P0" | "KC_KP_0" => "Kp0",
        "KC_P1" | "KC_KP_1" => "Kp1",
        "KC_P2" | "KC_KP_2" => "Kp2",
        "KC_P3" | "KC_KP_3" => "Kp3",
        "KC_P4" | "KC_KP_4" => "Kp4",
        "KC_P5" | "KC_KP_5" => "Kp5",
        "KC_P6" | "KC_KP_6" => "Kp6",
        "KC_P7" | "KC_KP_7" => "Kp7",
        "KC_P8" | "KC_KP_8" => "Kp8",
        "KC_P9" | "KC_KP_9" => "Kp9",
        "KC_PSLS" | "KC_KP_SLASH" => "KpSlash",
        "KC_PAST" | "KC_KP_ASTERISK" => "KpAsterisk",
        "KC_PMNS" | "KC_KP_MINUS" => "KpMinus",
        "KC_PPLS" | "KC_KP_PLUS" => "KpPlus",
        "KC_PENT" | "KC_KP_ENTER" => "KpEnter",
        "KC_PDOT" | "KC_KP_DOT" => "KpDot",
        "KC_PEQL" | "KC_KP_EQUAL" => "KpEqual",
        "KC_PCMM" | "KC_KP_COMMA" => "KpComma",
        // Media
        "KC_MUTE" | "KC_AUDIO_MUTE" => "Mute",
        "KC_VOLD" | "KC_AUDIO_VOL_DOWN" => "VolumeDown",
        "KC_VOLU" | "KC_AUDIO_VOL_UP" => "VolumeUp",
        "KC_MPLY" | "KC_MEDIA_PLAY_PAUSE" => "PlayPause",
        "KC_MNXT" | "KC_MEDIA_NEXT_TRACK" => "NextSong",
        "KC_MPRV" | "KC_MEDIA_PREV_TRACK" => "PreviousSong",
        "KC_MSTP" | "KC_MEDIA_STOP" => "StopCd",
        _ => return None,
    };

    KeyCode::from_name(mapped).map(|_| mapped)
}

fn resolve_label_as_keycode(label: &str) -> Option<&'static str> {
    if let Some(code) = qmk_keycode_to_omniput(label) {
        return Some(code);
    }
    KeyCode::from_name(label.trim()).and_then(KeyCode::name)
}

fn preset_from_qmk_layout(
    id: String,
    name: String,
    layout: KeyboardLayout,
    keymap: Option<&QmkKeymapJson>,
) -> KeyboardPreset {
    let base_layer = keymap
        .filter(|km| {
            km.layout
                .as_deref()
                .is_none_or(|layout_name| layout_name == layout.layout_name)
        })
        .and_then(QmkKeymapJson::base_layer);

    let keys = layout
        .keys
        .into_iter()
        .enumerate()
        .map(|(index, key)| {
            let code = base_layer
                .and_then(|layer| layer.get(index))
                .and_then(|kc| qmk_keycode_to_omniput(kc))
                .or_else(|| key.label.as_deref().and_then(resolve_label_as_keycode))
                .map(str::to_string);

            let label = match key.label {
                Some(ref raw) if !raw.trim().is_empty() => raw.clone(),
                _ => code.clone().unwrap_or_default(),
            };

            PhysicalKeyDef {
                code,
                label,
                x: key.x,
                y: key.y,
                w: key.w,
                h: key.h,
                r: key.r,
            }
        })
        .collect();

    KeyboardPreset {
        id,
        name,
        width_u: layout.width_u,
        height_u: layout.height_u,
        keys,
    }
}

/// Loads the built-in keyboard presets from `origiri_keyboard::builtin_presets()`.
/// Corne 6-col is first so it is selected by default.
pub fn builtin_presets() -> Vec<KeyboardPreset> {
    origiri_keyboard::builtin_presets()
        .iter()
        .map(|preset| {
            let mut layouts = preset
                .parse_layouts()
                .expect("built-in info.json must be valid");
            let layout = layouts
                .drain(..)
                .next()
                .expect("built-in info.json must contain a layout");
            let keymap = preset
                .parse_keymap()
                .expect("built-in keymap.json must be valid");
            preset_from_qmk_layout(
                preset.id.to_string(),
                preset.display_name.to_string(),
                layout,
                Some(&keymap),
            )
        })
        .collect()
}

/// Resolves the user `keyboards/` directory from the daemon's `rules_path`
/// parent directory, falling back to the default per-user config directory.
pub fn resolve_keyboards_dir(rules_path: &str) -> Option<PathBuf> {
    let trimmed = rules_path.trim();
    if !trimmed.is_empty()
        && let Some(parent) = Path::new(trimmed).parent()
        && !parent.as_os_str().is_empty()
    {
        return Some(parent.join("keyboards"));
    }

    omniput_config::default_user_config_path()
        .ok()
        .and_then(|path| path.parent().map(|dir| dir.join("keyboards")))
}

fn is_keymap_json_filename(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    lower == "keymap.json" || lower.ends_with(".keymap.json") || lower == BASE_KEYS_FILENAME
}

fn info_json_stem(path: &Path) -> String {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("keyboard");
    if let Some(stem) = file_name.strip_suffix(".info.json") {
        stem.to_string()
    } else if let Some(stem) = file_name.strip_suffix(".json") {
        stem.to_string()
    } else {
        file_name.to_string()
    }
}

fn find_companion_keymap(info_path: &Path) -> Option<QmkKeymapJson> {
    let parent = info_path.parent()?;
    let stem = info_json_stem(info_path);
    let mut candidates = Vec::with_capacity(2);
    candidates.push(parent.join(format!("{stem}.keymap.json")));
    if info_path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("info.json"))
    {
        candidates.push(parent.join("keymap.json"));
    }

    for candidate in candidates {
        if let Ok(src) = fs::read_to_string(&candidate)
            && let Ok(parsed) = parse_keymap_json(&src)
        {
            return Some(parsed);
        }
    }
    None
}

fn load_presets_from_info_file(
    info_path: &Path,
    stem_override: Option<&str>,
) -> Vec<KeyboardPreset> {
    let Ok(src) = fs::read_to_string(info_path) else {
        return Vec::new();
    };
    let Ok(layouts) = parse_info_json(&src) else {
        return Vec::new();
    };
    let companion = find_companion_keymap(info_path);
    let stem = stem_override
        .map(str::to_string)
        .unwrap_or_else(|| info_json_stem(info_path));

    layouts
        .into_iter()
        .map(|layout| {
            let kb_name = layout
                .keyboard_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&stem);
            let display_name = format!("{kb_name} ({})", layout.layout_name);
            let id = format!(
                "user:{}:{}",
                sanitize_rule_token(&stem),
                sanitize_rule_token(&layout.layout_name)
            );
            preset_from_qmk_layout(id, display_name, layout, companion.as_ref())
        })
        .collect()
}

/// Scans `dir` for user-supplied QMK `info.json` files (and companion
/// `keymap.json` files), skipping invalid or unreadable files gracefully.
///
/// Supports both:
/// - `<dir>/*.json` (with optional `<dir>/<stem>.keymap.json`)
/// - `<dir>/<subdir>/info.json` (with optional `<dir>/<subdir>/keymap.json`)
pub fn load_user_presets_from_dir(dir: &Path) -> Vec<KeyboardPreset> {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return Vec::new();
    };

    let mut entries: Vec<PathBuf> = read_dir
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    entries.sort();

    let mut presets = Vec::new();
    let mut seen_ids = HashSet::new();

    for path in entries {
        let loaded = if path.is_file() {
            let is_json = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("json"));
            let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !is_json || is_keymap_json_filename(file_name) {
                continue;
            }
            load_presets_from_info_file(&path, None)
        } else if path.is_dir() {
            let subdir_name = path.file_name().and_then(|n| n.to_str());
            let info_path = path.join("info.json");
            if !info_path.is_file() {
                continue;
            }
            load_presets_from_info_file(&info_path, subdir_name)
        } else {
            continue;
        };

        for mut preset in loaded {
            if !seen_ids.insert(preset.id.clone()) {
                let mut suffix = 2u32;
                loop {
                    let candidate = format!("{}-{suffix}", preset.id);
                    if seen_ids.insert(candidate.clone()) {
                        preset.id = candidate;
                        break;
                    }
                    suffix = suffix.saturating_add(1);
                }
            }
            presets.push(preset);
        }
    }

    presets
}

/// Loads all built-in presets followed by any user-supplied presets discovered
/// in the resolved `keyboards/` directory, without applying base-key overrides.
pub fn load_raw_presets(rules_path: &str) -> Vec<KeyboardPreset> {
    let mut presets = builtin_presets();
    if let Some(dir) = resolve_keyboards_dir(rules_path) {
        presets.extend(load_user_presets_from_dir(&dir));
    }
    presets
}

/// Loads persisted base-key overrides from `<keyboards_dir>/base-keys.json`.
///
/// Missing, unreadable, or malformed files return an empty map. Invalid slot
/// indices or unrecognized `KeyCode` names are skipped gracefully.
pub fn load_base_key_overrides(keyboards_dir: &Path) -> BaseKeyOverrides {
    let path = keyboards_dir.join(BASE_KEYS_FILENAME);
    let Ok(src) = fs::read_to_string(path) else {
        return BaseKeyOverrides::new();
    };
    let Ok(raw) = serde_json::from_str::<BTreeMap<String, BTreeMap<String, String>>>(&src) else {
        return BaseKeyOverrides::new();
    };

    let mut overrides = BaseKeyOverrides::new();
    for (preset_id, slots) in raw {
        let mut valid_slots = BTreeMap::new();
        for (slot_str, code_name) in slots {
            let Ok(slot_index) = slot_str.parse::<usize>() else {
                continue;
            };
            let Some(canonical) = KeyCode::from_name(code_name.trim()).and_then(KeyCode::name)
            else {
                continue;
            };
            valid_slots.insert(slot_index, canonical.to_string());
        }
        if !valid_slots.is_empty() {
            overrides.insert(preset_id, valid_slots);
        }
    }
    overrides
}

/// Persists base-key overrides atomically to `<keyboards_dir>/base-keys.json`.
///
/// Only entries whose keycode validates against `omniput_proto::KeyCode::from_name`
/// are written.
pub fn save_base_key_overrides(
    keyboards_dir: &Path,
    overrides: &BaseKeyOverrides,
) -> std::io::Result<()> {
    fs::create_dir_all(keyboards_dir)?;

    let mut serializable: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (preset_id, slots) in overrides {
        let mut valid_slots = BTreeMap::new();
        for (&slot_index, code_name) in slots {
            if let Some(canonical) = KeyCode::from_name(code_name.trim()).and_then(KeyCode::name) {
                valid_slots.insert(slot_index.to_string(), canonical.to_string());
            }
        }
        if !valid_slots.is_empty() {
            serializable.insert(preset_id.clone(), valid_slots);
        }
    }

    let json = serde_json::to_string_pretty(&serializable)
        .map_err(|err| std::io::Error::other(format!("serialize base-keys.json: {err}")))?;

    let target_path = keyboards_dir.join(BASE_KEYS_FILENAME);
    let tmp_path = keyboards_dir.join(format!(".{BASE_KEYS_FILENAME}.tmp.{}", std::process::id()));

    if let Err(err) = fs::write(&tmp_path, json.as_bytes()) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, &target_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Records a validated base-key override for `(preset_id, slot_index)`.
///
/// Returns `true` if `code` is a valid `KeyCode` name and was stored.
pub fn set_base_key_override(
    overrides: &mut BaseKeyOverrides,
    preset_id: &str,
    slot_index: usize,
    code: &str,
) -> bool {
    let Some(canonical) = KeyCode::from_name(code.trim()).and_then(KeyCode::name) else {
        return false;
    };
    overrides
        .entry(preset_id.to_string())
        .or_default()
        .insert(slot_index, canonical.to_string());
    true
}

/// Removes a saved base-key override for `(preset_id, slot_index)`.
///
/// Returns `true` if an override existed and was removed.
pub fn clear_base_key_override(
    overrides: &mut BaseKeyOverrides,
    preset_id: &str,
    slot_index: usize,
) -> bool {
    let removed = if let Some(slots) = overrides.get_mut(preset_id) {
        slots.remove(&slot_index).is_some()
    } else {
        false
    };
    if removed && overrides.get(preset_id).is_some_and(BTreeMap::is_empty) {
        overrides.remove(preset_id);
    }
    removed
}

/// Returns `true` if `(preset_id, slot_index)` has a saved base-key override.
pub fn has_base_key_override(
    overrides: &BaseKeyOverrides,
    preset_id: &str,
    slot_index: usize,
) -> bool {
    overrides
        .get(preset_id)
        .is_some_and(|slots| slots.contains_key(&slot_index))
}

/// Applies persisted base-key overrides onto a slice of keyboard presets.
pub fn apply_base_key_overrides(presets: &mut [KeyboardPreset], overrides: &BaseKeyOverrides) {
    for preset in presets {
        let Some(slot_map) = overrides.get(&preset.id) else {
            continue;
        };
        for (&slot_index, code_name) in slot_map {
            let Some(canonical) = KeyCode::from_name(code_name.trim()).and_then(KeyCode::name)
            else {
                continue;
            };
            let Some(key) = preset.keys.get_mut(slot_index) else {
                continue;
            };
            let should_update_label =
                key.label.trim().is_empty() || key.code.as_deref() == Some(key.label.as_str());
            key.code = Some(canonical.to_string());
            if should_update_label {
                key.label = canonical.to_string();
            }
        }
    }
}

/// Looks up a preset by id, falling back to the first preset (default Corne 6-col).
pub fn find_preset<'a>(presets: &'a [KeyboardPreset], id: &str) -> &'a KeyboardPreset {
    presets
        .iter()
        .find(|preset| preset.id == id)
        .unwrap_or(&presets[0])
}

/// Curated catalog of assignable target keys for the inspector picker.
pub const TARGET_KEYS: &[TargetKeyDef] = &[
    // Common modifiers & editing keys first for quick discovery
    TargetKeyDef {
        code: "Esc",
        label: "Escape",
    },
    TargetKeyDef {
        code: "Tab",
        label: "Tab",
    },
    TargetKeyDef {
        code: "CapsLock",
        label: "Caps Lock",
    },
    TargetKeyDef {
        code: "Backspace",
        label: "Backspace",
    },
    TargetKeyDef {
        code: "Enter",
        label: "Enter",
    },
    TargetKeyDef {
        code: "Space",
        label: "Space",
    },
    TargetKeyDef {
        code: "LeftCtrl",
        label: "Left Ctrl",
    },
    TargetKeyDef {
        code: "RightCtrl",
        label: "Right Ctrl",
    },
    TargetKeyDef {
        code: "LeftShift",
        label: "Left Shift",
    },
    TargetKeyDef {
        code: "RightShift",
        label: "Right Shift",
    },
    TargetKeyDef {
        code: "LeftAlt",
        label: "Left Alt",
    },
    TargetKeyDef {
        code: "RightAlt",
        label: "Right Alt",
    },
    TargetKeyDef {
        code: "LeftMeta",
        label: "Left Super / Gui",
    },
    TargetKeyDef {
        code: "RightMeta",
        label: "Right Super / Gui",
    },
    // Navigation
    TargetKeyDef {
        code: "Up",
        label: "Up Arrow",
    },
    TargetKeyDef {
        code: "Down",
        label: "Down Arrow",
    },
    TargetKeyDef {
        code: "Left",
        label: "Left Arrow",
    },
    TargetKeyDef {
        code: "Right",
        label: "Right Arrow",
    },
    TargetKeyDef {
        code: "Home",
        label: "Home",
    },
    TargetKeyDef {
        code: "End",
        label: "End",
    },
    TargetKeyDef {
        code: "PageUp",
        label: "Page Up",
    },
    TargetKeyDef {
        code: "PageDown",
        label: "Page Down",
    },
    TargetKeyDef {
        code: "Insert",
        label: "Insert",
    },
    TargetKeyDef {
        code: "Delete",
        label: "Delete",
    },
    // Letters
    TargetKeyDef {
        code: "A",
        label: "A",
    },
    TargetKeyDef {
        code: "B",
        label: "B",
    },
    TargetKeyDef {
        code: "C",
        label: "C",
    },
    TargetKeyDef {
        code: "D",
        label: "D",
    },
    TargetKeyDef {
        code: "E",
        label: "E",
    },
    TargetKeyDef {
        code: "F",
        label: "F",
    },
    TargetKeyDef {
        code: "G",
        label: "G",
    },
    TargetKeyDef {
        code: "H",
        label: "H",
    },
    TargetKeyDef {
        code: "I",
        label: "I",
    },
    TargetKeyDef {
        code: "J",
        label: "J",
    },
    TargetKeyDef {
        code: "K",
        label: "K",
    },
    TargetKeyDef {
        code: "L",
        label: "L",
    },
    TargetKeyDef {
        code: "M",
        label: "M",
    },
    TargetKeyDef {
        code: "N",
        label: "N",
    },
    TargetKeyDef {
        code: "O",
        label: "O",
    },
    TargetKeyDef {
        code: "P",
        label: "P",
    },
    TargetKeyDef {
        code: "Q",
        label: "Q",
    },
    TargetKeyDef {
        code: "R",
        label: "R",
    },
    TargetKeyDef {
        code: "S",
        label: "S",
    },
    TargetKeyDef {
        code: "T",
        label: "T",
    },
    TargetKeyDef {
        code: "U",
        label: "U",
    },
    TargetKeyDef {
        code: "V",
        label: "V",
    },
    TargetKeyDef {
        code: "W",
        label: "W",
    },
    TargetKeyDef {
        code: "X",
        label: "X",
    },
    TargetKeyDef {
        code: "Y",
        label: "Y",
    },
    TargetKeyDef {
        code: "Z",
        label: "Z",
    },
    // Digits
    TargetKeyDef {
        code: "Key1",
        label: "1",
    },
    TargetKeyDef {
        code: "Key2",
        label: "2",
    },
    TargetKeyDef {
        code: "Key3",
        label: "3",
    },
    TargetKeyDef {
        code: "Key4",
        label: "4",
    },
    TargetKeyDef {
        code: "Key5",
        label: "5",
    },
    TargetKeyDef {
        code: "Key6",
        label: "6",
    },
    TargetKeyDef {
        code: "Key7",
        label: "7",
    },
    TargetKeyDef {
        code: "Key8",
        label: "8",
    },
    TargetKeyDef {
        code: "Key9",
        label: "9",
    },
    TargetKeyDef {
        code: "Key0",
        label: "0",
    },
    // Symbols
    TargetKeyDef {
        code: "Grave",
        label: "Grave (` / Hankaku)",
    },
    TargetKeyDef {
        code: "Minus",
        label: "Minus (-)",
    },
    TargetKeyDef {
        code: "Equal",
        label: "Equal (= / ^)",
    },
    TargetKeyDef {
        code: "LeftBrace",
        label: "Left Brace ([ / @)",
    },
    TargetKeyDef {
        code: "RightBrace",
        label: "Right Brace (] / [)",
    },
    TargetKeyDef {
        code: "Backslash",
        label: "Backslash (\\ / ])",
    },
    TargetKeyDef {
        code: "Semicolon",
        label: "Semicolon (;)",
    },
    TargetKeyDef {
        code: "Apostrophe",
        label: "Apostrophe (' / :)",
    },
    TargetKeyDef {
        code: "Comma",
        label: "Comma (,)",
    },
    TargetKeyDef {
        code: "Dot",
        label: "Dot (.)",
    },
    TargetKeyDef {
        code: "Slash",
        label: "Slash (/)",
    },
    // JIS & IME keys
    TargetKeyDef {
        code: "Yen",
        label: "Yen (JIS)",
    },
    TargetKeyDef {
        code: "Ro",
        label: "Ro (JIS)",
    },
    TargetKeyDef {
        code: "Muhenkan",
        label: "Muhenkan (JIS)",
    },
    TargetKeyDef {
        code: "Henkan",
        label: "Henkan (JIS)",
    },
    TargetKeyDef {
        code: "KatakanaHiragana",
        label: "Katakana / Hiragana (JIS)",
    },
    TargetKeyDef {
        code: "ZenkakuHankaku",
        label: "Zenkaku / Hankaku",
    },
    TargetKeyDef {
        code: "Katakana",
        label: "Katakana",
    },
    TargetKeyDef {
        code: "Hiragana",
        label: "Hiragana",
    },
    // Function keys
    TargetKeyDef {
        code: "F1",
        label: "F1",
    },
    TargetKeyDef {
        code: "F2",
        label: "F2",
    },
    TargetKeyDef {
        code: "F3",
        label: "F3",
    },
    TargetKeyDef {
        code: "F4",
        label: "F4",
    },
    TargetKeyDef {
        code: "F5",
        label: "F5",
    },
    TargetKeyDef {
        code: "F6",
        label: "F6",
    },
    TargetKeyDef {
        code: "F7",
        label: "F7",
    },
    TargetKeyDef {
        code: "F8",
        label: "F8",
    },
    TargetKeyDef {
        code: "F9",
        label: "F9",
    },
    TargetKeyDef {
        code: "F10",
        label: "F10",
    },
    TargetKeyDef {
        code: "F11",
        label: "F11",
    },
    TargetKeyDef {
        code: "F12",
        label: "F12",
    },
    TargetKeyDef {
        code: "F13",
        label: "F13",
    },
    TargetKeyDef {
        code: "F14",
        label: "F14",
    },
    TargetKeyDef {
        code: "F15",
        label: "F15",
    },
    TargetKeyDef {
        code: "F16",
        label: "F16",
    },
    TargetKeyDef {
        code: "F17",
        label: "F17",
    },
    TargetKeyDef {
        code: "F18",
        label: "F18",
    },
    TargetKeyDef {
        code: "F19",
        label: "F19",
    },
    TargetKeyDef {
        code: "F20",
        label: "F20",
    },
    TargetKeyDef {
        code: "F21",
        label: "F21",
    },
    TargetKeyDef {
        code: "F22",
        label: "F22",
    },
    TargetKeyDef {
        code: "F23",
        label: "F23",
    },
    TargetKeyDef {
        code: "F24",
        label: "F24",
    },
    // Media & System
    TargetKeyDef {
        code: "Mute",
        label: "Mute",
    },
    TargetKeyDef {
        code: "VolumeDown",
        label: "Volume Down",
    },
    TargetKeyDef {
        code: "VolumeUp",
        label: "Volume Up",
    },
    TargetKeyDef {
        code: "PlayPause",
        label: "Play / Pause",
    },
    TargetKeyDef {
        code: "NextSong",
        label: "Next Track",
    },
    TargetKeyDef {
        code: "PreviousSong",
        label: "Previous Track",
    },
    TargetKeyDef {
        code: "Print",
        label: "Print Screen",
    },
    TargetKeyDef {
        code: "Pause",
        label: "Pause",
    },
    TargetKeyDef {
        code: "Menu",
        label: "Menu",
    },
    TargetKeyDef {
        code: "Compose",
        label: "Compose",
    },
];

/// Filters `TARGET_KEYS` case-insensitively by canonical key code or label.
pub fn filter_target_keys(query: &str) -> Vec<TargetKeyDef> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return TARGET_KEYS.to_vec();
    }
    TARGET_KEYS
        .iter()
        .copied()
        .filter(|entry| {
            entry.code.to_ascii_lowercase().contains(&q)
                || entry.label.to_ascii_lowercase().contains(&q)
        })
        .collect()
}

/// Default tap-hold timeout in milliseconds when a rule omits `ms`.
pub const DEFAULT_TAP_HOLD_MS: u32 = 200;

/// Single-key action editable in the GUI keymap inspector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuiKeyAction {
    /// Simple key remap: `remap(from, to_key)`.
    Remap { to_key: String },
    /// Dual-role key tapping `tap_key` and holding `hold_key` after `ms`.
    TapHoldKey {
        tap_key: String,
        hold_key: String,
        ms: u32,
    },
    /// Dual-role key tapping `tap_key` and holding `layer` after `ms`.
    TapHoldLayer {
        tap_key: String,
        layer: String,
        ms: u32,
    },
    /// Momentary layer hold (`MO`): `layer_hold(from, layer)`.
    LayerHold { layer: String },
    /// Toggle layer (`TG`): `layer_toggle(from, layer)`.
    LayerToggle { layer: String },
}

/// Validates and trims a user-provided layer name.
pub fn validate_layer_name(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Layer name cannot be empty.");
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err("Layer name cannot contain whitespace.");
    }
    if trimmed.eq_ignore_ascii_case("base") {
        return Err("`Base` is reserved for the default base layer.");
    }
    Ok(trimmed.to_string())
}

/// Returns a compact keycap label for a canonical `KeyCode` name.
pub fn short_key_label(code: &str) -> &str {
    match code {
        "LeftCtrl" => "LCtrl",
        "RightCtrl" => "RCtrl",
        "LeftShift" => "LShft",
        "RightShift" => "RShft",
        "LeftAlt" => "LAlt",
        "RightAlt" => "RAlt",
        "LeftMeta" => "LGui",
        "RightMeta" => "RGui",
        "CapsLock" => "Caps",
        "Backspace" => "Bksp",
        "Delete" => "Del",
        "Insert" => "Ins",
        "PageUp" => "PgUp",
        "PageDown" => "PgDn",
        "Space" => "Spc",
        "Enter" => "Ent",
        "Escape" | "Esc" => "Esc",
        "LeftBrace" => "[",
        "RightBrace" => "]",
        "Backslash" => "\\",
        "Semicolon" => ";",
        "Apostrophe" => "'",
        "Grave" => "`",
        "Comma" => ",",
        "Dot" => ".",
        "Slash" => "/",
        "Minus" => "-",
        "Equal" => "=",
        "Key0" => "0",
        "Key1" => "1",
        "Key2" => "2",
        "Key3" => "3",
        "Key4" => "4",
        "Key5" => "5",
        "Key6" => "6",
        "Key7" => "7",
        "Key8" => "8",
        "Key9" => "9",
        "Muhenkan" => "Mhen",
        "Henkan" => "Henk",
        "KatakanaHiragana" => "Kana",
        "VolumeUp" => "Vol+",
        "VolumeDown" => "Vol-",
        "PlayPause" => "Play",
        "NextSong" => "Next",
        "PreviousSong" => "Prev",
        other => other,
    }
}

/// Formats a compact sub-label for a keycap in `KeyboardView`.
pub fn format_action_sub_label(action: &GuiKeyAction) -> String {
    match action {
        GuiKeyAction::Remap { to_key } => format!("→ {}", short_key_label(to_key)),
        GuiKeyAction::TapHoldKey { hold_key, .. } => format!("TH:{}", short_key_label(hold_key)),
        GuiKeyAction::TapHoldLayer { layer, .. } => format!("TH:{layer}"),
        GuiKeyAction::LayerHold { layer } => format!("MO:{layer}"),
        GuiKeyAction::LayerToggle { layer } => format!("TG:{layer}"),
    }
}

/// Formats a full human-readable summary for the inspector header badge.
pub fn format_action_badge(action: &GuiKeyAction) -> String {
    match action {
        GuiKeyAction::Remap { to_key } => format!("→ {to_key}"),
        GuiKeyAction::TapHoldKey {
            tap_key,
            hold_key,
            ms,
        } => format!("Tap: {tap_key} / Hold: {hold_key} ({ms}ms)"),
        GuiKeyAction::TapHoldLayer { tap_key, layer, ms } => {
            format!("Tap: {tap_key} / Hold: layer({layer}) ({ms}ms)")
        }
        GuiKeyAction::LayerHold { layer } => format!("MO({layer})"),
        GuiKeyAction::LayerToggle { layer } => format!("TG({layer})"),
    }
}

fn gui_action_from_proto(action: &RemapAction) -> Option<(String, GuiKeyAction)> {
    match action.kind.as_ref()? {
        remap_action::Kind::Remap(r) => Some((
            r.from_key.clone(),
            GuiKeyAction::Remap {
                to_key: r.to_key.clone(),
            },
        )),
        remap_action::Kind::TapHold(th) => {
            let from_key = if th.from_key.is_empty() {
                th.tap_key.clone()
            } else {
                th.from_key.clone()
            };
            let ms = if th.has_ms && th.ms > 0 {
                th.ms
            } else {
                DEFAULT_TAP_HOLD_MS
            };
            let action = match th.hold.as_ref()? {
                remap_action_tap_hold::Hold::HoldKey(hold_key) => GuiKeyAction::TapHoldKey {
                    tap_key: th.tap_key.clone(),
                    hold_key: hold_key.clone(),
                    ms,
                },
                remap_action_tap_hold::Hold::HoldLayer(layer) => GuiKeyAction::TapHoldLayer {
                    tap_key: th.tap_key.clone(),
                    layer: layer.clone(),
                    ms,
                },
            };
            Some((from_key, action))
        }
        remap_action::Kind::LayerHold(lh) => Some((
            lh.from_key.clone(),
            GuiKeyAction::LayerHold {
                layer: lh.layer.clone(),
            },
        )),
        remap_action::Kind::LayerToggle(lt) => Some((
            lt.from_key.clone(),
            GuiKeyAction::LayerToggle {
                layer: lt.layer.clone(),
            },
        )),
        remap_action::Kind::Swap(_) | remap_action::Kind::Map(_) => None,
    }
}

fn proto_from_gui_action(from_key: &str, action: &GuiKeyAction) -> RemapAction {
    let kind = match action {
        GuiKeyAction::Remap { to_key } => remap_action::Kind::Remap(RemapActionRemap {
            from_key: from_key.to_string(),
            to_key: to_key.clone(),
        }),
        GuiKeyAction::TapHoldKey {
            tap_key,
            hold_key,
            ms,
        } => remap_action::Kind::TapHold(RemapActionTapHold {
            from_key: from_key.to_string(),
            tap_key: tap_key.clone(),
            hold: Some(remap_action_tap_hold::Hold::HoldKey(hold_key.clone())),
            ms: *ms,
            has_ms: true,
        }),
        GuiKeyAction::TapHoldLayer { tap_key, layer, ms } => {
            remap_action::Kind::TapHold(RemapActionTapHold {
                from_key: from_key.to_string(),
                tap_key: tap_key.clone(),
                hold: Some(remap_action_tap_hold::Hold::HoldLayer(layer.clone())),
                ms: *ms,
                has_ms: true,
            })
        }
        GuiKeyAction::LayerHold { layer } => remap_action::Kind::LayerHold(RemapActionLayerHold {
            from_key: from_key.to_string(),
            layer: layer.clone(),
        }),
        GuiKeyAction::LayerToggle { layer } => {
            remap_action::Kind::LayerToggle(RemapActionLayerToggle {
                from_key: from_key.to_string(),
                layer: layer.clone(),
            })
        }
    };
    RemapAction { kind: Some(kind) }
}

/// Returns sorted unique layer names referenced in `scope` via `Condition::Layer`,
/// `TapHold` hold layer, `LayerHold`, or `LayerToggle`.
pub fn collect_scope_layers(rules: &[RemapRule], scope: &RemapScope) -> Vec<String> {
    let mut layers = BTreeSet::new();
    for rule in rules {
        let Some(rule_layer) = scope.extract_scope_layer(&rule.when) else {
            continue;
        };
        if let Some(layer_name) = rule_layer
            && !layer_name.is_empty()
        {
            layers.insert(layer_name.to_string());
        }
        for action in &rule.actions {
            match action.kind.as_ref() {
                Some(remap_action::Kind::TapHold(th)) => {
                    if let Some(remap_action_tap_hold::Hold::HoldLayer(layer)) = &th.hold
                        && !layer.is_empty()
                    {
                        layers.insert(layer.clone());
                    }
                }
                Some(remap_action::Kind::LayerHold(lh)) if !lh.layer.is_empty() => {
                    layers.insert(lh.layer.clone());
                }
                Some(remap_action::Kind::LayerToggle(lt)) if !lt.layer.is_empty() => {
                    layers.insert(lt.layer.clone());
                }
                _ => {}
            }
        }
    }
    layers.into_iter().collect()
}

/// Extracts all GUI-editable key actions for `(scope, layer)`.
///
/// `layer == None` targets the Base layer; `layer == Some(name)` targets `Condition::Layer(name)`.
pub fn scope_layer_actions(
    rules: &[RemapRule],
    scope: &RemapScope,
    layer: Option<&str>,
) -> BTreeMap<String, GuiKeyAction> {
    let mut map = BTreeMap::new();
    for rule in rules {
        if !scope.matches_conditions_for_layer(&rule.when, layer) {
            continue;
        }
        for action in &rule.actions {
            if let Some((from_key, gui_action)) = gui_action_from_proto(action) {
                map.insert(from_key, gui_action);
            }
        }
    }
    map
}

/// Sets or replaces the GUI key action for `(scope, layer, from_key)`, preserving
/// all other rules (`swap`, `map`, `app`/`device` conditions, other layers, other scopes).
///
/// On the Base layer (`layer == None`), remapping `from_key` to itself clears the action.
pub fn apply_key_action(
    rules: &[RemapRule],
    scope: &RemapScope,
    layer: Option<&str>,
    from_key: &str,
    action: GuiKeyAction,
) -> Vec<RemapRule> {
    if layer.is_none() && matches!(&action, GuiKeyAction::Remap { to_key } if to_key == from_key) {
        return clear_key_action(rules, scope, layer, from_key);
    }

    let mut next = clear_key_action(rules, scope, layer, from_key);
    let existing_names: HashSet<String> = next.iter().map(|r| r.name.clone()).collect();
    let rule_name = unique_gui_rule_name(scope, layer, from_key, &existing_names);

    next.push(RemapRule {
        name: rule_name,
        when: scope.to_conditions_for_layer(layer),
        actions: vec![proto_from_gui_action(from_key, &action)],
    });
    next
}

/// Removes any GUI-editable key action for `(scope, layer, from_key)`, preserving
/// all other actions (`swap`, `map`, other keys) and all rules outside `(scope, layer)`.
pub fn clear_key_action(
    rules: &[RemapRule],
    scope: &RemapScope,
    layer: Option<&str>,
    from_key: &str,
) -> Vec<RemapRule> {
    let mut out = Vec::with_capacity(rules.len());
    for rule in rules {
        if !scope.matches_conditions_for_layer(&rule.when, layer) {
            out.push(rule.clone());
            continue;
        }

        let remaining_actions: Vec<RemapAction> = rule
            .actions
            .iter()
            .filter(|action| !gui_action_from_proto(action).is_some_and(|(k, _)| k == from_key))
            .cloned()
            .collect();

        if !remaining_actions.is_empty() {
            out.push(RemapRule {
                name: rule.name.clone(),
                when: rule.when.clone(),
                actions: remaining_actions,
            });
        }
    }
    out
}

/// Clears all GUI-editable rules on a specific `(scope, layer)` while preserving
/// `swap`/`map` actions, `app`/`device` conditional rules, other layers, and other scopes.
pub fn clear_layer_rules(
    rules: &[RemapRule],
    scope: &RemapScope,
    layer: Option<&str>,
) -> Vec<RemapRule> {
    let mut out = Vec::with_capacity(rules.len());
    for rule in rules {
        if !scope.matches_conditions_for_layer(&rule.when, layer) {
            out.push(rule.clone());
            continue;
        }

        let remaining_actions: Vec<RemapAction> = rule
            .actions
            .iter()
            .filter(|action| gui_action_from_proto(action).is_none())
            .cloned()
            .collect();

        if !remaining_actions.is_empty() {
            out.push(RemapRule {
                name: rule.name.clone(),
                when: rule.when.clone(),
                actions: remaining_actions,
            });
        }
    }
    out
}

/// Clears all GUI-editable key actions across all layers (Base and named) in `scope`,
/// preserving `swap`/`map` actions, `app`/`device` rules, and other scopes.
pub fn clear_scope_actions(rules: &[RemapRule], scope: &RemapScope) -> Vec<RemapRule> {
    let mut out = Vec::with_capacity(rules.len());
    for rule in rules {
        if scope.extract_scope_layer(&rule.when).is_none() {
            out.push(rule.clone());
            continue;
        }

        let remaining_actions: Vec<RemapAction> = rule
            .actions
            .iter()
            .filter(|action| gui_action_from_proto(action).is_none())
            .cloned()
            .collect();

        if !remaining_actions.is_empty() {
            out.push(RemapRule {
                name: rule.name.clone(),
                when: rule.when.clone(),
                actions: remaining_actions,
            });
        }
    }
    out
}

fn sanitize_rule_token(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "key".to_string()
    } else {
        out
    }
}

fn unique_gui_rule_name(
    scope: &RemapScope,
    layer: Option<&str>,
    from_key: &str,
    existing: &HashSet<String>,
) -> String {
    let key_tok = sanitize_rule_token(from_key);
    let base = match (scope, layer) {
        (RemapScope::Local, None) => format!("keymap-local-{key_tok}"),
        (RemapScope::Local, Some(l)) => {
            format!("keymap-local-{}-{key_tok}", sanitize_rule_token(l))
        }
        (RemapScope::Peer(name), None) => {
            format!("keymap-pc-{}-{key_tok}", sanitize_rule_token(name))
        }
        (RemapScope::Peer(name), Some(l)) => format!(
            "keymap-pc-{}-{}-{key_tok}",
            sanitize_rule_token(name),
            sanitize_rule_token(l)
        ),
    };
    if !existing.contains(&base) {
        return base;
    }
    let mut suffix = 2u32;
    loop {
        let candidate = format!("{base}-{suffix}");
        if !existing.contains(&candidate) {
            return candidate;
        }
        suffix = suffix.saturating_add(1);
    }
}

/// Converts a Slint `KeyEvent.text` string to a canonical `omniput_proto::KeyCode` name.
///
/// Safety: callers must never log or persist the input string or returned key name.
pub fn slint_key_to_keycode_name(text: &str) -> Option<&'static str> {
    let mut chars = text.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }

    // Check Slint special key codes first.
    if ch == char::from(slint::platform::Key::Escape) {
        return Some("Esc");
    }
    if ch == char::from(slint::platform::Key::Tab)
        || ch == char::from(slint::platform::Key::Backtab)
    {
        return Some("Tab");
    }
    if ch == char::from(slint::platform::Key::Return) || ch == '\r' {
        return Some("Enter");
    }
    if ch == char::from(slint::platform::Key::Backspace) {
        return Some("Backspace");
    }
    if ch == char::from(slint::platform::Key::Delete) {
        return Some("Delete");
    }
    if ch == char::from(slint::platform::Key::Insert) {
        return Some("Insert");
    }
    if ch == char::from(slint::platform::Key::Home) {
        return Some("Home");
    }
    if ch == char::from(slint::platform::Key::End) {
        return Some("End");
    }
    if ch == char::from(slint::platform::Key::PageUp) {
        return Some("PageUp");
    }
    if ch == char::from(slint::platform::Key::PageDown) {
        return Some("PageDown");
    }
    if ch == char::from(slint::platform::Key::UpArrow) {
        return Some("Up");
    }
    if ch == char::from(slint::platform::Key::DownArrow) {
        return Some("Down");
    }
    if ch == char::from(slint::platform::Key::LeftArrow) {
        return Some("Left");
    }
    if ch == char::from(slint::platform::Key::RightArrow) {
        return Some("Right");
    }
    if ch == char::from(slint::platform::Key::Space) {
        return Some("Space");
    }
    if ch == char::from(slint::platform::Key::Shift) {
        return Some("LeftShift");
    }
    if ch == char::from(slint::platform::Key::ShiftR) {
        return Some("RightShift");
    }
    if ch == char::from(slint::platform::Key::Control) {
        return Some("LeftCtrl");
    }
    if ch == char::from(slint::platform::Key::ControlR) {
        return Some("RightCtrl");
    }
    if ch == char::from(slint::platform::Key::Alt) {
        return Some("LeftAlt");
    }
    if ch == char::from(slint::platform::Key::AltGr) {
        return Some("RightAlt");
    }
    if ch == char::from(slint::platform::Key::Meta) {
        return Some("LeftMeta");
    }
    if ch == char::from(slint::platform::Key::MetaR) {
        return Some("RightMeta");
    }
    if ch == char::from(slint::platform::Key::CapsLock) {
        return Some("CapsLock");
    }
    if ch == char::from(slint::platform::Key::ScrollLock) {
        return Some("ScrollLock");
    }
    if ch == char::from(slint::platform::Key::Pause) {
        return Some("Pause");
    }
    if ch == char::from(slint::platform::Key::SysReq) {
        return Some("SysRq");
    }
    if ch == char::from(slint::platform::Key::Menu) {
        return Some("Menu");
    }

    // Function keys F1..F24
    let f_keys = [
        (slint::platform::Key::F1, "F1"),
        (slint::platform::Key::F2, "F2"),
        (slint::platform::Key::F3, "F3"),
        (slint::platform::Key::F4, "F4"),
        (slint::platform::Key::F5, "F5"),
        (slint::platform::Key::F6, "F6"),
        (slint::platform::Key::F7, "F7"),
        (slint::platform::Key::F8, "F8"),
        (slint::platform::Key::F9, "F9"),
        (slint::platform::Key::F10, "F10"),
        (slint::platform::Key::F11, "F11"),
        (slint::platform::Key::F12, "F12"),
        (slint::platform::Key::F13, "F13"),
        (slint::platform::Key::F14, "F14"),
        (slint::platform::Key::F15, "F15"),
        (slint::platform::Key::F16, "F16"),
        (slint::platform::Key::F17, "F17"),
        (slint::platform::Key::F18, "F18"),
        (slint::platform::Key::F19, "F19"),
        (slint::platform::Key::F20, "F20"),
        (slint::platform::Key::F21, "F21"),
        (slint::platform::Key::F22, "F22"),
        (slint::platform::Key::F23, "F23"),
        (slint::platform::Key::F24, "F24"),
    ];
    for (k, name) in f_keys {
        if ch == char::from(k) {
            return Some(name);
        }
    }

    // Printable ASCII keys
    let mapped = match ch.to_ascii_uppercase() {
        'A' => "A",
        'B' => "B",
        'C' => "C",
        'D' => "D",
        'E' => "E",
        'F' => "F",
        'G' => "G",
        'H' => "H",
        'I' => "I",
        'J' => "J",
        'K' => "K",
        'L' => "L",
        'M' => "M",
        'N' => "N",
        'O' => "O",
        'P' => "P",
        'Q' => "Q",
        'R' => "R",
        'S' => "S",
        'T' => "T",
        'U' => "U",
        'V' => "V",
        'W' => "W",
        'X' => "X",
        'Y' => "Y",
        'Z' => "Z",
        '0' => "Key0",
        '1' => "Key1",
        '2' => "Key2",
        '3' => "Key3",
        '4' => "Key4",
        '5' => "Key5",
        '6' => "Key6",
        '7' => "Key7",
        '8' => "Key8",
        '9' => "Key9",
        '-' | '_' => "Minus",
        '=' | '+' => "Equal",
        '[' | '{' => "LeftBrace",
        ']' | '}' => "RightBrace",
        '\\' | '|' => "Backslash",
        ';' | ':' => "Semicolon",
        '\'' | '"' => "Apostrophe",
        '`' | '~' => "Grave",
        ',' | '<' => "Comma",
        '.' | '>' => "Dot",
        '/' | '?' => "Slash",
        _ => return None,
    };

    // Sanity check that the mapped name is always a known KeyCode.
    KeyCode::from_name(mapped).map(|_| mapped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use omniput_proto::ipc_wire::ipc::{
        RemapActionMap, RemapActionSwap, RemapActionTapHold, remap_action_tap_hold,
    };
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    fn make_temp_dir(label: &str) -> PathBuf {
        let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "omniput-gui-test-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    fn rects_overlap(a: &PhysicalKeyDef, b: &PhysicalKeyDef) -> bool {
        const EPS: f32 = 1e-4;
        let x_overlap = a.x + EPS < b.x + b.w && b.x + EPS < a.x + a.w;
        let y_overlap = a.y + EPS < b.y + b.h && b.y + EPS < a.y + a.h;
        x_overlap && y_overlap
    }

    #[test]
    fn builtin_json_presets_have_valid_keycodes_positive_bounds_and_zero_overlaps() {
        let presets = builtin_presets();
        assert_eq!(presets.len(), 3);
        assert_eq!(presets[0].id, "corne_6col");
        assert_eq!(presets[0].keys.len(), 42);

        for preset in &presets {
            assert!(preset.width_u > 0.0, "preset {} width_u", preset.id);
            assert!(preset.height_u > 0.0, "preset {} height_u", preset.id);

            let mut seen_codes = HashSet::new();
            for (i, key) in preset.keys.iter().enumerate() {
                let code = key
                    .code
                    .as_deref()
                    .unwrap_or_else(|| panic!("preset {} key #{i} missing code", preset.id));
                assert!(
                    KeyCode::from_name(code).is_some(),
                    "preset {} has invalid KeyCode: {}",
                    preset.id,
                    code
                );
                assert!(
                    seen_codes.insert(code),
                    "preset {} has duplicate key code: {}",
                    preset.id,
                    code
                );
                assert!(
                    key.w > 0.0 && key.h > 0.0,
                    "preset {} key {} dims",
                    preset.id,
                    code
                );
                assert!(
                    key.x >= 0.0 && key.y >= 0.0,
                    "preset {} key {} negative origin",
                    preset.id,
                    code
                );
                assert!(
                    key.x + key.w <= preset.width_u + 1e-4,
                    "preset {} key {} exceeds width_u ({} > {})",
                    preset.id,
                    code,
                    key.x + key.w,
                    preset.width_u
                );
                assert!(
                    key.y + key.h <= preset.height_u + 1e-4,
                    "preset {} key {} exceeds height_u ({} > {})",
                    preset.id,
                    code,
                    key.y + key.h,
                    preset.height_u
                );

                for other in &preset.keys[i + 1..] {
                    assert!(
                        !rects_overlap(key, other),
                        "preset {} keys {:?} and {:?} overlap",
                        preset.id,
                        key.code,
                        other.code
                    );
                }
            }
        }
    }

    #[test]
    fn qmk_keycode_conversion_covers_common_aliases_and_jis_codes() {
        let cases = [
            ("KC_A", Some("A")),
            ("kc_z", Some("Z")),
            ("KC_1", Some("Key1")),
            ("KC_0", Some("Key0")),
            ("KC_F1", Some("F1")),
            ("KC_F24", Some("F24")),
            ("KC_ESC", Some("Esc")),
            ("KC_ESCAPE", Some("Esc")),
            ("KC_BSPC", Some("Backspace")),
            ("KC_BACKSPACE", Some("Backspace")),
            ("KC_ENT", Some("Enter")),
            ("KC_SPC", Some("Space")),
            ("KC_LCTL", Some("LeftCtrl")),
            ("KC_RCTL", Some("RightCtrl")),
            ("KC_LSFT", Some("LeftShift")),
            ("KC_RSFT", Some("RightShift")),
            ("KC_LALT", Some("LeftAlt")),
            ("KC_RALT", Some("RightAlt")),
            ("KC_LGUI", Some("LeftMeta")),
            ("KC_RGUI", Some("RightMeta")),
            ("KC_LCMD", Some("LeftMeta")),
            ("KC_CAPS", Some("CapsLock")),
            ("KC_LEFT", Some("Left")),
            ("KC_RGHT", Some("Right")),
            ("KC_RIGHT", Some("Right")),
            ("KC_UP", Some("Up")),
            ("KC_DOWN", Some("Down")),
            ("KC_MINS", Some("Minus")),
            ("KC_EQL", Some("Equal")),
            ("KC_LBRC", Some("LeftBrace")),
            ("KC_RBRC", Some("RightBrace")),
            ("KC_BSLS", Some("Backslash")),
            ("KC_SCLN", Some("Semicolon")),
            ("KC_QUOT", Some("Apostrophe")),
            ("KC_GRV", Some("Grave")),
            ("KC_COMM", Some("Comma")),
            ("KC_DOT", Some("Dot")),
            ("KC_SLSH", Some("Slash")),
            ("KC_INT1", Some("Ro")),
            ("KC_RO", Some("Ro")),
            ("KC_INT2", Some("KatakanaHiragana")),
            ("KC_KANA", Some("KatakanaHiragana")),
            ("KC_INT3", Some("Yen")),
            ("KC_JYEN", Some("Yen")),
            ("KC_INT4", Some("Henkan")),
            ("KC_HENK", Some("Henkan")),
            ("KC_INT5", Some("Muhenkan")),
            ("KC_MHEN", Some("Muhenkan")),
            ("KC_TRNS", None),
            ("MO(1)", None),
            ("", None),
        ];

        for (kc, expected) in cases {
            assert_eq!(qmk_keycode_to_omniput(kc), expected, "qmk code `{kc}`");
        }
    }

    #[test]
    fn loads_user_presets_with_companion_keymap_and_skips_invalid_files() {
        let dir = make_temp_dir("user-keyboards");

        // 1. Valid multi-layout info.json + companion keymap.json targeting LAYOUT_a
        fs::write(
            dir.join("custom_split.info.json"),
            r#"{
                "keyboard_name": "Custom Split",
                "layouts": {
                    "LAYOUT_a": {
                        "layout": [
                            { "label": "K00", "x": 0.0, "y": 0.0 },
                            { "label": "K01", "x": 1.0, "y": 0.0 }
                        ]
                    },
                    "LAYOUT_b": {
                        "layout": [
                            { "label": "Esc", "x": 0.0, "y": 0.0 },
                            { "label": "UnknownLegend", "x": 1.0, "y": 0.0 }
                        ]
                    }
                }
            }"#,
        )
        .expect("write info.json");
        fs::write(
            dir.join("custom_split.keymap.json"),
            r#"{
                "layout": "LAYOUT_a",
                "layers": [["KC_A", "KC_BSPC"]]
            }"#,
        )
        .expect("write keymap.json");

        // 2. Subfolder info.json + keymap.json
        let subdir = dir.join("macropad");
        fs::create_dir_all(&subdir).expect("create subdir");
        fs::write(
            subdir.join("info.json"),
            r#"{
                "keyboard_name": "Mini Pad",
                "layouts": {
                    "LAYOUT": {
                        "layout": [
                            { "label": "Play", "x": 0.0, "y": 0.0 }
                        ]
                    }
                }
            }"#,
        )
        .expect("write subdir info.json");
        fs::write(subdir.join("keymap.json"), r#"{ "layers": [["KC_MPLY"]] }"#)
            .expect("write subdir keymap.json");

        // 3. Invalid JSON file that must be skipped gracefully
        fs::write(dir.join("broken.json"), "{ not valid json").expect("write broken.json");

        let presets = load_user_presets_from_dir(&dir);
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(presets.len(), 3);

        let layout_a = presets
            .iter()
            .find(|p| p.name == "Custom Split (LAYOUT_a)")
            .expect("LAYOUT_a preset");
        assert_eq!(layout_a.keys.len(), 2);
        assert_eq!(layout_a.keys[0].code.as_deref(), Some("A"));
        assert_eq!(layout_a.keys[1].code.as_deref(), Some("Backspace"));

        let layout_b = presets
            .iter()
            .find(|p| p.name == "Custom Split (LAYOUT_b)")
            .expect("LAYOUT_b preset");
        assert_eq!(layout_b.keys.len(), 2);
        // Falls back to direct KeyCode name in label
        assert_eq!(layout_b.keys[0].code.as_deref(), Some("Esc"));
        // Unrecognized legend stays None so Phase 2 can learn its base key
        assert_eq!(layout_b.keys[1].code, None);

        let pad = presets
            .iter()
            .find(|p| p.name == "Mini Pad (LAYOUT)")
            .expect("Mini Pad preset");
        assert_eq!(pad.keys.len(), 1);
        assert_eq!(pad.keys[0].code.as_deref(), Some("PlayPause"));
    }

    #[test]
    fn target_key_catalog_has_valid_unique_codes() {
        let mut seen = HashSet::new();
        for entry in TARGET_KEYS {
            assert!(
                KeyCode::from_name(entry.code).is_some(),
                "invalid target key code: {}",
                entry.code
            );
            assert!(
                seen.insert(entry.code),
                "duplicate target key code: {}",
                entry.code
            );
        }
    }

    #[test]
    fn apply_and_clear_single_key_remap_preserve_advanced_and_other_scope_rules() {
        let swap_rule = RemapRule {
            name: "mac-swap".to_string(),
            when: vec![],
            actions: vec![
                RemapAction {
                    kind: Some(remap_action::Kind::Swap(RemapActionSwap {
                        key_a: "LeftAlt".to_string(),
                        key_b: "LeftMeta".to_string(),
                    })),
                },
                RemapAction {
                    kind: Some(remap_action::Kind::Remap(RemapActionRemap {
                        from_key: "CapsLock".to_string(),
                        to_key: "Esc".to_string(),
                    })),
                },
            ],
        };
        let app_rule = RemapRule {
            name: "vim-ctrl".to_string(),
            when: vec![RemapCondition {
                kind: Some(remap_condition::Kind::App("alacritty".to_string())),
            }],
            actions: vec![RemapAction {
                kind: Some(remap_action::Kind::Remap(RemapActionRemap {
                    from_key: "CapsLock".to_string(),
                    to_key: "LeftCtrl".to_string(),
                })),
            }],
        };
        let peer_rule = RemapRule {
            name: "win-chord".to_string(),
            when: vec![RemapCondition {
                kind: Some(remap_condition::Kind::ToPc("win".to_string())),
            }],
            actions: vec![RemapAction {
                kind: Some(remap_action::Kind::Map(RemapActionMap {
                    chord: vec!["LeftCtrl".to_string(), "N".to_string()],
                    to_key: "Down".to_string(),
                })),
            }],
        };

        let initial = vec![swap_rule.clone(), app_rule.clone(), peer_rule.clone()];

        // Remap CapsLock -> LeftCtrl locally on Base layer
        let updated = apply_key_action(
            &initial,
            &RemapScope::Local,
            None,
            "CapsLock",
            GuiKeyAction::Remap {
                to_key: "LeftCtrl".to_string(),
            },
        );
        let local_map = scope_layer_actions(&updated, &RemapScope::Local, None);
        assert_eq!(
            local_map.get("CapsLock"),
            Some(&GuiKeyAction::Remap {
                to_key: "LeftCtrl".to_string()
            })
        );

        // Preserved rules must remain intact:
        // - mac-swap keeps its Swap action (its old CapsLock remap was replaced)
        let kept_swap = updated
            .iter()
            .find(|r| r.name == "mac-swap")
            .expect("mac-swap kept");
        assert_eq!(kept_swap.actions.len(), 1);
        assert!(matches!(
            kept_swap.actions[0].kind,
            Some(remap_action::Kind::Swap(_))
        ));
        assert!(updated.contains(&app_rule));
        assert!(updated.contains(&peer_rule));

        // Add a peer-scoped single-key remap
        let win_scope = RemapScope::Peer("win".to_string());
        let updated = apply_key_action(
            &updated,
            &win_scope,
            None,
            "LeftMeta",
            GuiKeyAction::Remap {
                to_key: "LeftCtrl".to_string(),
            },
        );
        assert_eq!(
            scope_layer_actions(&updated, &win_scope, None).get("LeftMeta"),
            Some(&GuiKeyAction::Remap {
                to_key: "LeftCtrl".to_string()
            })
        );
        // Local remap still intact
        assert_eq!(
            scope_layer_actions(&updated, &RemapScope::Local, None).get("CapsLock"),
            Some(&GuiKeyAction::Remap {
                to_key: "LeftCtrl".to_string()
            })
        );

        // Clear local scope actions -> preserves swap, app_rule, and win scope
        let cleared = clear_scope_actions(&updated, &RemapScope::Local);
        assert!(scope_layer_actions(&cleared, &RemapScope::Local, None).is_empty());
        assert!(cleared.iter().any(|r| r.name == "mac-swap"));
        assert!(cleared.contains(&app_rule));
        assert!(cleared.contains(&peer_rule));
        assert_eq!(
            scope_layer_actions(&cleared, &win_scope, None).get("LeftMeta"),
            Some(&GuiKeyAction::Remap {
                to_key: "LeftCtrl".to_string()
            })
        );
    }

    #[test]
    fn self_remap_clears_existing_remap_on_base_layer() {
        let rules = apply_key_action(
            &[],
            &RemapScope::Local,
            None,
            "CapsLock",
            GuiKeyAction::Remap {
                to_key: "LeftCtrl".to_string(),
            },
        );
        assert_eq!(rules.len(), 1);
        let cleared = apply_key_action(
            &rules,
            &RemapScope::Local,
            None,
            "CapsLock",
            GuiKeyAction::Remap {
                to_key: "CapsLock".to_string(),
            },
        );
        assert!(cleared.is_empty());
    }

    #[test]
    fn slint_key_conversion_maps_common_keys() {
        assert_eq!(slint_key_to_keycode_name("a"), Some("A"));
        assert_eq!(slint_key_to_keycode_name("Z"), Some("Z"));
        assert_eq!(slint_key_to_keycode_name("0"), Some("Key0"));
        assert_eq!(slint_key_to_keycode_name("5"), Some("Key5"));
        assert_eq!(slint_key_to_keycode_name(" "), Some("Space"));
        assert_eq!(
            slint_key_to_keycode_name(&char::from(slint::platform::Key::Tab).to_string()),
            Some("Tab")
        );
        assert_eq!(
            slint_key_to_keycode_name(&char::from(slint::platform::Key::Return).to_string()),
            Some("Enter")
        );
        assert_eq!(
            slint_key_to_keycode_name(&char::from(slint::platform::Key::Backspace).to_string()),
            Some("Backspace")
        );
        assert_eq!(
            slint_key_to_keycode_name(&char::from(slint::platform::Key::Escape).to_string()),
            Some("Esc")
        );
        assert_eq!(
            slint_key_to_keycode_name(&char::from(slint::platform::Key::UpArrow).to_string()),
            Some("Up")
        );
        assert_eq!(
            slint_key_to_keycode_name(&char::from(slint::platform::Key::DownArrow).to_string()),
            Some("Down")
        );
        assert_eq!(
            slint_key_to_keycode_name(&char::from(slint::platform::Key::LeftArrow).to_string()),
            Some("Left")
        );
        assert_eq!(
            slint_key_to_keycode_name(&char::from(slint::platform::Key::RightArrow).to_string()),
            Some("Right")
        );
        assert_eq!(
            slint_key_to_keycode_name(&char::from(slint::platform::Key::Control).to_string()),
            Some("LeftCtrl")
        );
        assert_eq!(slint_key_to_keycode_name(""), None);
        assert_eq!(slint_key_to_keycode_name("ab"), None);
    }

    #[test]
    fn base_key_overrides_save_and_load_round_trip_and_skip_invalid_entries() {
        let dir = make_temp_dir("base-keys-roundtrip");

        let mut overrides = BaseKeyOverrides::new();
        assert!(set_base_key_override(
            &mut overrides,
            "corne_6col",
            0,
            "Esc"
        ));
        assert!(set_base_key_override(
            &mut overrides,
            "corne_6col",
            12,
            "LeftCtrl"
        ));
        assert!(set_base_key_override(
            &mut overrides,
            "user:custom:layout",
            3,
            "Space"
        ));
        assert!(!set_base_key_override(
            &mut overrides,
            "corne_6col",
            5,
            "NotARealKeyCode"
        ));

        save_base_key_overrides(&dir, &overrides).expect("save base-keys.json");

        // Ensure user preset scanner ignores base-keys.json
        assert!(load_user_presets_from_dir(&dir).is_empty());

        let loaded = load_base_key_overrides(&dir);
        assert_eq!(loaded, overrides);

        // Manually inject invalid slot key and invalid keycode to verify graceful filtering
        fs::write(
            dir.join(BASE_KEYS_FILENAME),
            r#"{
                "corne_6col": {
                    "0": "Esc",
                    "not-a-number": "A",
                    "2": "BogusKey"
                }
            }"#,
        )
        .expect("write mixed base-keys.json");

        let filtered = load_base_key_overrides(&dir);
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(filtered.len(), 1);
        let slots = filtered.get("corne_6col").expect("corne_6col overrides");
        assert_eq!(slots.len(), 1);
        assert_eq!(slots.get(&0).map(String::as_str), Some("Esc"));
    }

    #[test]
    fn apply_base_key_overrides_binds_unbound_overrides_existing_and_clears_back_to_default() {
        let raw = vec![KeyboardPreset {
            id: "user:test:layout".to_string(),
            name: "Test Layout".to_string(),
            width_u: 2.0,
            height_u: 1.0,
            keys: vec![
                PhysicalKeyDef {
                    code: None,
                    label: String::new(),
                    x: 0.0,
                    y: 0.0,
                    w: 1.0,
                    h: 1.0,
                    r: 0.0,
                },
                PhysicalKeyDef {
                    code: Some("Tab".to_string()),
                    label: "Tab".to_string(),
                    x: 1.0,
                    y: 0.0,
                    w: 1.0,
                    h: 1.0,
                    r: 0.0,
                },
            ],
        }];

        let mut overrides = BaseKeyOverrides::new();
        assert!(set_base_key_override(
            &mut overrides,
            "user:test:layout",
            0,
            "A"
        ));
        assert!(set_base_key_override(
            &mut overrides,
            "user:test:layout",
            1,
            "Esc"
        ));
        assert!(has_base_key_override(&overrides, "user:test:layout", 0));
        assert!(has_base_key_override(&overrides, "user:test:layout", 1));

        let mut applied = raw.clone();
        apply_base_key_overrides(&mut applied, &overrides);
        assert_eq!(applied[0].keys[0].code.as_deref(), Some("A"));
        assert_eq!(applied[0].keys[0].label, "A");
        assert_eq!(applied[0].keys[1].code.as_deref(), Some("Esc"));
        assert_eq!(applied[0].keys[1].label, "Esc");

        // Clearing both overrides and re-applying restores raw defaults
        assert!(clear_base_key_override(
            &mut overrides,
            "user:test:layout",
            0
        ));
        assert!(clear_base_key_override(
            &mut overrides,
            "user:test:layout",
            1
        ));
        assert!(!has_base_key_override(&overrides, "user:test:layout", 0));
        assert!(overrides.is_empty());

        let mut restored = raw;
        apply_base_key_overrides(&mut restored, &overrides);
        assert_eq!(restored[0].keys[0].code, None);
        assert_eq!(restored[0].keys[0].label, "");
        assert_eq!(restored[0].keys[1].code.as_deref(), Some("Tab"));
        assert_eq!(restored[0].keys[1].label, "Tab");
    }

    #[test]
    fn collect_scope_layers_discovers_all_layer_sources_per_scope() {
        let rules = vec![
            // Local layer condition
            RemapRule {
                name: "local-nav-h".to_string(),
                when: vec![RemapCondition {
                    kind: Some(remap_condition::Kind::Layer("nav".to_string())),
                }],
                actions: vec![RemapAction {
                    kind: Some(remap_action::Kind::Remap(RemapActionRemap {
                        from_key: "H".to_string(),
                        to_key: "Left".to_string(),
                    })),
                }],
            },
            // Local TapHoldLayer
            RemapRule {
                name: "local-caps-th".to_string(),
                when: vec![],
                actions: vec![RemapAction {
                    kind: Some(remap_action::Kind::TapHold(RemapActionTapHold {
                        from_key: "CapsLock".to_string(),
                        tap_key: "Esc".to_string(),
                        hold: Some(remap_action_tap_hold::Hold::HoldLayer("sym".to_string())),
                        ms: 200,
                        has_ms: true,
                    })),
                }],
            },
            // Local LayerHold
            RemapRule {
                name: "local-mo-fn".to_string(),
                when: vec![],
                actions: vec![RemapAction {
                    kind: Some(remap_action::Kind::LayerHold(RemapActionLayerHold {
                        from_key: "RightAlt".to_string(),
                        layer: "fn".to_string(),
                    })),
                }],
            },
            // Local LayerToggle
            RemapRule {
                name: "local-tg-num".to_string(),
                when: vec![],
                actions: vec![RemapAction {
                    kind: Some(remap_action::Kind::LayerToggle(RemapActionLayerToggle {
                        from_key: "RightMeta".to_string(),
                        layer: "num".to_string(),
                    })),
                }],
            },
            // Peer-scoped layer with reversed condition order (Layer before ToPc)
            RemapRule {
                name: "win-media".to_string(),
                when: vec![
                    RemapCondition {
                        kind: Some(remap_condition::Kind::Layer("media".to_string())),
                    },
                    RemapCondition {
                        kind: Some(remap_condition::Kind::ToPc("win".to_string())),
                    },
                ],
                actions: vec![RemapAction {
                    kind: Some(remap_action::Kind::Remap(RemapActionRemap {
                        from_key: "J".to_string(),
                        to_key: "VolumeDown".to_string(),
                    })),
                }],
            },
            // App-conditioned layer rule must not pollute plain scope layers
            RemapRule {
                name: "app-special".to_string(),
                when: vec![
                    RemapCondition {
                        kind: Some(remap_condition::Kind::App("vim".to_string())),
                    },
                    RemapCondition {
                        kind: Some(remap_condition::Kind::Layer("vim-layer".to_string())),
                    },
                ],
                actions: vec![RemapAction {
                    kind: Some(remap_action::Kind::Remap(RemapActionRemap {
                        from_key: "A".to_string(),
                        to_key: "B".to_string(),
                    })),
                }],
            },
        ];

        assert_eq!(
            collect_scope_layers(&rules, &RemapScope::Local),
            vec!["fn", "nav", "num", "sym"]
        );
        assert_eq!(
            collect_scope_layers(&rules, &RemapScope::Peer("win".to_string())),
            vec!["media"]
        );
        assert!(collect_scope_layers(&rules, &RemapScope::Peer("mac".to_string())).is_empty());
    }

    #[test]
    fn apply_clear_and_layer_rules_cover_all_five_actions_and_preserve_unrelated_rules() {
        let swap_rule = RemapRule {
            name: "keep-swap".to_string(),
            when: vec![],
            actions: vec![RemapAction {
                kind: Some(remap_action::Kind::Swap(RemapActionSwap {
                    key_a: "LeftAlt".to_string(),
                    key_b: "LeftMeta".to_string(),
                })),
            }],
        };
        let app_rule = RemapRule {
            name: "keep-app".to_string(),
            when: vec![RemapCondition {
                kind: Some(remap_condition::Kind::App("firefox".to_string())),
            }],
            actions: vec![RemapAction {
                kind: Some(remap_action::Kind::Remap(RemapActionRemap {
                    from_key: "CapsLock".to_string(),
                    to_key: "Esc".to_string(),
                })),
            }],
        };
        let peer_rule = RemapRule {
            name: "keep-peer-map".to_string(),
            when: vec![RemapCondition {
                kind: Some(remap_condition::Kind::ToPc("win".to_string())),
            }],
            actions: vec![RemapAction {
                kind: Some(remap_action::Kind::Map(RemapActionMap {
                    chord: vec!["LeftCtrl".to_string(), "N".to_string()],
                    to_key: "Down".to_string(),
                })),
            }],
        };

        let mut rules = vec![swap_rule.clone(), app_rule.clone(), peer_rule.clone()];
        let local = RemapScope::Local;
        let win = RemapScope::Peer("win".to_string());

        // Apply all 5 GuiKeyAction variants on Local Base layer
        rules = apply_key_action(
            &rules,
            &local,
            None,
            "A",
            GuiKeyAction::Remap {
                to_key: "LeftCtrl".to_string(),
            },
        );
        rules = apply_key_action(
            &rules,
            &local,
            None,
            "Space",
            GuiKeyAction::TapHoldKey {
                tap_key: "Space".to_string(),
                hold_key: "LeftShift".to_string(),
                ms: 180,
            },
        );
        rules = apply_key_action(
            &rules,
            &local,
            None,
            "CapsLock",
            GuiKeyAction::TapHoldLayer {
                tap_key: "Esc".to_string(),
                layer: "nav".to_string(),
                ms: 200,
            },
        );
        rules = apply_key_action(
            &rules,
            &local,
            None,
            "RightAlt",
            GuiKeyAction::LayerHold {
                layer: "sym".to_string(),
            },
        );
        rules = apply_key_action(
            &rules,
            &local,
            None,
            "RightMeta",
            GuiKeyAction::LayerToggle {
                layer: "num".to_string(),
            },
        );

        // Apply actions on Local `nav` layer and Peer `win` `nav` layer
        rules = apply_key_action(
            &rules,
            &local,
            Some("nav"),
            "H",
            GuiKeyAction::Remap {
                to_key: "Left".to_string(),
            },
        );
        rules = apply_key_action(
            &rules,
            &local,
            Some("nav"),
            "J",
            GuiKeyAction::TapHoldKey {
                tap_key: "Down".to_string(),
                hold_key: "PageDown".to_string(),
                ms: 250,
            },
        );
        rules = apply_key_action(
            &rules,
            &win,
            Some("nav"),
            "H",
            GuiKeyAction::Remap {
                to_key: "Home".to_string(),
            },
        );

        // Verify Base layer extraction
        let base_actions = scope_layer_actions(&rules, &local, None);
        assert_eq!(base_actions.len(), 5);
        assert_eq!(
            base_actions.get("A"),
            Some(&GuiKeyAction::Remap {
                to_key: "LeftCtrl".to_string()
            })
        );
        assert_eq!(
            base_actions.get("Space"),
            Some(&GuiKeyAction::TapHoldKey {
                tap_key: "Space".to_string(),
                hold_key: "LeftShift".to_string(),
                ms: 180,
            })
        );
        assert_eq!(
            base_actions.get("CapsLock"),
            Some(&GuiKeyAction::TapHoldLayer {
                tap_key: "Esc".to_string(),
                layer: "nav".to_string(),
                ms: 200,
            })
        );
        assert_eq!(
            base_actions.get("RightAlt"),
            Some(&GuiKeyAction::LayerHold {
                layer: "sym".to_string()
            })
        );
        assert_eq!(
            base_actions.get("RightMeta"),
            Some(&GuiKeyAction::LayerToggle {
                layer: "num".to_string()
            })
        );

        // Verify named layer extraction & peer isolation
        let nav_actions = scope_layer_actions(&rules, &local, Some("nav"));
        assert_eq!(nav_actions.len(), 2);
        assert_eq!(
            nav_actions.get("H"),
            Some(&GuiKeyAction::Remap {
                to_key: "Left".to_string()
            })
        );
        let win_nav_actions = scope_layer_actions(&rules, &win, Some("nav"));
        assert_eq!(win_nav_actions.len(), 1);
        assert_eq!(
            win_nav_actions.get("H"),
            Some(&GuiKeyAction::Remap {
                to_key: "Home".to_string()
            })
        );

        // Replacing an action on the same key switches its variant cleanly
        rules = apply_key_action(
            &rules,
            &local,
            None,
            "CapsLock",
            GuiKeyAction::LayerHold {
                layer: "nav".to_string(),
            },
        );
        assert_eq!(
            scope_layer_actions(&rules, &local, None).get("CapsLock"),
            Some(&GuiKeyAction::LayerHold {
                layer: "nav".to_string()
            })
        );

        // Clearing a single key on `nav` does not affect Base or `win` `nav`
        rules = clear_key_action(&rules, &local, Some("nav"), "H");
        assert_eq!(scope_layer_actions(&rules, &local, Some("nav")).len(), 1);
        assert_eq!(scope_layer_actions(&rules, &win, Some("nav")).len(), 1);

        // Clearing `nav` layer on Local removes remaining `nav` rules only
        rules = clear_layer_rules(&rules, &local, Some("nav"));
        assert!(scope_layer_actions(&rules, &local, Some("nav")).is_empty());
        assert_eq!(scope_layer_actions(&rules, &local, None).len(), 5);
        assert_eq!(scope_layer_actions(&rules, &win, Some("nav")).len(), 1);

        // Clearing entire Local scope preserves swap, app, and peer rules
        rules = clear_scope_actions(&rules, &local);
        assert!(scope_layer_actions(&rules, &local, None).is_empty());
        assert!(rules.contains(&swap_rule));
        assert!(rules.contains(&app_rule));
        assert!(rules.contains(&peer_rule));
        assert_eq!(scope_layer_actions(&rules, &win, Some("nav")).len(), 1);
    }

    #[test]
    fn format_action_sub_label_formats_all_variants() {
        assert_eq!(
            format_action_sub_label(&GuiKeyAction::Remap {
                to_key: "LeftCtrl".to_string()
            }),
            "→ LCtrl"
        );
        assert_eq!(
            format_action_sub_label(&GuiKeyAction::TapHoldKey {
                tap_key: "Space".to_string(),
                hold_key: "LeftShift".to_string(),
                ms: 200,
            }),
            "TH:LShft"
        );
        assert_eq!(
            format_action_sub_label(&GuiKeyAction::TapHoldLayer {
                tap_key: "CapsLock".to_string(),
                layer: "nav".to_string(),
                ms: 200,
            }),
            "TH:nav"
        );
        assert_eq!(
            format_action_sub_label(&GuiKeyAction::LayerHold {
                layer: "nav".to_string()
            }),
            "MO:nav"
        );
        assert_eq!(
            format_action_sub_label(&GuiKeyAction::LayerToggle {
                layer: "sym".to_string()
            }),
            "TG:sym"
        );
    }

    #[test]
    fn validate_layer_name_rejects_empty_whitespace_and_base() {
        assert_eq!(validate_layer_name("  nav "), Ok("nav".to_string()));
        assert_eq!(validate_layer_name("sym-1"), Ok("sym-1".to_string()));
        assert!(validate_layer_name("").is_err());
        assert!(validate_layer_name("   ").is_err());
        assert!(validate_layer_name("my layer").is_err());
        assert!(validate_layer_name("Base").is_err());
        assert!(validate_layer_name("base").is_err());
    }
}
