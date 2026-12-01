//! Bidirectional Set 1 scan code <-> Linux evdev [`KeyCode`] and mouse
//! button translation tables.
//!
//! # Key design notes
//!
//! - **Physical key positions:** Per `tmtroot/architecture.tmt`, omniput
//!   transports physical Linux evdev key positions (`KEY_*`), not characters or
//!   virtual-key layout translations.
//! - **Pause vs NumLock (`0x45`):** In Windows `WH_KEYBOARD_LL`
//!   (`KBDLLHOOKSTRUCT`), **NumLock** arrives with `scanCode = 0x45` and
//!   `LLKHF_EXTENDED` **set** (`extended = true`), whereas **Pause** arrives
//!   with `scanCode = 0x45` and `LLKHF_EXTENDED` **clear** (`extended = false`).
//!   For injection via `SendInput`, Pause cannot be expressed as a 16-bit Set 1
//!   scan code (`E1 1D 45`), so [`evdev_to_emit_key`] emits [`EmitKey::VirtualKey`]
//!   with `VK_PAUSE` (`0x13`) without `KEYEVENTF_SCANCODE`.
//! - **PrintScreen:** `scanCode = 0x37` with `extended = true` (`E0 37`) maps
//!   to [`KeyCode::SYS_RQ`] (`99`), matching Linux evdev `KEY_SYSRQ`. Non-extended
//!   `0x37` is [`KeyCode::KP_ASTERISK`]. Alt+SysRq (`0x54`, non-extended) is
//!   also accepted on capture.
//! - **JIS keys:**
//!   - Top-left `半角/全角`: physical scan code `0x29` (`KeyCode::GRAVE`), which
//!     also accepts [`KeyCode::ZENKAKU_HANKAKU`] (`85`) on emit by mapping it to
//!     `0x29` so Japanese Windows (`kbd106.dll`) handles it regardless of which
//!     evdev code the sender emitted.
//!   - `カタカナ/ひらがな`: `0x70` <-> [`KeyCode::KATAKANA_HIRAGANA`] (`93`)
//!   - `ろ` (`\_`): `0x73` <-> [`KeyCode::RO`] (`89`)
//!   - `変換`: `0x79` <-> [`KeyCode::HENKAN`] (`92`)
//!   - `無変換`: `0x7B` <-> [`KeyCode::MUHENKAN`] (`94`)
//!   - `¥` (`|`): `0x7D` <-> [`KeyCode::YEN`] (`124`)

use omniput_proto::{ButtonCode, KeyCode};

/// Windows `LLKHF_EXTENDED` flag bit in `KBDLLHOOKSTRUCT::flags`.
pub const LLKHF_EXTENDED: u32 = 0x0001;

/// Windows `VK_CANCEL` virtual-key code (Ctrl+Break).
pub const VK_CANCEL: u16 = 0x0003;
/// Windows `VK_PAUSE` virtual-key code.
pub const VK_PAUSE: u16 = 0x0013;
/// Windows `VK_NUMLOCK` virtual-key code.
pub const VK_NUMLOCK: u16 = 0x0090;

/// Windows `XBUTTON1` mouse data value.
pub const WIN_XBUTTON1: u16 = 1;
/// Windows `XBUTTON2` mouse data value.
pub const WIN_XBUTTON2: u16 = 2;

/// How a [`KeyCode`] should be injected via Win32 `SendInput`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EmitKey {
    /// Inject using `KEYEVENTF_SCANCODE` (and `KEYEVENTF_EXTENDEDKEY` if
    /// `extended` is `true`).
    ScanCode { scan: u8, extended: bool },
    /// Inject using a Windows virtual-key code without `KEYEVENTF_SCANCODE`
    /// (used for `KeyCode::PAUSE` -> `VK_PAUSE`).
    VirtualKey(u16),
}

