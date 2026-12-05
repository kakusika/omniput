//! Hot-path input event types (`Copy`, allocation-free).

use crate::key::{ButtonCode, KeyCode};

/// Number of high-resolution scroll units in one standard wheel detent (notch).
///
/// Matches both Linux evdev `REL_WHEEL_HI_RES` / `REL_HWHEEL_HI_RES` and
/// Windows `WHEEL_DELTA` (`120`).
pub const SCROLL_DETENT: i32 = 120;

/// Press/release state for a physical key or pointer button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyState {
    Press,
    Release,
}

impl KeyState {
    /// Returns `true` if this state represents a press.
    #[must_use]
    pub const fn is_pressed(self) -> bool {
        matches!(self, Self::Press)
    }
}

/// Hot-path input event passed through capture, guard, remap stages, wire, and emit.
///
/// This type is strictly `Copy` with no heap allocations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Event {
    /// Keyboard key press or release using a Linux evdev `KEY_*` code.
    Key { code: KeyCode, state: KeyState },
    /// Pointer or stylus button press or release using a Linux evdev `BTN_*` code.
    Button { code: ButtonCode, state: KeyState },
    /// Unaccelerated relative pointer motion.
    PointerMotion { dx: i32, dy: i32 },
    /// Scroll delta in 1/120-detent units (`SCROLL_DETENT = 120`).
    ///
    /// Positive `vertical` is away from the user (up); positive `horizontal` is right.
    Scroll { vertical: i32, horizontal: i32 },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_is_copy_and_drop_free() {
        assert!(!std::mem::needs_drop::<Event>());
        let ev = Event::Key {
            code: KeyCode::A,
            state: KeyState::Press,
        };
        let copy = ev;
        assert_eq!(ev, copy);
    }
}
