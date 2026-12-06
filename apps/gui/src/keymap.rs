//! Data-driven keyboard geometry, preset definitions, and remap rule helpers.
//!
//! All keyboard layouts are declared in key-unit (`u`) coordinates so the Slint
//! UI renders any physical layout with a single unified canvas component.

use std::collections::{BTreeMap, HashSet};

use omniput_proto::KeyCode;
use omniput_proto::ipc_wire::ipc::{
    RemapAction, RemapActionRemap, RemapCondition, RemapRule, remap_action, remap_condition,
};

/// Single physical keycap positioned in key-unit (`u`) coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PhysicalKeyDef {
    /// Canonical `omniput_proto::KeyCode` name (e.g. `"CapsLock"`, `"A"`).
    pub code: &'static str,
    /// Primary legend shown on the keycap.
    pub label: &'static str,
    /// Left edge in key units (`u`).
    pub x: f32,
    /// Top edge in key units (`u`).
    pub y: f32,
    /// Width in key units (`u`).
    pub w: f32,
    /// Height in key units (`u`).
    pub h: f32,
}

/// Declarative keyboard geometry preset.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KeyboardPreset {
    pub id: &'static str,
    pub name: &'static str,
    pub width_u: f32,
    pub height_u: f32,
    pub keys: &'static [PhysicalKeyDef],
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

    fn matches_conditions(&self, when: &[RemapCondition]) -> bool {
        match self {
            Self::Local => when.is_empty(),
            Self::Peer(name) => {
                when.len() == 1
                    && matches!(
                        when[0].kind.as_ref(),
                        Some(remap_condition::Kind::ToPc(pc)) if pc == name
                    )
            }
        }
    }

    fn to_conditions(&self) -> Vec<RemapCondition> {
        match self {
            Self::Local => Vec::new(),
            Self::Peer(name) => vec![RemapCondition {
                kind: Some(remap_condition::Kind::ToPc(name.clone())),
            }],
        }
    }
}

const fn key(code: &'static str, label: &'static str, x: f32, y: f32, w: f32, h: f32) -> PhysicalKeyDef {
    PhysicalKeyDef {
        code,
        label,
        x,
        y,
        w,
        h,
    }
}

/// Corne (CRKBD) 6-column split layout: 42 keys total with authentic columnar
/// stagger, 3 thumb keys per half, and a visual split gap.
const CORNE_6COL_KEYS: &[PhysicalKeyDef] = &[
    // Left half — Row 0
    key("Tab", "Tab", 0.0, 0.25, 1.0, 1.0),
    key("Q", "Q", 1.0, 0.25, 1.0, 1.0),
    key("W", "W", 2.0, 0.12, 1.0, 1.0),
    key("E", "E", 3.0, 0.00, 1.0, 1.0),
    key("R", "R", 4.0, 0.12, 1.0, 1.0),
    key("T", "T", 5.0, 0.22, 1.0, 1.0),
    // Left half — Row 1
    key("LeftCtrl", "Ctrl", 0.0, 1.25, 1.0, 1.0),
    key("A", "A", 1.0, 1.25, 1.0, 1.0),
    key("S", "S", 2.0, 1.12, 1.0, 1.0),
    key("D", "D", 3.0, 1.00, 1.0, 1.0),
    key("F", "F", 4.0, 1.12, 1.0, 1.0),
    key("G", "G", 5.0, 1.22, 1.0, 1.0),
    // Left half — Row 2
    key("LeftShift", "Shift", 0.0, 2.25, 1.0, 1.0),
    key("Z", "Z", 1.0, 2.25, 1.0, 1.0),
    key("X", "X", 2.0, 2.12, 1.0, 1.0),
    key("C", "C", 3.0, 2.00, 1.0, 1.0),
    key("V", "V", 4.0, 2.12, 1.0, 1.0),
    key("B", "B", 5.0, 2.22, 1.0, 1.0),
    // Left half — Thumb cluster
    key("LeftMeta", "Gui", 3.5, 3.35, 1.0, 1.0),
    key("LeftAlt", "Alt", 4.5, 3.40, 1.0, 1.0),
    key("Space", "Space", 5.5, 3.45, 1.0, 1.25),
    // Right half — Row 0 (split gap of 1.5u between thumb clusters)
    key("Y", "Y", 8.5, 0.22, 1.0, 1.0),
    key("U", "U", 9.5, 0.12, 1.0, 1.0),
    key("I", "I", 10.5, 0.00, 1.0, 1.0),
    key("O", "O", 11.5, 0.12, 1.0, 1.0),
    key("P", "P", 12.5, 0.25, 1.0, 1.0),
    key("Backspace", "Bksp", 13.5, 0.25, 1.0, 1.0),
    // Right half — Row 1
    key("H", "H", 8.5, 1.22, 1.0, 1.0),
    key("J", "J", 9.5, 1.12, 1.0, 1.0),
    key("K", "K", 10.5, 1.00, 1.0, 1.0),
    key("L", "L", 11.5, 1.12, 1.0, 1.0),
    key("Semicolon", ";", 12.5, 1.25, 1.0, 1.0),
    key("Apostrophe", "'", 13.5, 1.25, 1.0, 1.0),
    // Right half — Row 2
    key("N", "N", 8.5, 2.22, 1.0, 1.0),
    key("M", "M", 9.5, 2.12, 1.0, 1.0),
    key("Comma", ",", 10.5, 2.00, 1.0, 1.0),
    key("Dot", ".", 11.5, 2.12, 1.0, 1.0),
    key("Slash", "/", 12.5, 2.25, 1.0, 1.0),
    key("Esc", "Esc", 13.5, 2.25, 1.0, 1.0),
    // Right half — Thumb cluster
    key("Enter", "Enter", 8.0, 3.45, 1.0, 1.25),
    key("RightAlt", "RAlt", 9.0, 3.40, 1.0, 1.0),
    key("RightCtrl", "RCtrl", 10.0, 3.35, 1.0, 1.0),
];