/// Canonical bidirectional Set 1 scan code <-> Linux evdev [`KeyCode`] table.
///
/// Every `(scan, extended)` pair and every `KeyCode` in this table is unique.
const SCAN_TABLE: &[(u8, bool, KeyCode)] = &[
    // Row 1: Esc + number row
    (0x01, false, KeyCode::ESC),
    (0x02, false, KeyCode::KEY_1),
    (0x03, false, KeyCode::KEY_2),
    (0x04, false, KeyCode::KEY_3),
    (0x05, false, KeyCode::KEY_4),
    (0x06, false, KeyCode::KEY_5),
    (0x07, false, KeyCode::KEY_6),
    (0x08, false, KeyCode::KEY_7),
    (0x09, false, KeyCode::KEY_8),
    (0x0A, false, KeyCode::KEY_9),
    (0x0B, false, KeyCode::KEY_0),
    (0x0C, false, KeyCode::MINUS),
    (0x0D, false, KeyCode::EQUAL),
    (0x0E, false, KeyCode::BACKSPACE),
    // Row 2: Tab + QWERTY
    (0x0F, false, KeyCode::TAB),
    (0x10, false, KeyCode::Q),
    (0x11, false, KeyCode::W),
    (0x12, false, KeyCode::E),
    (0x13, false, KeyCode::R),
    (0x14, false, KeyCode::T),
    (0x15, false, KeyCode::Y),
    (0x16, false, KeyCode::U),
    (0x17, false, KeyCode::I),
    (0x18, false, KeyCode::O),
    (0x19, false, KeyCode::P),
    (0x1A, false, KeyCode::LEFT_BRACE),
    (0x1B, false, KeyCode::RIGHT_BRACE),
    (0x1C, false, KeyCode::ENTER),
    // Row 3: Ctrl + ASDF
    (0x1D, false, KeyCode::LEFT_CTRL),
    (0x1E, false, KeyCode::A),
    (0x1F, false, KeyCode::S),
    (0x20, false, KeyCode::D),
    (0x21, false, KeyCode::F),
    (0x22, false, KeyCode::G),
    (0x23, false, KeyCode::H),
    (0x24, false, KeyCode::J),
    (0x25, false, KeyCode::K),
    (0x26, false, KeyCode::L),
    (0x27, false, KeyCode::SEMICOLON),
    (0x28, false, KeyCode::APOSTROPHE),
    (0x29, false, KeyCode::GRAVE),
    // Row 4: Shift + ZXCV
    (0x2A, false, KeyCode::LEFT_SHIFT),
    (0x2B, false, KeyCode::BACKSLASH),
    (0x2C, false, KeyCode::Z),
    (0x2D, false, KeyCode::X),
    (0x2E, false, KeyCode::C),
    (0x2F, false, KeyCode::V),
    (0x30, false, KeyCode::B),
    (0x31, false, KeyCode::N),
    (0x32, false, KeyCode::M),
    (0x33, false, KeyCode::COMMA),
    (0x34, false, KeyCode::DOT),
    (0x35, false, KeyCode::SLASH),
    (0x36, false, KeyCode::RIGHT_SHIFT),
    // Modifiers / Space / CapsLock / Numpad *
    (0x37, false, KeyCode::KP_ASTERISK),
    (0x38, false, KeyCode::LEFT_ALT),
    (0x39, false, KeyCode::SPACE),
    (0x3A, false, KeyCode::CAPS_LOCK),
    // Function keys F1..F10
    (0x3B, false, KeyCode::F1),
    (0x3C, false, KeyCode::F2),
    (0x3D, false, KeyCode::F3),
    (0x3E, false, KeyCode::F4),
    (0x3F, false, KeyCode::F5),
    (0x40, false, KeyCode::F6),
    (0x41, false, KeyCode::F7),
    (0x42, false, KeyCode::F8),
    (0x43, false, KeyCode::F9),
    (0x44, false, KeyCode::F10),
    // Pause (0x45 non-extended) vs NumLock (0x45 extended) and ScrollLock
    (0x45, false, KeyCode::PAUSE),
    (0x45, true, KeyCode::NUM_LOCK),
    (0x46, false, KeyCode::SCROLL_LOCK),
    // Numpad
    (0x47, false, KeyCode::KP_7),
    (0x48, false, KeyCode::KP_8),
    (0x49, false, KeyCode::KP_9),
    (0x4A, false, KeyCode::KP_MINUS),
    (0x4B, false, KeyCode::KP_4),
    (0x4C, false, KeyCode::KP_5),
    (0x4D, false, KeyCode::KP_6),
    (0x4E, false, KeyCode::KP_PLUS),
    (0x4F, false, KeyCode::KP_1),
    (0x50, false, KeyCode::KP_2),
    (0x51, false, KeyCode::KP_3),
    (0x52, false, KeyCode::KP_0),
    (0x53, false, KeyCode::KP_DOT),
    // ISO 102nd, F11..F24, Numpad =
    (0x56, false, KeyCode::ISO_102ND),
    (0x57, false, KeyCode::F11),
    (0x58, false, KeyCode::F12),
    (0x59, false, KeyCode::KP_EQUAL),
    (0x64, false, KeyCode::F13),
    (0x65, false, KeyCode::F14),
    (0x66, false, KeyCode::F15),
    (0x67, false, KeyCode::F16),
    (0x68, false, KeyCode::F17),
    (0x69, false, KeyCode::F18),
    (0x6A, false, KeyCode::F19),
    (0x6B, false, KeyCode::F20),
    (0x6C, false, KeyCode::F21),
    (0x6D, false, KeyCode::F22),
    (0x6E, false, KeyCode::F23),
    (0x76, false, KeyCode::F24),
    // JIS & Korean keys
    (0x70, false, KeyCode::KATAKANA_HIRAGANA),
    (0x71, false, KeyCode::HANJA),
    (0x72, false, KeyCode::HANGEUL),
    (0x73, false, KeyCode::RO),
    (0x77, false, KeyCode::HIRAGANA),
    (0x78, false, KeyCode::KATAKANA),
    (0x79, false, KeyCode::HENKAN),
    (0x7B, false, KeyCode::MUHENKAN),
    (0x7C, false, KeyCode::KP_JP_COMMA),
    (0x7D, false, KeyCode::YEN),
    (0x7E, false, KeyCode::KP_COMMA),
    // Extended (E0-prefixed) keys
    (0x10, true, KeyCode::PREVIOUS_SONG),
    (0x19, true, KeyCode::NEXT_SONG),
    (0x1C, true, KeyCode::KP_ENTER),
    (0x1D, true, KeyCode::RIGHT_CTRL),
    (0x20, true, KeyCode::MUTE),
    (0x22, true, KeyCode::PLAY_PAUSE),
    (0x24, true, KeyCode::STOP_CD),
    (0x2E, true, KeyCode::VOLUME_DOWN),
    (0x30, true, KeyCode::VOLUME_UP),
    (0x35, true, KeyCode::KP_SLASH),
    (0x37, true, KeyCode::SYS_RQ),
    (0x38, true, KeyCode::RIGHT_ALT),
    (0x47, true, KeyCode::HOME),
    (0x48, true, KeyCode::UP),
    (0x49, true, KeyCode::PAGE_UP),
    (0x4B, true, KeyCode::LEFT),
    (0x4D, true, KeyCode::RIGHT),
    (0x4F, true, KeyCode::END),
    (0x50, true, KeyCode::DOWN),
    (0x51, true, KeyCode::PAGE_DOWN),
    (0x52, true, KeyCode::INSERT),
    (0x53, true, KeyCode::DELETE),
    (0x5B, true, KeyCode::LEFT_META),
    (0x5C, true, KeyCode::RIGHT_META),
    (0x5D, true, KeyCode::COMPOSE),
    (0x5E, true, KeyCode::POWER),
];

