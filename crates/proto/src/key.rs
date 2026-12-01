//! Named Linux evdev key and pointer button codes.
//!
//! Configuration and user-facing rules always refer to keys by canonical name
//! (e.g. `CapsLock`, `LeftCtrl`, `N`), never by numeric code. The wire protocol
//! and hot-path [`crate::event::Event`] values use the underlying `u16` Linux
//! evdev constants directly.

use std::fmt;

/// Physical keyboard key identified by a Linux evdev `KEY_*` code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct KeyCode(u16);

impl KeyCode {
    /// Wraps a raw Linux evdev `KEY_*` code.
    #[must_use]
    pub const fn from_raw(code: u16) -> Self {
        Self(code)
    }

    /// Returns the underlying Linux evdev `KEY_*` code.
    #[must_use]
    pub const fn raw(self) -> u16 {
        self.0
    }

    /// Resolves a canonical PascalCase key name (e.g. `"CapsLock"`, `"LeftCtrl"`)
    /// to its Linux evdev [`KeyCode`].
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        KEY_TABLE
            .iter()
            .find(|(entry_name, _)| *entry_name == name)
            .map(|(_, code)| *code)
    }

    /// Returns the canonical PascalCase name for this key code, if known.
    #[must_use]
    pub fn name(self) -> Option<&'static str> {
        KEY_TABLE
            .iter()
            .find(|(_, code)| *code == self)
            .map(|(name, _)| *name)
    }
}

impl fmt::Display for KeyCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.name() {
            Some(name) => f.write_str(name),
            None => write!(f, "Key({})", self.0),
        }
    }
}

/// Pointer or stylus button identified by a Linux evdev `BTN_*` code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ButtonCode(u16);

impl ButtonCode {
    /// Wraps a raw Linux evdev `BTN_*` code.
    #[must_use]
    pub const fn from_raw(code: u16) -> Self {
        Self(code)
    }

    /// Returns the underlying Linux evdev `BTN_*` code.
    #[must_use]
    pub const fn raw(self) -> u16 {
        self.0
    }

    /// Resolves a canonical PascalCase button name (e.g. `"BtnLeft"`)
    /// to its Linux evdev [`ButtonCode`].
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        BUTTON_TABLE
            .iter()
            .find(|(entry_name, _)| *entry_name == name)
            .map(|(_, code)| *code)
    }

    /// Returns the canonical PascalCase name for this button code, if known.
    #[must_use]
    pub fn name(self) -> Option<&'static str> {
        BUTTON_TABLE
            .iter()
            .find(|(_, code)| *code == self)
            .map(|(name, _)| *name)
    }
}

impl fmt::Display for ButtonCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.name() {
            Some(name) => f.write_str(name),
            None => write!(f, "Button({:#x})", self.0),
        }
    }
}

macro_rules! define_keys {
    ($($ident:ident => $name:literal = $code:expr),* $(,)?) => {
        impl KeyCode {
            $(pub const $ident: Self = Self($code);)*
        }

        const KEY_TABLE: &[(&str, KeyCode)] = &[
            $(($name, KeyCode::$ident),)*
        ];
    };
}

macro_rules! define_buttons {
    ($($ident:ident => $name:literal = $code:expr),* $(,)?) => {
        impl ButtonCode {
            $(pub const $ident: Self = Self($code);)*
        }

        const BUTTON_TABLE: &[(&str, ButtonCode)] = &[
            $(($name, ButtonCode::$ident),)*
        ];
    };
}

