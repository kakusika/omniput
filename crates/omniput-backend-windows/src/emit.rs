//! Synchronous Windows input injection backend (`EmitBackend`) built on
//! Win32 `SendInput`.

use std::cell::Cell;
use std::sync::Arc;

use omniput_backend::{Edge, EmitBackend, KeyRepeat, PointerMeasureTap};
use omniput_proto::{ButtonCode, Event, KeyCode, KeyState};

use crate::error::WindowsError;
use crate::geometry::{MonitorRect, center_placement_point, edge_placement_point};
use crate::scancode::{EmitKey, evdev_to_emit_key, evdev_to_win_button};
use crate::state::{DEFAULT_WINDOWS_KEY_REPEAT, EvdevBitset};
use crate::sys::{self, InputCmd, MAX_SEND_INPUT_BATCH};

/// Synchronous Windows input injection backend implementing [`EmitBackend`].
///
/// Tracks currently held keys and mouse buttons in stack-allocated
/// [`EvdevBitset`] structures (zero per-event heap allocation) so
/// [`EmitBackend::release_all`] cleanly releases all pressed inputs on focus
/// loss, timeout, or drop.
pub struct WindowsEmitBackend {
    monitors: Vec<MonitorRect>,
    held_keys: EvdevBitset,
    held_buttons: EvdevBitset,
    measure_tap: Option<Arc<PointerMeasureTap>>,
    _not_send: std::marker::PhantomData<Cell<()>>,
}

impl WindowsEmitBackend {
    /// Initializes a synchronous Windows input emitter.
    pub fn connect() -> Result<Self, WindowsError> {
        sys::enable_per_monitor_dpi();
        let mut monitors = Vec::with_capacity(8);
        sys::enumerate_monitors(&mut monitors)?;
        Ok(Self {
            monitors,
            held_keys: EvdevBitset::new(),
            held_buttons: EvdevBitset::new(),
            measure_tap: None,
            _not_send: std::marker::PhantomData,
        })
    }

    fn key_to_cmd(code: KeyCode, up: bool) -> Option<InputCmd> {
        match evdev_to_emit_key(code)? {
            EmitKey::ScanCode { scan, extended } => Some(InputCmd::KeyScan { scan, extended, up }),
            EmitKey::VirtualKey(vk) => Some(InputCmd::KeyVk { vk, up }),
        }
    }
}

impl Drop for WindowsEmitBackend {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

impl EmitBackend for WindowsEmitBackend {
    type Error = WindowsError;

    fn place_cursor(&mut self, edge: Edge, position: f64) -> Result<(), Self::Error> {
        sys::enumerate_monitors(&mut self.monitors)?;
        if let Some((_, (x, y))) = edge_placement_point(&self.monitors, edge, position) {
            sys::set_cursor_pos(x, y)?;
            if let Some(tap) = &self.measure_tap
                && tap.is_active()
                && let Ok((cx, cy)) = sys::cursor_pos()
            {
                tap.push_emit_anchor(cx, cy);
            }
        }
        Ok(())
    }

    fn center_cursor(&mut self) -> Result<(), Self::Error> {
        sys::enumerate_monitors(&mut self.monitors)?;
        let cur = sys::cursor_pos().ok();
        if let Some((_, (x, y))) = center_placement_point(&self.monitors, cur) {
            sys::set_cursor_pos(x, y)?;
            if let Some(tap) = &self.measure_tap
                && tap.is_active()
                && let Ok((cx, cy)) = sys::cursor_pos()
            {
                tap.push_emit_anchor(cx, cy);
            }
        }
        Ok(())
    }