/// Translates a Set 1 scan code and `extended` flag to a Linux evdev [`KeyCode`].
#[must_use]
pub fn scan_to_evdev(scan: u8, extended: bool) -> Option<KeyCode> {
    SCAN_TABLE
        .iter()
        .find(|&&(s, ext, _)| s == scan && ext == extended)
        .map(|&(_, _, code)| code)
}

/// Translates a Linux evdev [`KeyCode`] to its canonical Set 1 `(scan, extended)`
/// pair, if one exists in the table.
#[must_use]
pub fn evdev_to_scan(code: KeyCode) -> Option<(u8, bool)> {
    SCAN_TABLE
        .iter()
        .find(|&&(_, _, c)| c == code)
        .map(|&(s, ext, _)| (s, ext))
}

/// Translates a `WH_KEYBOARD_LL` (`KBDLLHOOKSTRUCT`) event into a Linux evdev
/// [`KeyCode`].
///
/// Handles Windows low-level hook quirks:
/// - `VK_PAUSE` (`0x13`) -> `KeyCode::PAUSE` even if a driver reports `scan = 0`.
/// - `VK_CANCEL` (`0x03`, Ctrl+Break, `0x46` extended) -> `KeyCode::PAUSE`.
/// - `VK_NUMLOCK` (`0x90`) with `scan = 0x45` -> `KeyCode::NUM_LOCK`.
/// - Alt+SysRq (`scan = 0x54`, non-extended) -> `KeyCode::SYS_RQ`.
/// - Right Shift reported with `LLKHF_EXTENDED` (`scan = 0x36`, extended) ->
///   `KeyCode::RIGHT_SHIFT`.
#[must_use]
pub fn ll_hook_to_evdev(scan: u32, flags: u32, vk: u32) -> Option<KeyCode> {
    let extended = (flags & LLKHF_EXTENDED) != 0;
    let vk16 = u16::try_from(vk).ok();
    let scan8 = u8::try_from(scan & 0xFF).ok()?;

    if vk16 == Some(VK_PAUSE) || vk16 == Some(VK_CANCEL) {
        return Some(KeyCode::PAUSE);
    }
    if vk16 == Some(VK_NUMLOCK) && scan8 == 0x45 {
        return Some(KeyCode::NUM_LOCK);
    }
    if scan8 == 0x54 && !extended {
        return Some(KeyCode::SYS_RQ);
    }
    if scan8 == 0x36 && extended {
        return Some(KeyCode::RIGHT_SHIFT);
    }

    scan_to_evdev(scan8, extended)
}