// Numeric constants verified against Linux `uapi/linux/input-event-codes.h`.
define_keys! {
    ESC => "Esc" = 1,
    KEY_1 => "Key1" = 2,
    KEY_2 => "Key2" = 3,
    KEY_3 => "Key3" = 4,
    KEY_4 => "Key4" = 5,
    KEY_5 => "Key5" = 6,
    KEY_6 => "Key6" = 7,
    KEY_7 => "Key7" = 8,
    KEY_8 => "Key8" = 9,
    KEY_9 => "Key9" = 10,
    KEY_0 => "Key0" = 11,
    MINUS => "Minus" = 12,
    EQUAL => "Equal" = 13,
    BACKSPACE => "Backspace" = 14,
    TAB => "Tab" = 15,
    Q => "Q" = 16,
    W => "W" = 17,
    E => "E" = 18,
    R => "R" = 19,
    T => "T" = 20,
    Y => "Y" = 21,
    U => "U" = 22,
    I => "I" = 23,
    O => "O" = 24,
    P => "P" = 25,
    LEFT_BRACE => "LeftBrace" = 26,
    RIGHT_BRACE => "RightBrace" = 27,
    ENTER => "Enter" = 28,
    LEFT_CTRL => "LeftCtrl" = 29,
    A => "A" = 30,
    S => "S" = 31,
    D => "D" = 32,
    F => "F" = 33,
    G => "G" = 34,
    H => "H" = 35,
    J => "J" = 36,
    K => "K" = 37,
    L => "L" = 38,
    SEMICOLON => "Semicolon" = 39,
    APOSTROPHE => "Apostrophe" = 40,
    GRAVE => "Grave" = 41,
    LEFT_SHIFT => "LeftShift" = 42,
    BACKSLASH => "Backslash" = 43,
    Z => "Z" = 44,
    X => "X" = 45,
    C => "C" = 46,
    V => "V" = 47,
    B => "B" = 48,
    N => "N" = 49,
    M => "M" = 50,
    COMMA => "Comma" = 51,
    DOT => "Dot" = 52,
    SLASH => "Slash" = 53,
    RIGHT_SHIFT => "RightShift" = 54,
    KP_ASTERISK => "KpAsterisk" = 55,
    LEFT_ALT => "LeftAlt" = 56,
    SPACE => "Space" = 57,
    CAPS_LOCK => "CapsLock" = 58,
    F1 => "F1" = 59,
    F2 => "F2" = 60,
    F3 => "F3" = 61,
    F4 => "F4" = 62,
    F5 => "F5" = 63,
    F6 => "F6" = 64,
    F7 => "F7" = 65,
    F8 => "F8" = 66,
    F9 => "F9" = 67,
    F10 => "F10" = 68,
    NUM_LOCK => "NumLock" = 69,
    SCROLL_LOCK => "ScrollLock" = 70,
    KP_7 => "Kp7" = 71,
    KP_8 => "Kp8" = 72,
    KP_9 => "Kp9" = 73,
    KP_MINUS => "KpMinus" = 74,
    KP_4 => "Kp4" = 75,
    KP_5 => "Kp5" = 76,
    KP_6 => "Kp6" = 77,
    KP_PLUS => "KpPlus" = 78,
    KP_1 => "Kp1" = 79,
    KP_2 => "Kp2" = 80,
    KP_3 => "Kp3" = 81,
    KP_0 => "Kp0" = 82,
    KP_DOT => "KpDot" = 83,
    ZENKAKU_HANKAKU => "ZenkakuHankaku" = 85,
    ISO_102ND => "Iso102nd" = 86,
    F11 => "F11" = 87,
    F12 => "F12" = 88,
    RO => "Ro" = 89,
    KATAKANA => "Katakana" = 90,
    HIRAGANA => "Hiragana" = 91,
    HENKAN => "Henkan" = 92,
    KATAKANA_HIRAGANA => "KatakanaHiragana" = 93,
    MUHENKAN => "Muhenkan" = 94,
    KP_JP_COMMA => "KpJpComma" = 95,
    KP_ENTER => "KpEnter" = 96,
    RIGHT_CTRL => "RightCtrl" = 97,
    KP_SLASH => "KpSlash" = 98,
    SYS_RQ => "SysRq" = 99,
    RIGHT_ALT => "RightAlt" = 100,
    HOME => "Home" = 102,
    UP => "Up" = 103,
    PAGE_UP => "PageUp" = 104,
    LEFT => "Left" = 105,
    RIGHT => "Right" = 106,
    END => "End" = 107,
    DOWN => "Down" = 108,
    PAGE_DOWN => "PageDown" = 109,
    INSERT => "Insert" = 110,
    DELETE => "Delete" = 111,
    MUTE => "Mute" = 113,
    VOLUME_DOWN => "VolumeDown" = 114,
    VOLUME_UP => "VolumeUp" = 115,
    POWER => "Power" = 116,
    KP_EQUAL => "KpEqual" = 117,
    PAUSE => "Pause" = 119,
    KP_COMMA => "KpComma" = 121,
    HANGEUL => "Hangeul" = 122,
    HANJA => "Hanja" = 123,
    YEN => "Yen" = 124,
    LEFT_META => "LeftMeta" = 125,
    RIGHT_META => "RightMeta" = 126,
    COMPOSE => "Compose" = 127,
    MENU => "Menu" = 139,
    NEXT_SONG => "NextSong" = 163,
    PLAY_PAUSE => "PlayPause" = 164,
    PREVIOUS_SONG => "PreviousSong" = 165,
    STOP_CD => "StopCd" = 166,
    F13 => "F13" = 183,
    F14 => "F14" = 184,
    F15 => "F15" = 185,
    F16 => "F16" = 186,
    F17 => "F17" = 187,
    F18 => "F18" = 188,
    F19 => "F19" = 189,
    F20 => "F20" = 190,
    F21 => "F21" = 191,
    F22 => "F22" = 192,
    F23 => "F23" = 193,
    F24 => "F24" = 194,
    PRINT => "Print" = 210,
}