    fn emit(&mut self, event: Event) -> Result<(), Self::Error> {
        match event {
            Event::Key { code, state } => {
                let Some(cmd) = Self::key_to_cmd(code, !state.is_pressed()) else {
                    return Ok(());
                };
                let was_held = self.held_keys.contains(code.raw());
                match state {
                    KeyState::Press => {
                        // Allow repeated Press events while held so synthesized
                        // key-downs generate Windows typematic repeat.
                        self.held_keys.insert(code.raw());
                    }
                    KeyState::Release => {
                        if !self.held_keys.remove(code.raw()) {
                            return Ok(());
                        }
                    }
                }
                if let Err(err) = sys::send_inputs(&[cmd]) {
                    // Revert held tracking if injection was rejected before applying.
                    match state {
                        KeyState::Press if !was_held => {
                            self.held_keys.remove(code.raw());
                        }
                        KeyState::Release => {
                            self.held_keys.insert(code.raw());
                        }
                        KeyState::Press => {}
                    }
                    return Err(err);
                }
            }
            Event::Button { code, state } => {
                let Some(button) = evdev_to_win_button(code) else {
                    return Ok(());
                };
                let changed = match state {
                    KeyState::Press => self.held_buttons.insert(code.raw()),
                    KeyState::Release => self.held_buttons.remove(code.raw()),
                };
                if !changed {
                    return Ok(());
                }
                let cmd = InputCmd::MouseButton {
                    button,
                    up: !state.is_pressed(),
                };
                if let Err(err) = sys::send_inputs(&[cmd]) {
                    match state {
                        KeyState::Press => {
                            self.held_buttons.remove(code.raw());
                        }
                        KeyState::Release => {
                            self.held_buttons.insert(code.raw());
                        }
                    }
                    return Err(err);
                }
            }
            Event::PointerMotion { dx, dy } => {
                if dx != 0 || dy != 0 {
                    sys::send_inputs(&[InputCmd::MouseMove { dx, dy }])?;
                }
            }
            Event::Scroll {
                vertical,
                horizontal,
            } => {
                if vertical != 0 || horizontal != 0 {
                    sys::send_inputs(&[InputCmd::MouseWheel {
                        vertical,
                        horizontal,
                    }])?;
                }
            }
        }
        Ok(())
    }

    fn release_all(&mut self) -> Result<(), Self::Error> {
        let mut batch = [InputCmd::MouseMove { dx: 0, dy: 0 }; MAX_SEND_INPUT_BATCH];
        let mut count = 0usize;
        let mut first_err: Option<WindowsError> = None;

        self.held_keys.for_each(|raw| {
            if let Some(cmd) = Self::key_to_cmd(KeyCode::from_raw(raw), true) {
                batch[count] = cmd;
                count += 1;
                if count == MAX_SEND_INPUT_BATCH {
                    if let Err(err) = sys::send_inputs(&batch[..count])
                        && first_err.is_none()
                    {
                        first_err = Some(err);
                    }
                    count = 0;
                }
            }
        });
        self.held_keys.clear();

        self.held_buttons.for_each(|raw| {
            if let Some(button) = evdev_to_win_button(ButtonCode::from_raw(raw)) {
                batch[count] = InputCmd::MouseButton { button, up: true };
                count += 1;
                if count == MAX_SEND_INPUT_BATCH {
                    if let Err(err) = sys::send_inputs(&batch[..count])
                        && first_err.is_none()
                    {
                        first_err = Some(err);
                    }
                    count = 0;
                }
            }
        });
        self.held_buttons.clear();

        if count > 0
            && let Err(err) = sys::send_inputs(&batch[..count])
            && first_err.is_none()
        {
            first_err = Some(err);
        }

        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    fn set_pointer_measure_tap(&mut self, tap: Option<Arc<PointerMeasureTap>>) {
        self.measure_tap = tap;
    }

    fn set_pointer_measuring(&mut self, active: bool) {
        if active
            && let Some(tap) = &self.measure_tap
            && let Ok((x, y)) = sys::cursor_pos()
        {
            tap.push_emit_anchor(x, y);
        }
    }

    fn key_repeat(&self) -> Option<KeyRepeat> {
        Some(sys::read_keyboard_repeat().unwrap_or(DEFAULT_WINDOWS_KEY_REPEAT))
    }

    fn is_key_held(&self, code: KeyCode) -> bool {
        self.held_keys.contains(code.raw())
    }
}