/// Compact 65% US ANSI layout (16u x 5u).
const US_ANSI_KEYS: &[PhysicalKeyDef] = &[
    // Row 0
    key("Esc", "Esc", 0.0, 0.0, 1.0, 1.0),
    key("Key1", "1", 1.0, 0.0, 1.0, 1.0),
    key("Key2", "2", 2.0, 0.0, 1.0, 1.0),
    key("Key3", "3", 3.0, 0.0, 1.0, 1.0),
    key("Key4", "4", 4.0, 0.0, 1.0, 1.0),
    key("Key5", "5", 5.0, 0.0, 1.0, 1.0),
    key("Key6", "6", 6.0, 0.0, 1.0, 1.0),
    key("Key7", "7", 7.0, 0.0, 1.0, 1.0),
    key("Key8", "8", 8.0, 0.0, 1.0, 1.0),
    key("Key9", "9", 9.0, 0.0, 1.0, 1.0),
    key("Key0", "0", 10.0, 0.0, 1.0, 1.0),
    key("Minus", "-", 11.0, 0.0, 1.0, 1.0),
    key("Equal", "=", 12.0, 0.0, 1.0, 1.0),
    key("Backspace", "Bksp", 13.0, 0.0, 2.0, 1.0),
    key("Grave", "`", 15.0, 0.0, 1.0, 1.0),
    // Row 1
    key("Tab", "Tab", 0.0, 1.0, 1.5, 1.0),
    key("Q", "Q", 1.5, 1.0, 1.0, 1.0),
    key("W", "W", 2.5, 1.0, 1.0, 1.0),
    key("E", "E", 3.5, 1.0, 1.0, 1.0),
    key("R", "R", 4.5, 1.0, 1.0, 1.0),
    key("T", "T", 5.5, 1.0, 1.0, 1.0),
    key("Y", "Y", 6.5, 1.0, 1.0, 1.0),
    key("U", "U", 7.5, 1.0, 1.0, 1.0),
    key("I", "I", 8.5, 1.0, 1.0, 1.0),
    key("O", "O", 9.5, 1.0, 1.0, 1.0),
    key("P", "P", 10.5, 1.0, 1.0, 1.0),
    key("LeftBrace", "[", 11.5, 1.0, 1.0, 1.0),
    key("RightBrace", "]", 12.5, 1.0, 1.0, 1.0),
    key("Backslash", "\\", 13.5, 1.0, 1.5, 1.0),
    key("Delete", "Del", 15.0, 1.0, 1.0, 1.0),
    // Row 2
    key("CapsLock", "Caps", 0.0, 2.0, 1.75, 1.0),
    key("A", "A", 1.75, 2.0, 1.0, 1.0),
    key("S", "S", 2.75, 2.0, 1.0, 1.0),
    key("D", "D", 3.75, 2.0, 1.0, 1.0),
    key("F", "F", 4.75, 2.0, 1.0, 1.0),
    key("G", "G", 5.75, 2.0, 1.0, 1.0),
    key("H", "H", 6.75, 2.0, 1.0, 1.0),
    key("J", "J", 7.75, 2.0, 1.0, 1.0),
    key("K", "K", 8.75, 2.0, 1.0, 1.0),
    key("L", "L", 9.75, 2.0, 1.0, 1.0),
    key("Semicolon", ";", 10.75, 2.0, 1.0, 1.0),
    key("Apostrophe", "'", 11.75, 2.0, 1.0, 1.0),
    key("Enter", "Enter", 12.75, 2.0, 2.25, 1.0),
    key("PageUp", "PgUp", 15.0, 2.0, 1.0, 1.0),
    // Row 3
    key("LeftShift", "Shift", 0.0, 3.0, 2.25, 1.0),
    key("Z", "Z", 2.25, 3.0, 1.0, 1.0),
    key("X", "X", 3.25, 3.0, 1.0, 1.0),
    key("C", "C", 4.25, 3.0, 1.0, 1.0),
    key("V", "V", 5.25, 3.0, 1.0, 1.0),
    key("B", "B", 6.25, 3.0, 1.0, 1.0),
    key("N", "N", 7.25, 3.0, 1.0, 1.0),
    key("M", "M", 8.25, 3.0, 1.0, 1.0),
    key("Comma", ",", 9.25, 3.0, 1.0, 1.0),
    key("Dot", ".", 10.25, 3.0, 1.0, 1.0),
    key("Slash", "/", 11.25, 3.0, 1.0, 1.0),
    key("RightShift", "RShift", 12.25, 3.0, 1.75, 1.0),
    key("Up", "Up", 14.0, 3.0, 1.0, 1.0),
    key("PageDown", "PgDn", 15.0, 3.0, 1.0, 1.0),
    // Row 4
    key("LeftCtrl", "Ctrl", 0.0, 4.0, 1.25, 1.0),
    key("LeftMeta", "Super", 1.25, 4.0, 1.25, 1.0),
    key("LeftAlt", "Alt", 2.5, 4.0, 1.25, 1.0),
    key("Space", "Space", 3.75, 4.0, 6.25, 1.0),
    key("RightAlt", "RAlt", 10.0, 4.0, 1.0, 1.0),
    key("RightMeta", "RSuper", 11.0, 4.0, 1.0, 1.0),
    key("RightCtrl", "RCtrl", 12.0, 4.0, 1.0, 1.0),
    key("Left", "Left", 13.0, 4.0, 1.0, 1.0),
    key("Down", "Down", 14.0, 4.0, 1.0, 1.0),
    key("Right", "Right", 15.0, 4.0, 1.0, 1.0),
];