/// Translates a Linux evdev [`KeyCode`] into a Win32 `SendInput` [`EmitKey`].
///
/// - [`KeyCode::PAUSE`] is emitted via [`EmitKey::VirtualKey`] (`VK_PAUSE`)
///   without `KEYEVENTF_SCANCODE`.
/// - [`KeyCode::ZENKAKU_HANKAKU`] maps to Set 1 `0x29` (the physical top-left
///   `半角/全角` key in Windows `kbd106.dll`).
/// - [`KeyCode::MENU`] maps to extended `0x5D` (`Apps`), and
///   [`KeyCode::PRINT`] maps to extended `0x37` (`PrintScreen`) as emit
///   fallbacks.
#[must_use]
pub fn evdev_to_emit_key(code: KeyCode) -> Option<EmitKey> {
    match code {
        KeyCode::PAUSE => Some(EmitKey::VirtualKey(VK_PAUSE)),
        KeyCode::ZENKAKU_HANKAKU => Some(EmitKey::ScanCode {
            scan: 0x29,
            extended: false,
        }),
        KeyCode::MENU => Some(EmitKey::ScanCode {
            scan: 0x5D,
            extended: true,
        }),
        KeyCode::PRINT => Some(EmitKey::ScanCode {
            scan: 0x37,
            extended: true,
        }),
        _ => evdev_to_scan(code).map(|(scan, extended)| EmitKey::ScanCode { scan, extended }),
    }
}

/// Translates a Windows `XBUTTON1`/`XBUTTON2` `mouseData` high word to a
/// [`ButtonCode`].
#[must_use]
pub const fn xbutton_to_evdev(xbutton: u16) -> Option<ButtonCode> {
    match xbutton {
        WIN_XBUTTON1 => Some(ButtonCode::SIDE),
        WIN_XBUTTON2 => Some(ButtonCode::EXTRA),
        _ => None,
    }
}