define_buttons! {
    LEFT => "BtnLeft" = 0x110,
    RIGHT => "BtnRight" = 0x111,
    MIDDLE => "BtnMiddle" = 0x112,
    SIDE => "BtnSide" = 0x113,
    EXTRA => "BtnExtra" = 0x114,
    FORWARD => "BtnForward" = 0x115,
    BACK => "BtnBack" = 0x116,
    TASK => "BtnTask" = 0x117,
    TOUCH => "BtnTouch" = 0x14a,
    STYLUS => "BtnStylus" = 0x14b,
    STYLUS2 => "BtnStylus2" = 0x14c,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn key_table_has_unique_names_and_codes() {
        let mut names = HashSet::new();
        let mut codes = HashSet::new();
        for &(name, code) in KEY_TABLE {
            assert!(names.insert(name), "duplicate key name: {name}");
            assert!(codes.insert(code), "duplicate key code: {}", code.raw());
            assert_eq!(KeyCode::from_name(name), Some(code));
            assert_eq!(code.name(), Some(name));
        }
    }

    #[test]
    fn button_table_has_unique_names_and_codes() {
        let mut names = HashSet::new();
        let mut codes = HashSet::new();
        for &(name, code) in BUTTON_TABLE {
            assert!(names.insert(name), "duplicate button name: {name}");
            assert!(codes.insert(code), "duplicate button code: {}", code.raw());
            assert_eq!(ButtonCode::from_name(name), Some(code));
            assert_eq!(code.name(), Some(name));
        }
    }

    #[test]
    fn architecture_example_keys_resolve() {
        assert_eq!(KeyCode::from_name("CapsLock"), Some(KeyCode::CAPS_LOCK));
        assert_eq!(KeyCode::from_name("Esc"), Some(KeyCode::ESC));
        assert_eq!(KeyCode::from_name("LeftCtrl"), Some(KeyCode::LEFT_CTRL));
        assert_eq!(KeyCode::from_name("LeftMeta"), Some(KeyCode::LEFT_META));
        assert_eq!(KeyCode::from_name("N"), Some(KeyCode::N));
        assert_eq!(KeyCode::from_name("P"), Some(KeyCode::P));
        assert_eq!(KeyCode::from_name("Down"), Some(KeyCode::DOWN));
        assert_eq!(KeyCode::from_name("Up"), Some(KeyCode::UP));
    }

    #[test]
    fn numeric_strings_do_not_resolve_as_key_names() {
        assert_eq!(KeyCode::from_name("58"), None);
        assert_eq!(KeyCode::from_name("0"), None);
    }
}