/// Compact JIS (Japanese) layout (16u x 5u) with authentic JIS keys.
const JIS_KEYS: &[PhysicalKeyDef] = &[
    // Row 0
    key("Grave", "Hankaku", 0.0, 0.0, 1.0, 1.0),
    key("Key1", "1", 1.0, 0.0, 1.0, 1.0),
    key("Key2", "2", 2.0, 0.0, 1.0, 1.0),
    key("Key3", "3", 3.0, 0.0, 1.0, 1.0),
    key("Key4", "4", 4.0, 0.0, 1.0, 1.0),
    key("Key5", "5", 5.0, 0.0, 1.0, 1.0),
    key("Key6", "6", 6.0, 0.0, 1.0, 1.0),
    key("Key7", "7", 7.0, 0.0, 1.0, 1.0),
    key("Key8", "8", 8.0, 0.0, 1.0, 1.0),
    key("Key9", "9", 9.0, 0.0, 1.0, 1.0),
    key("Key0", "0", 10.0, 0.0, 1.0, 1.0),
    key("Minus", "-", 11.0, 0.0, 1.0, 1.0),
    key("Equal", "^", 12.0, 0.0, 1.0, 1.0),
    key("Yen", "Yen", 13.0, 0.0, 1.0, 1.0),
    key("Backspace", "Bksp", 14.0, 0.0, 1.0, 1.0),
    key("Esc", "Esc", 15.0, 0.0, 1.0, 1.0),
    // Row 1
    key("Tab", "Tab", 0.0, 1.0, 1.5, 1.0),
    key("Q", "Q", 1.5, 1.0, 1.0, 1.0),
    key("W", "W", 2.5, 1.0, 1.0, 1.0),
    key("E", "E", 3.5, 1.0, 1.0, 1.0),
    key("R", "R", 4.5, 1.0, 1.0, 1.0),
    key("T", "T", 5.5, 1.0, 1.0, 1.0),
    key("Y", "Y", 6.5, 1.0, 1.0, 1.0),
    key("U", "U", 7.5, 1.0, 1.0, 1.0),
    key("I", "I", 8.5, 1.0, 1.0, 1.0),
    key("O", "O", 9.5, 1.0, 1.0, 1.0),
    key("P", "P", 10.5, 1.0, 1.0, 1.0),
    key("LeftBrace", "@", 11.5, 1.0, 1.0, 1.0),
    key("RightBrace", "[", 12.5, 1.0, 1.0, 1.0),
    key("Backslash", "]", 13.5, 1.0, 1.5, 1.0),
    key("Delete", "Del", 15.0, 1.0, 1.0, 1.0),
    // Row 2
    key("CapsLock", "Eisu", 0.0, 2.0, 1.75, 1.0),
    key("A", "A", 1.75, 2.0, 1.0, 1.0),
    key("S", "S", 2.75, 2.0, 1.0, 1.0),
    key("D", "D", 3.75, 2.0, 1.0, 1.0),
    key("F", "F", 4.75, 2.0, 1.0, 1.0),
    key("G", "G", 5.75, 2.0, 1.0, 1.0),
    key("H", "H", 6.75, 2.0, 1.0, 1.0),
    key("J", "J", 7.75, 2.0, 1.0, 1.0),
    key("K", "K", 8.75, 2.0, 1.0, 1.0),
    key("L", "L", 9.75, 2.0, 1.0, 1.0),
    key("Semicolon", ";", 10.75, 2.0, 1.0, 1.0),
    key("Apostrophe", ":", 11.75, 2.0, 1.0, 1.0),
    key("Enter", "Enter", 12.75, 2.0, 2.25, 1.0),
    key("PageUp", "PgUp", 15.0, 2.0, 1.0, 1.0),
    // Row 3
    key("LeftShift", "Shift", 0.0, 3.0, 2.0, 1.0),
    key("Z", "Z", 2.0, 3.0, 1.0, 1.0),
    key("X", "X", 3.0, 3.0, 1.0, 1.0),
    key("C", "C", 4.0, 3.0, 1.0, 1.0),
    key("V", "V", 5.0, 3.0, 1.0, 1.0),
    key("B", "B", 6.0, 3.0, 1.0, 1.0),
    key("N", "N", 7.0, 3.0, 1.0, 1.0),
    key("M", "M", 8.0, 3.0, 1.0, 1.0),
    key("Comma", ",", 9.0, 3.0, 1.0, 1.0),
    key("Dot", ".", 10.0, 3.0, 1.0, 1.0),
    key("Slash", "/", 11.0, 3.0, 1.0, 1.0),
    key("Ro", "Ro", 12.0, 3.0, 1.0, 1.0),
    key("RightShift", "RShift", 13.0, 3.0, 1.0, 1.0),
    key("Up", "Up", 14.0, 3.0, 1.0, 1.0),
    key("PageDown", "PgDn", 15.0, 3.0, 1.0, 1.0),
    // Row 4
    key("LeftCtrl", "Ctrl", 0.0, 4.0, 1.25, 1.0),
    key("LeftMeta", "Super", 1.25, 4.0, 1.0, 1.0),
    key("LeftAlt", "Alt", 2.25, 4.0, 1.0, 1.0),
    key("Muhenkan", "Muhenkan", 3.25, 4.0, 1.25, 1.0),
    key("Space", "Space", 4.5, 4.0, 3.5, 1.0),
    key("Henkan", "Henkan", 8.0, 4.0, 1.25, 1.0),
    key("KatakanaHiragana", "Kana", 9.25, 4.0, 1.25, 1.0),
    key("RightAlt", "RAlt", 10.5, 4.0, 1.25, 1.0),
    key("RightCtrl", "RCtrl", 11.75, 4.0, 1.25, 1.0),
    key("Left", "Left", 13.0, 4.0, 1.0, 1.0),
    key("Down", "Down", 14.0, 4.0, 1.0, 1.0),
    key("Right", "Right", 15.0, 4.0, 1.0, 1.0),
];