/// Translates a [`ButtonCode`] to the Windows mouse button representation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WinMouseButton {
    Left,
    Right,
    Middle,
    X(u16),
}

/// Maps a Linux evdev [`ButtonCode`] to a [`WinMouseButton`].
#[must_use]
pub const fn evdev_to_win_button(code: ButtonCode) -> Option<WinMouseButton> {
    match code {
        ButtonCode::LEFT => Some(WinMouseButton::Left),
        ButtonCode::RIGHT => Some(WinMouseButton::Right),
        ButtonCode::MIDDLE => Some(WinMouseButton::Middle),
        ButtonCode::SIDE | ButtonCode::BACK => Some(WinMouseButton::X(WIN_XBUTTON1)),
        ButtonCode::EXTRA | ButtonCode::FORWARD => Some(WinMouseButton::X(WIN_XBUTTON2)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn scan_table_is_bijective_and_round_trips() {
        let mut scans = HashSet::new();
        let mut keys = HashSet::new();
        for &(scan, extended, key) in SCAN_TABLE {
            assert!(
                scans.insert((scan, extended)),
                "duplicate scan code ({scan:#x}, extended={extended})"
            );
            assert!(
                keys.insert(key),
                "duplicate evdev key in scan table: {key} ({})",
                key.raw()
            );
            assert_eq!(scan_to_evdev(scan, extended), Some(key));
            assert_eq!(evdev_to_scan(key), Some((scan, extended)));
        }
    }

    #[test]
    fn pause_and_numlock_disambiguate_by_extended_flag() {
        assert_eq!(scan_to_evdev(0x45, false), Some(KeyCode::PAUSE));
        assert_eq!(scan_to_evdev(0x45, true), Some(KeyCode::NUM_LOCK));

        assert_eq!(
            ll_hook_to_evdev(0x45, 0, u32::from(VK_PAUSE)),
            Some(KeyCode::PAUSE)
        );
        assert_eq!(
            ll_hook_to_evdev(0x45, LLKHF_EXTENDED, u32::from(VK_NUMLOCK)),
            Some(KeyCode::NUM_LOCK)
        );
        // Driver reporting scan=0 with VK_PAUSE or Ctrl+Break with VK_CANCEL.
        assert_eq!(
            ll_hook_to_evdev(0, 0, u32::from(VK_PAUSE)),
            Some(KeyCode::PAUSE)
        );
        assert_eq!(
            ll_hook_to_evdev(0x46, LLKHF_EXTENDED, u32::from(VK_CANCEL)),
            Some(KeyCode::PAUSE)
        );

        // Emit Pause via VK_PAUSE without scancode; NumLock via extended scancode 0x45.
        assert_eq!(
            evdev_to_emit_key(KeyCode::PAUSE),
            Some(EmitKey::VirtualKey(VK_PAUSE))
        );
        assert_eq!(
            evdev_to_emit_key(KeyCode::NUM_LOCK),
            Some(EmitKey::ScanCode {
                scan: 0x45,
                extended: true
            })
        );
    }

    #[test]
    fn print_screen_and_kp_asterisk_disambiguate_by_extended_flag() {
        assert_eq!(scan_to_evdev(0x37, false), Some(KeyCode::KP_ASTERISK));
        assert_eq!(scan_to_evdev(0x37, true), Some(KeyCode::SYS_RQ));
        // Alt+SysRq hardware Set 1 scan code.
        assert_eq!(ll_hook_to_evdev(0x54, 0, 0x2C), Some(KeyCode::SYS_RQ));
        assert_eq!(
            evdev_to_emit_key(KeyCode::SYS_RQ),
            Some(EmitKey::ScanCode {
                scan: 0x37,
                extended: true
            })
        );
    }

    #[test]
    fn extended_nav_and_numpad_pairs_round_trip() {
        let pairs = [
            (0x1C, KeyCode::ENTER, KeyCode::KP_ENTER),
            (0x1D, KeyCode::LEFT_CTRL, KeyCode::RIGHT_CTRL),
            (0x35, KeyCode::SLASH, KeyCode::KP_SLASH),
            (0x38, KeyCode::LEFT_ALT, KeyCode::RIGHT_ALT),
            (0x47, KeyCode::KP_7, KeyCode::HOME),
            (0x48, KeyCode::KP_8, KeyCode::UP),
            (0x49, KeyCode::KP_9, KeyCode::PAGE_UP),
            (0x4B, KeyCode::KP_4, KeyCode::LEFT),
            (0x4D, KeyCode::KP_6, KeyCode::RIGHT),
            (0x4F, KeyCode::KP_1, KeyCode::END),
            (0x50, KeyCode::KP_2, KeyCode::DOWN),
            (0x51, KeyCode::KP_3, KeyCode::PAGE_DOWN),
            (0x52, KeyCode::KP_0, KeyCode::INSERT),
            (0x53, KeyCode::KP_DOT, KeyCode::DELETE),
        ];

        for (scan, base, ext) in pairs {
            assert_eq!(scan_to_evdev(scan, false), Some(base));
            assert_eq!(scan_to_evdev(scan, true), Some(ext));
            assert_eq!(
                evdev_to_emit_key(base),
                Some(EmitKey::ScanCode {
                    scan,
                    extended: false
                })
            );
            assert_eq!(
                evdev_to_emit_key(ext),
                Some(EmitKey::ScanCode {
                    scan,
                    extended: true
                })
            );
        }
    }

    #[test]
    fn jis_keys_translate_in_both_directions() {
        // 半角/全角 physical key is 0x29 (GRAVE); ZENKAKU_HANKAKU also emits 0x29.
        assert_eq!(scan_to_evdev(0x29, false), Some(KeyCode::GRAVE));
        assert_eq!(
            evdev_to_emit_key(KeyCode::GRAVE),
            Some(EmitKey::ScanCode {
                scan: 0x29,
                extended: false
            })
        );
        assert_eq!(
            evdev_to_emit_key(KeyCode::ZENKAKU_HANKAKU),
            Some(EmitKey::ScanCode {
                scan: 0x29,
                extended: false
            })
        );

        let jis = [
            (0x70, KeyCode::KATAKANA_HIRAGANA),
            (0x73, KeyCode::RO),
            (0x79, KeyCode::HENKAN),
            (0x7B, KeyCode::MUHENKAN),
            (0x7D, KeyCode::YEN),
            (0x77, KeyCode::HIRAGANA),
            (0x78, KeyCode::KATAKANA),
            (0x7C, KeyCode::KP_JP_COMMA),
        ];
        for (scan, key) in jis {
            assert_eq!(scan_to_evdev(scan, false), Some(key));
            assert_eq!(
                evdev_to_emit_key(key),
                Some(EmitKey::ScanCode {
                    scan,
                    extended: false
                })
            );
        }
    }

    #[test]
    fn mouse_buttons_round_trip() {
        assert_eq!(xbutton_to_evdev(WIN_XBUTTON1), Some(ButtonCode::SIDE));
        assert_eq!(xbutton_to_evdev(WIN_XBUTTON2), Some(ButtonCode::EXTRA));
        assert_eq!(xbutton_to_evdev(3), None);

        assert_eq!(
            evdev_to_win_button(ButtonCode::LEFT),
            Some(WinMouseButton::Left)
        );
        assert_eq!(
            evdev_to_win_button(ButtonCode::RIGHT),
            Some(WinMouseButton::Right)
        );
        assert_eq!(
            evdev_to_win_button(ButtonCode::MIDDLE),
            Some(WinMouseButton::Middle)
        );
        assert_eq!(
            evdev_to_win_button(ButtonCode::SIDE),
            Some(WinMouseButton::X(WIN_XBUTTON1))
        );
        assert_eq!(
            evdev_to_win_button(ButtonCode::EXTRA),
            Some(WinMouseButton::X(WIN_XBUTTON2))
        );
    }
}