/// Built-in keyboard presets. Corne 6-col is first so it is selected by default.
pub const KEYBOARD_PRESETS: &[KeyboardPreset] = &[
    KeyboardPreset {
        id: "corne-6col",
        name: "Corne (6-col, 42 keys)",
        width_u: 14.5,
        height_u: 4.75,
        keys: CORNE_6COL_KEYS,
    },
    KeyboardPreset {
        id: "us-ansi",
        name: "US (ANSI)",
        width_u: 16.0,
        height_u: 5.0,
        keys: US_ANSI_KEYS,
    },
    KeyboardPreset {
        id: "jis",
        name: "JIS (Japanese)",
        width_u: 16.0,
        height_u: 5.0,
        keys: JIS_KEYS,
    },
];

pub const DEFAULT_PRESET_ID: &str = "corne-6col";

/// Looks up a built-in preset by id, falling back to the default preset.
pub fn find_preset(id: &str) -> &'static KeyboardPreset {
    KEYBOARD_PRESETS
        .iter()
        .find(|preset| preset.id == id)
        .unwrap_or(&KEYBOARD_PRESETS[0])
}

/// Curated catalog of assignable target keys for the inspector picker.
pub const TARGET_KEYS: &[TargetKeyDef] = &[
    // Common modifiers & editing keys first for quick discovery
    TargetKeyDef { code: "Esc", label: "Escape" },
    TargetKeyDef { code: "Tab", label: "Tab" },
    TargetKeyDef { code: "CapsLock", label: "Caps Lock" },
    TargetKeyDef { code: "Backspace", label: "Backspace" },
    TargetKeyDef { code: "Enter", label: "Enter" },
    TargetKeyDef { code: "Space", label: "Space" },
    TargetKeyDef { code: "LeftCtrl", label: "Left Ctrl" },
    TargetKeyDef { code: "RightCtrl", label: "Right Ctrl" },
    TargetKeyDef { code: "LeftShift", label: "Left Shift" },
    TargetKeyDef { code: "RightShift", label: "Right Shift" },
    TargetKeyDef { code: "LeftAlt", label: "Left Alt" },
    TargetKeyDef { code: "RightAlt", label: "Right Alt" },
    TargetKeyDef { code: "LeftMeta", label: "Left Super / Gui" },
    TargetKeyDef { code: "RightMeta", label: "Right Super / Gui" },
    // Navigation
    TargetKeyDef { code: "Up", label: "Up Arrow" },
    TargetKeyDef { code: "Down", label: "Down Arrow" },
    TargetKeyDef { code: "Left", label: "Left Arrow" },
    TargetKeyDef { code: "Right", label: "Right Arrow" },
    TargetKeyDef { code: "Home", label: "Home" },
    TargetKeyDef { code: "End", label: "End" },
    TargetKeyDef { code: "PageUp", label: "Page Up" },
    TargetKeyDef { code: "PageDown", label: "Page Down" },
    TargetKeyDef { code: "Insert", label: "Insert" },
    TargetKeyDef { code: "Delete", label: "Delete" },
    // Letters
    TargetKeyDef { code: "A", label: "A" },
    TargetKeyDef { code: "B", label: "B" },
    TargetKeyDef { code: "C", label: "C" },
    TargetKeyDef { code: "D", label: "D" },
    TargetKeyDef { code: "E", label: "E" },
    TargetKeyDef { code: "F", label: "F" },
    TargetKeyDef { code: "G", label: "G" },
    TargetKeyDef { code: "H", label: "H" },
    TargetKeyDef { code: "I", label: "I" },
    TargetKeyDef { code: "J", label: "J" },
    TargetKeyDef { code: "K", label: "K" },
    TargetKeyDef { code: "L", label: "L" },
    TargetKeyDef { code: "M", label: "M" },
    TargetKeyDef { code: "N", label: "N" },
    TargetKeyDef { code: "O", label: "O" },
    TargetKeyDef { code: "P", label: "P" },
    TargetKeyDef { code: "Q", label: "Q" },
    TargetKeyDef { code: "R", label: "R" },
    TargetKeyDef { code: "S", label: "S" },
    TargetKeyDef { code: "T", label: "T" },
    TargetKeyDef { code: "U", label: "U" },
    TargetKeyDef { code: "V", label: "V" },
    TargetKeyDef { code: "W", label: "W" },
    TargetKeyDef { code: "X", label: "X" },
    TargetKeyDef { code: "Y", label: "Y" },
    TargetKeyDef { code: "Z", label: "Z" },
    // Digits
    TargetKeyDef { code: "Key1", label: "1" },
    TargetKeyDef { code: "Key2", label: "2" },
    TargetKeyDef { code: "Key3", label: "3" },
    TargetKeyDef { code: "Key4", label: "4" },
    TargetKeyDef { code: "Key5", label: "5" },
    TargetKeyDef { code: "Key6", label: "6" },
    TargetKeyDef { code: "Key7", label: "7" },
    TargetKeyDef { code: "Key8", label: "8" },
    TargetKeyDef { code: "Key9", label: "9" },
    TargetKeyDef { code: "Key0", label: "0" },
    // Symbols
    TargetKeyDef { code: "Grave", label: "Grave (` / Hankaku)" },
    TargetKeyDef { code: "Minus", label: "Minus (-)" },
    TargetKeyDef { code: "Equal", label: "Equal (= / ^)" },
    TargetKeyDef { code: "LeftBrace", label: "Left Brace ([ / @)" },
    TargetKeyDef { code: "RightBrace", label: "Right Brace (] / [)" },
    TargetKeyDef { code: "Backslash", label: "Backslash (\\ / ])" },
    TargetKeyDef { code: "Semicolon", label: "Semicolon (;)" },
    TargetKeyDef { code: "Apostrophe", label: "Apostrophe (' / :)" },
    TargetKeyDef { code: "Comma", label: "Comma (,)" },
    TargetKeyDef { code: "Dot", label: "Dot (.)" },
    TargetKeyDef { code: "Slash", label: "Slash (/)" },
    // JIS & IME keys
    TargetKeyDef { code: "Yen", label: "Yen (JIS)" },
    TargetKeyDef { code: "Ro", label: "Ro (JIS)" },
    TargetKeyDef { code: "Muhenkan", label: "Muhenkan (JIS)" },
    TargetKeyDef { code: "Henkan", label: "Henkan (JIS)" },
    TargetKeyDef { code: "KatakanaHiragana", label: "Katakana / Hiragana (JIS)" },
    TargetKeyDef { code: "ZenkakuHankaku", label: "Zenkaku / Hankaku" },
    TargetKeyDef { code: "Katakana", label: "Katakana" },
    TargetKeyDef { code: "Hiragana", label: "Hiragana" },
    // Function keys
    TargetKeyDef { code: "F1", label: "F1" },
    TargetKeyDef { code: "F2", label: "F2" },
    TargetKeyDef { code: "F3", label: "F3" },
    TargetKeyDef { code: "F4", label: "F4" },
    TargetKeyDef { code: "F5", label: "F5" },
    TargetKeyDef { code: "F6", label: "F6" },
    TargetKeyDef { code: "F7", label: "F7" },
    TargetKeyDef { code: "F8", label: "F8" },
    TargetKeyDef { code: "F9", label: "F9" },
    TargetKeyDef { code: "F10", label: "F10" },
    TargetKeyDef { code: "F11", label: "F11" },
    TargetKeyDef { code: "F12", label: "F12" },
    TargetKeyDef { code: "F13", label: "F13" },
    TargetKeyDef { code: "F14", label: "F14" },
    TargetKeyDef { code: "F15", label: "F15" },
    TargetKeyDef { code: "F16", label: "F16" },
    TargetKeyDef { code: "F17", label: "F17" },
    TargetKeyDef { code: "F18", label: "F18" },
    TargetKeyDef { code: "F19", label: "F19" },
    TargetKeyDef { code: "F20", label: "F20" },
    TargetKeyDef { code: "F21", label: "F21" },
    TargetKeyDef { code: "F22", label: "F22" },
    TargetKeyDef { code: "F23", label: "F23" },
    TargetKeyDef { code: "F24", label: "F24" },
    // Media & System
    TargetKeyDef { code: "Mute", label: "Mute" },
    TargetKeyDef { code: "VolumeDown", label: "Volume Down" },
    TargetKeyDef { code: "VolumeUp", label: "Volume Up" },
    TargetKeyDef { code: "PlayPause", label: "Play / Pause" },
    TargetKeyDef { code: "NextSong", label: "Next Track" },
    TargetKeyDef { code: "PreviousSong", label: "Previous Track" },
    TargetKeyDef { code: "Print", label: "Print Screen" },
    TargetKeyDef { code: "Pause", label: "Pause" },
    TargetKeyDef { code: "Menu", label: "Menu" },
    TargetKeyDef { code: "Compose", label: "Compose" },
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

/// Extracts effective single-key `from_key -> to_key` remaps for `scope`.
///
/// Only unconditional rules (`when: []`) match [`RemapScope::Local`], and only
/// single-condition `to_pc(name)` rules match [`RemapScope::Peer`].
pub fn scope_single_key_remaps(
    rules: &[RemapRule],
    scope: &RemapScope,
) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for rule in rules {
        if !scope.matches_conditions(&rule.when) {
            continue;
        }
        for action in &rule.actions {
            if let Some(remap_action::Kind::Remap(remap)) = &action.kind {
                map.insert(remap.from_key.clone(), remap.to_key.clone());
            }
        }
    }
    map
}

/// Sets `from_key -> to_key` in `scope`, preserving all unrelated rules and
/// non-single-key actions (such as `swap`, `map`, `tap_hold`, or conditional rules).
///
/// Assigning a key to itself clears any single-key remap for `from_key` in `scope`.
pub fn apply_single_key_remap(
    rules: &[RemapRule],
    scope: &RemapScope,
    from_key: &str,
    to_key: &str,
) -> Vec<RemapRule> {
    if from_key == to_key {
        return clear_single_key_remap(rules, scope, from_key);
    }

    let mut next = clear_single_key_remap(rules, scope, from_key);
    let existing_names: HashSet<String> = next.iter().map(|r| r.name.clone()).collect();
    let rule_name = unique_gui_rule_name(scope, from_key, &existing_names);

    next.push(RemapRule {
        name: rule_name,
        when: scope.to_conditions(),
        actions: vec![RemapAction {
            kind: Some(remap_action::Kind::Remap(RemapActionRemap {
                from_key: from_key.to_string(),
                to_key: to_key.to_string(),
            })),
        }],
    });
    next
}

/// Removes any single-key remap for `from_key` in `scope` while preserving all
/// other actions and all rules outside `scope`.
pub fn clear_single_key_remap(
    rules: &[RemapRule],
    scope: &RemapScope,
    from_key: &str,
) -> Vec<RemapRule> {
    let mut out = Vec::with_capacity(rules.len());
    for rule in rules {
        if !scope.matches_conditions(&rule.when) {
            out.push(rule.clone());
            continue;
        }

        let remaining_actions: Vec<RemapAction> = rule
            .actions
            .iter()
            .filter(|action| {
                !matches!(
                    &action.kind,
                    Some(remap_action::Kind::Remap(r)) if r.from_key == from_key
                )
            })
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

/// Removes all single-key remaps in `scope` while preserving non-single-key
/// actions (`swap`, `map`, `tap_hold`) and all rules outside `scope`.
pub fn clear_scope_remaps(rules: &[RemapRule], scope: &RemapScope) -> Vec<RemapRule> {
    let mut out = Vec::with_capacity(rules.len());
    for rule in rules {
        if !scope.matches_conditions(&rule.when) {
            out.push(rule.clone());
            continue;
        }

        let remaining_actions: Vec<RemapAction> = rule
            .actions
            .iter()
            .filter(|action| !matches!(&action.kind, Some(remap_action::Kind::Remap(_))))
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
    from_key: &str,
    existing: &HashSet<String>,
) -> String {
    let key_tok = sanitize_rule_token(from_key);
    let base = match scope {
        RemapScope::Local => format!("keymap-local-{key_tok}"),
        RemapScope::Peer(name) => format!("keymap-pc-{}-{key_tok}", sanitize_rule_token(name)),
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

/// Returns a short display label for a key code in the selected preset, falling
/// back to the canonical code itself.
pub fn key_display_label<'a>(preset: &KeyboardPreset, code: &'a str) -> &'a str {
    preset
        .keys
        .iter()
        .find(|k| k.code == code)
        .map(|k| k.label)
        .unwrap_or(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use omniput_proto::ipc_wire::ipc::{
        RemapActionMap, RemapActionSwap, RemapActionTapHold, remap_action_tap_hold,
    };

    fn rects_overlap(a: &PhysicalKeyDef, b: &PhysicalKeyDef) -> bool {
        const EPS: f32 = 1e-4;
        let x_overlap = a.x + EPS < b.x + b.w && b.x + EPS < a.x + a.w;
        let y_overlap = a.y + EPS < b.y + b.h && b.y + EPS < a.y + a.h;
        x_overlap && y_overlap
    }

    #[test]
    fn presets_have_valid_keycodes_positive_bounds_and_zero_overlaps() {
        assert_eq!(KEYBOARD_PRESETS.len(), 3);
        assert_eq!(KEYBOARD_PRESETS[0].id, "corne-6col");
        assert_eq!(KEYBOARD_PRESETS[0].keys.len(), 42);

        for preset in KEYBOARD_PRESETS {
            assert!(preset.width_u > 0.0, "preset {} width_u", preset.id);
            assert!(preset.height_u > 0.0, "preset {} height_u", preset.id);

            let mut seen_codes = HashSet::new();
            for (i, key) in preset.keys.iter().enumerate() {
                assert!(
                    KeyCode::from_name(key.code).is_some(),
                    "preset {} has invalid KeyCode: {}",
                    preset.id,
                    key.code
                );
                assert!(
                    seen_codes.insert(key.code),
                    "preset {} has duplicate key code: {}",
                    preset.id,
                    key.code
                );
                assert!(key.w > 0.0 && key.h > 0.0, "preset {} key {} dims", preset.id, key.code);
                assert!(
                    key.x >= 0.0 && key.y >= 0.0,
                    "preset {} key {} negative origin",
                    preset.id,
                    key.code
                );
                assert!(
                    key.x + key.w <= preset.width_u + 1e-4,
                    "preset {} key {} exceeds width_u ({} > {})",
                    preset.id,
                    key.code,
                    key.x + key.w,
                    preset.width_u
                );
                assert!(
                    key.y + key.h <= preset.height_u + 1e-4,
                    "preset {} key {} exceeds height_u ({} > {})",
                    preset.id,
                    key.code,
                    key.y + key.h,
                    preset.height_u
                );

                for other in &preset.keys[i + 1..] {
                    assert!(
                        !rects_overlap(key, other),
                        "preset {} keys {} and {} overlap",
                        preset.id,
                        key.code,
                        other.code
                    );
                }
            }
        }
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
        let tap_hold_rule = RemapRule {
            name: "space-mod".to_string(),
            when: vec![],
            actions: vec![RemapAction {
                kind: Some(remap_action::Kind::TapHold(RemapActionTapHold {
                    tap_key: "Space".to_string(),
                    hold: Some(remap_action_tap_hold::Hold::HoldKey("LeftShift".to_string())),
                    ms: 200,
                    has_ms: true,
                })),
            }],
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

        let initial = vec![
            swap_rule.clone(),
            tap_hold_rule.clone(),
            app_rule.clone(),
            peer_rule.clone(),
        ];

        // Remap CapsLock -> LeftCtrl locally
        let updated = apply_single_key_remap(&initial, &RemapScope::Local, "CapsLock", "LeftCtrl");
        let local_map = scope_single_key_remaps(&updated, &RemapScope::Local);
        assert_eq!(local_map.get("CapsLock").map(String::as_str), Some("LeftCtrl"));

        // Preserved rules must remain intact:
        // - mac-swap keeps its Swap action (its old CapsLock remap was replaced)
        let kept_swap = updated.iter().find(|r| r.name == "mac-swap").expect("mac-swap kept");
        assert_eq!(kept_swap.actions.len(), 1);
        assert!(matches!(
            kept_swap.actions[0].kind,
            Some(remap_action::Kind::Swap(_))
        ));
        assert!(updated.contains(&tap_hold_rule));
        assert!(updated.contains(&app_rule));
        assert!(updated.contains(&peer_rule));

        // Add a peer-scoped single-key remap
        let win_scope = RemapScope::Peer("win".to_string());
        let updated = apply_single_key_remap(&updated, &win_scope, "LeftMeta", "LeftCtrl");
        assert_eq!(
            scope_single_key_remaps(&updated, &win_scope)
                .get("LeftMeta")
                .map(String::as_str),
            Some("LeftCtrl")
        );
        // Local remap still intact
        assert_eq!(
            scope_single_key_remaps(&updated, &RemapScope::Local)
                .get("CapsLock")
                .map(String::as_str),
            Some("LeftCtrl")
        );

        // Clear local scope single-key remaps -> preserves swap, tap_hold, app_rule, and win scope
        let cleared = clear_scope_remaps(&updated, &RemapScope::Local);
        assert!(scope_single_key_remaps(&cleared, &RemapScope::Local).is_empty());
        assert!(cleared.iter().any(|r| r.name == "mac-swap"));
        assert!(cleared.contains(&tap_hold_rule));
        assert!(cleared.contains(&app_rule));
        assert!(cleared.contains(&peer_rule));
        assert_eq!(
            scope_single_key_remaps(&cleared, &win_scope)
                .get("LeftMeta")
                .map(String::as_str),
            Some("LeftCtrl")
        );
    }

    #[test]
    fn self_remap_clears_existing_remap() {
        let rules = apply_single_key_remap(&[], &RemapScope::Local, "CapsLock", "LeftCtrl");
        assert_eq!(rules.len(), 1);
        let cleared = apply_single_key_remap(&rules, &RemapScope::Local, "CapsLock", "CapsLock");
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
}
