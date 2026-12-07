//! Layer-aware keymap and tap-hold stage (`KeymapStage`).
//!
//! Implements a QMK-style layer stack with deterministic, zero-allocation
//! hot-path event processing:
//!
//! - Layer `0` ([`BASE_LAYER`]) is always active at the bottom of the stack;
//!   layers `1..MAX_LAYERS` can be activated momentarily (`MO` / tap-hold
//!   [`HoldAction::MomentaryLayer`]) or toggled (`TG`).
//! - Higher active layer indices take precedence over lower ones;
//!   [`KeyBinding::Transparent`] (or an unbound key) falls through to the next
//!   lower active layer, and finally to the raw physical [`KeyCode`].
//! - [`KeyBinding::TapHold`] supports timeout-based hold (`on_tick`), quick
//!   tap and fast-roll typing, and permissive hold (another key pressed and
//!   released while the tap-hold key is still held).
//! - Physical key releases always release the exact output key or momentary
//!   layer that the physical key originally activated, even if layers changed
//!   while the key was held.

use std::time::{Duration, Instant};

use omniput_proto::{Event, KeyCode, KeyState};

use crate::{FocusChange, Stage, StageCx};

/// Layer identifier (`0` is [`BASE_LAYER`], valid range `0..MAX_LAYERS`).
pub type LayerId = u8;

/// Base layer index, always active at the bottom of the layer stack.
pub const BASE_LAYER: LayerId = 0;

/// Maximum number of layers supported by [`KeymapStage`] (including [`BASE_LAYER`]).
pub const MAX_LAYERS: usize = 16;

/// Default tap-hold timeout in milliseconds when `timeout_ms` is `0`.
pub const DEFAULT_TAP_HOLD_TIMEOUT_MS: u32 = 200;

/// Maximum number of simultaneously held physical keys tracked on the stack.
const MAX_ACTIVE_KEYS: usize = 32;

/// Maximum number of keyboard events buffered while a tap-hold decision is pending.
const MAX_PENDING_EVENTS: usize = 32;

/// Action executed when a [`KeyBinding::TapHold`] key resolves as a hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HoldAction {
    /// Emit and hold an output key while the physical key stays down.
    Key(KeyCode),
    /// Momentarily activate a layer while the physical key stays down.
    MomentaryLayer(LayerId),
}

/// Binding for a physical key on a layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyBinding {
    /// Fall through to the next lower active layer, or to the raw physical key.
    Transparent,
    /// Map the physical key to a single output key.
    Remap(KeyCode),
    /// Dual-role key: emits `tap` on quick tap, or `hold` on timeout / permissive hold.
    TapHold {
        tap: KeyCode,
        hold: HoldAction,
        /// Hold timeout in milliseconds (`0` uses [`DEFAULT_TAP_HOLD_TIMEOUT_MS`]).
        timeout_ms: u32,
    },
    /// Momentarily activate `LayerId` while the physical key is held (`MO`).
    MomentaryLayer(LayerId),
    /// Toggle `LayerId` on or off on each physical key press (`TG`).
    ToggleLayer(LayerId),
}

/// Builder for constructing an immutable-layout [`KeymapStage`] off the hot path.
#[derive(Debug, Clone)]
pub struct KeymapBuilder {
    layers: [Vec<(KeyCode, KeyBinding)>; MAX_LAYERS],
}

impl Default for KeymapBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl KeymapBuilder {
    /// Creates an empty builder with no bindings on any layer.
    #[must_use]
    pub fn new() -> Self {
        Self {
            layers: std::array::from_fn(|_| Vec::new()),
        }
    }

    /// Binds `key` on `layer` to `binding`.
    ///
    /// If `key` was already bound on `layer`, the newer binding replaces it.
    /// Out-of-range layer IDs (`>= MAX_LAYERS`) are ignored.
    pub fn bind(&mut self, layer: LayerId, key: KeyCode, binding: KeyBinding) -> &mut Self {
        let idx = usize::from(layer);
        if idx < MAX_LAYERS {
            let entries = &mut self.layers[idx];
            if let Some((_, existing)) = entries.iter_mut().find(|(k, _)| *k == key) {
                *existing = binding;
            } else {
                entries.push((key, binding));
            }
        }
        self
    }

    /// Convenience helper to bind `key` on [`BASE_LAYER`].
    pub fn bind_base(&mut self, key: KeyCode, binding: KeyBinding) -> &mut Self {
        self.bind(BASE_LAYER, key, binding)
    }

    /// Finalizes the keymap into a [`KeymapStage`] ready for hot-path execution.
    #[must_use]
    pub fn build(self) -> KeymapStage {
        let layers = self.layers.map(|mut entries| {
            entries.sort_unstable_by_key(|(code, _)| *code);
            entries.into_boxed_slice()
        });
        KeymapStage {
            layers,
            momentary_refs: [0; MAX_LAYERS],
            toggled_mask: 0,
            active_keys: [ActiveKey::EMPTY; MAX_ACTIVE_KEYS],
            active_len: 0,
            pending: None,
            pending_buf: [None; MAX_PENDING_EVENTS],
            pending_len: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveAction {
    OutputKey(KeyCode),
    MomentaryLayer(LayerId),
    NoOp,
}

#[derive(Debug, Clone, Copy)]
struct ActiveKey {
    physical: KeyCode,
    action: ActiveAction,
}

impl ActiveKey {
    const EMPTY: Self = Self {
        physical: KeyCode::from_raw(0),
        action: ActiveAction::NoOp,
    };
}

#[derive(Debug, Clone, Copy)]
struct PendingTapHold {
    physical: KeyCode,
    tap: KeyCode,
    hold: HoldAction,
    deadline: Instant,
}

#[derive(Debug, Clone, Copy)]
struct BufferedKeyEvent {
    code: KeyCode,
    state: KeyState,
    timestamp: Instant,
}

/// QMK-style layered keymap and tap-hold [`Stage`].
///
/// All hot-path methods (`on_event`, `on_event_at`, `on_tick`, `next_deadline`,
/// and `on_focus_change`) perform zero heap allocations and never block.
#[derive(Debug, Clone)]
pub struct KeymapStage {
    layers: [Box<[(KeyCode, KeyBinding)]>; MAX_LAYERS],
    momentary_refs: [u8; MAX_LAYERS],
    toggled_mask: u16,
    active_keys: [ActiveKey; MAX_ACTIVE_KEYS],
    active_len: usize,
    pending: Option<PendingTapHold>,
    pending_buf: [Option<BufferedKeyEvent>; MAX_PENDING_EVENTS],
    pending_len: usize,
}

impl Default for KeymapStage {
    fn default() -> Self {
        Self::new()
    }
}

impl KeymapStage {
    /// Creates an empty pass-through keymap stage.
    #[must_use]
    pub fn new() -> Self {
        KeymapBuilder::new().build()
    }

    /// Returns a [`KeymapBuilder`] for configuring layer bindings.
    #[must_use]
    pub fn builder() -> KeymapBuilder {
        KeymapBuilder::new()
    }

    /// Returns whether `layer` is currently active.
    ///
    /// [`BASE_LAYER`] is always active. Out-of-range layer IDs return `false`.
    #[must_use]
    pub fn is_layer_active(&self, layer: LayerId) -> bool {
        if layer == BASE_LAYER {
            return true;
        }
        let idx = usize::from(layer);
        if idx >= MAX_LAYERS {
            return false;
        }
        self.momentary_refs[idx] > 0 || (self.toggled_mask & (1u16 << layer)) != 0
    }

    /// Returns a bitmask of all currently active layers (bit `0` is always set).
    #[must_use]
    pub fn active_layer_mask(&self) -> u16 {
        let mut mask = 1u16 | self.toggled_mask;
        for (idx, &refs) in self.momentary_refs.iter().enumerate().skip(1) {
            if refs > 0 {
                mask |= 1u16 << idx;
            }
        }
        mask
    }

    /// Returns `true` if a tap-hold key is currently awaiting resolution.
    #[must_use]
    pub const fn has_pending_tap_hold(&self) -> bool {
        self.pending.is_some()
    }

    /// Processes a single event at an explicit timestamp `now`.
    ///
    /// [`Stage::on_event`] delegates here with `Instant::now()`. Exposing `now`
    /// allows deterministic testing without wall-clock sleeps.
    pub fn on_event_at(&mut self, ev: Event, now: Instant, cx: &mut StageCx) {
        // Non-keyboard events never participate in layer or tap-hold state and
        // pass through immediately so high-frequency pointer motion never fills
        // the pending key buffer.
        let Event::Key { code, state } = ev else {
            cx.emit(ev);
            return;
        };

        // Resolve any expired pending tap-hold before handling the new event.
        self.resolve_expired_pending(now, cx);
        self.process_key_event(code, state, now, cx);
    }

    fn resolve_expired_pending(&mut self, now: Instant, cx: &mut StageCx) {
        while let Some(pending) = self.pending {
            if now >= pending.deadline {
                self.resolve_pending_as_hold(cx);
            } else {
                break;
            }
        }
    }

    fn process_key_event(
        &mut self,
        code: KeyCode,
        state: KeyState,
        now: Instant,
        cx: &mut StageCx,
    ) {
        if let Some(pending) = self.pending {
            self.process_key_while_pending(pending, code, state, now, cx);
            return;
        }

        match state {
            KeyState::Press => self.handle_press_immediate(code, now, cx),
            KeyState::Release => self.handle_release_immediate(code, cx),
        }
    }

    fn process_key_while_pending(
        &mut self,
        pending: PendingTapHold,
        code: KeyCode,
        state: KeyState,
        now: Instant,
        cx: &mut StageCx,
    ) {
        if code == pending.physical {
            match state {
                // Ignore OS typematic repeat while the tap-hold key is undecided.
                KeyState::Press => {}
                // Case B: Released before timeout -> resolve as Tap, then replay buffered events.
                KeyState::Release => {
                    self.pending = None;
                    cx.emit(Event::Key {
                        code: pending.tap,
                        state: KeyState::Press,
                    });
                    cx.emit(Event::Key {
                        code: pending.tap,
                        state: KeyState::Release,
                    });
                    self.flush_pending_buf(cx);
                }
            }
            return;
        }

        // If `code` was already held before the tap-hold key was pressed, handle it
        // immediately so releasing a previously held key never triggers permissive hold.
        if self.find_active_index(code).is_some() {
            match state {
                KeyState::Press => self.handle_press_immediate(code, now, cx),
                KeyState::Release => self.handle_release_immediate(code, cx),
            }
            return;
        }

        match state {
            KeyState::Press => {
                // Ignore typematic repeat of a key already buffered as pressed.
                if self.pending_buf_has_press(code) {
                    return;
                }
                if self.pending_len < MAX_PENDING_EVENTS {
                    self.pending_buf[self.pending_len] = Some(BufferedKeyEvent {
                        code,
                        state: KeyState::Press,
                        timestamp: now,
                    });
                    self.pending_len += 1;
                } else {
                    // Buffer full: resolve as hold so we never drop an event.
                    self.resolve_pending_as_hold(cx);
                    self.process_key_event(code, state, now, cx);
                }
            }
            KeyState::Release => {
                if self.pending_buf_has_press(code) {
                    // Case C: Permissive hold — another key was pressed AND released
                    // while the tap-hold key is still held.
                    if self.pending_len < MAX_PENDING_EVENTS {
                        self.pending_buf[self.pending_len] = Some(BufferedKeyEvent {
                            code,
                            state: KeyState::Release,
                            timestamp: now,
                        });
                        self.pending_len += 1;
                        self.resolve_pending_as_hold(cx);
                    } else {
                        self.resolve_pending_as_hold(cx);
                        self.process_key_event(code, state, now, cx);
                    }
                } else {
                    // Unmatched release of an untracked key: pass through unchanged.
                    cx.emit(Event::Key { code, state });
                }
            }
        }
    }

    fn resolve_pending_as_hold(&mut self, cx: &mut StageCx) {
        let Some(pending) = self.pending.take() else {
            return;
        };

        match pending.hold {
            HoldAction::Key(hold_code) => {
                self.record_active(pending.physical, ActiveAction::OutputKey(hold_code));
                cx.emit(Event::Key {
                    code: hold_code,
                    state: KeyState::Press,
                });
            }
            HoldAction::MomentaryLayer(layer) => {
                self.activate_momentary(layer);
                self.record_active(pending.physical, ActiveAction::MomentaryLayer(layer));
            }
        }

        self.flush_pending_buf(cx);
    }

    fn flush_pending_buf(&mut self, cx: &mut StageCx) {
        if self.pending_len == 0 {
            return;
        }
        let local_len = self.pending_len;
        let mut local = [None; MAX_PENDING_EVENTS];
        local[..local_len].copy_from_slice(&self.pending_buf[..local_len]);
        self.pending_len = 0;

        for slot in &local[..local_len] {
            if let Some(ev) = *slot {
                self.resolve_expired_pending(ev.timestamp, cx);
                self.process_key_event(ev.code, ev.state, ev.timestamp, cx);
            }
        }
    }

    fn handle_press_immediate(&mut self, code: KeyCode, now: Instant, cx: &mut StageCx) {
        // OS typematic repeat for an already-held physical key.
        if let Some(idx) = self.find_active_index(code) {
            if let ActiveAction::OutputKey(out) = self.active_keys[idx].action {
                cx.emit(Event::Key {
                    code: out,
                    state: KeyState::Press,
                });
            }
            return;
        }

        match self.resolve_binding(code) {
            KeyBinding::Transparent => {
                self.record_active(code, ActiveAction::OutputKey(code));
                cx.emit(Event::Key {
                    code,
                    state: KeyState::Press,
                });
            }
            KeyBinding::Remap(out) => {
                self.record_active(code, ActiveAction::OutputKey(out));
                cx.emit(Event::Key {
                    code: out,
                    state: KeyState::Press,
                });
            }
            KeyBinding::MomentaryLayer(layer) => {
                self.activate_momentary(layer);
                self.record_active(code, ActiveAction::MomentaryLayer(layer));
            }
            KeyBinding::ToggleLayer(layer) => {
                self.toggle_layer(layer);
                self.record_active(code, ActiveAction::NoOp);
            }
            KeyBinding::TapHold {
                tap,
                hold,
                timeout_ms,
            } => {
                let ms = if timeout_ms == 0 {
                    DEFAULT_TAP_HOLD_TIMEOUT_MS
                } else {
                    timeout_ms
                };
                self.pending = Some(PendingTapHold {
                    physical: code,
                    tap,
                    hold,
                    deadline: now + Duration::from_millis(u64::from(ms)),
                });
            }
        }
    }

    fn handle_release_immediate(&mut self, code: KeyCode, cx: &mut StageCx) {
        let Some(action) = self.remove_active(code) else {
            // Untracked key release (e.g. pressed before stage activation): pass through.
            cx.emit(Event::Key {
                code,
                state: KeyState::Release,
            });
            return;
        };

        match action {
            ActiveAction::OutputKey(out) => {
                cx.emit(Event::Key {
                    code: out,
                    state: KeyState::Release,
                });
            }
            ActiveAction::MomentaryLayer(layer) => {
                self.deactivate_momentary(layer);
            }
            ActiveAction::NoOp => {}
        }
    }

    fn resolve_binding(&self, physical: KeyCode) -> KeyBinding {
        for layer_idx in (0..MAX_LAYERS).rev() {
            let layer = layer_idx as LayerId;
            if !self.is_layer_active(layer) {
                continue;
            }
            let entries = &self.layers[layer_idx];
            if let Ok(pos) = entries.binary_search_by_key(&physical, |(k, _)| *k) {
                let binding = entries[pos].1;
                if binding != KeyBinding::Transparent {
                    return binding;
                }
            }
        }
        KeyBinding::Transparent
    }

    fn activate_momentary(&mut self, layer: LayerId) {
        let idx = usize::from(layer);
        if layer != BASE_LAYER && idx < MAX_LAYERS {
            self.momentary_refs[idx] = self.momentary_refs[idx].saturating_add(1);
        }
    }

    fn deactivate_momentary(&mut self, layer: LayerId) {
        let idx = usize::from(layer);
        if layer != BASE_LAYER && idx < MAX_LAYERS {
            self.momentary_refs[idx] = self.momentary_refs[idx].saturating_sub(1);
        }
    }

    fn toggle_layer(&mut self, layer: LayerId) {
        if layer != BASE_LAYER && usize::from(layer) < MAX_LAYERS {
            self.toggled_mask ^= 1u16 << layer;
        }
    }

    fn find_active_index(&self, physical: KeyCode) -> Option<usize> {
        self.active_keys[..self.active_len]
            .iter()
            .position(|entry| entry.physical == physical)
    }

    fn record_active(&mut self, physical: KeyCode, action: ActiveAction) {
        if let Some(idx) = self.find_active_index(physical) {
            self.active_keys[idx].action = action;
            return;
        }
        if self.active_len < MAX_ACTIVE_KEYS {
            self.active_keys[self.active_len] = ActiveKey { physical, action };
            self.active_len += 1;
        }
    }

    fn remove_active(&mut self, physical: KeyCode) -> Option<ActiveAction> {
        let idx = self.find_active_index(physical)?;
        let action = self.active_keys[idx].action;
        self.active_len -= 1;
        if idx < self.active_len {
            self.active_keys[idx] = self.active_keys[self.active_len];
        }
        Some(action)
    }

    fn pending_buf_has_press(&self, code: KeyCode) -> bool {
        self.pending_buf[..self.pending_len].iter().any(|slot| {
            matches!(
                slot,
                Some(ev) if ev.code == code && ev.state == KeyState::Press
            )
        })
    }
}

impl Stage for KeymapStage {
    fn on_event(&mut self, ev: Event, cx: &mut StageCx) {
        self.on_event_at(ev, Instant::now(), cx);
    }

    fn on_tick(&mut self, now: Instant, cx: &mut StageCx) {
        self.resolve_expired_pending(now, cx);
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.pending.map(|p| p.deadline)
    }

    fn on_focus_change(&mut self, change: FocusChange, cx: &mut StageCx) {
        if change != FocusChange::Lost {
            return;
        }

        // Discard any undecided tap-hold and buffered keys without emitting taps.
        self.pending = None;
        self.pending_len = 0;

        // Release every currently held output key cleanly.
        for active in &self.active_keys[..self.active_len] {
            if let ActiveAction::OutputKey(out) = active.action {
                cx.emit(Event::Key {
                    code: out,
                    state: KeyState::Release,
                });
            }
        }
        self.active_len = 0;

        // Deactivate all momentary layers so focus switches never strand the user.
        self.momentary_refs = [0; MAX_LAYERS];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, state: KeyState) -> Event {
        Event::Key { code, state }
    }

    fn press(code: KeyCode) -> Event {
        key(code, KeyState::Press)
    }

    fn release(code: KeyCode) -> Event {
        key(code, KeyState::Release)
    }

    fn feed(stage: &mut KeymapStage, ev: Event, now: Instant) -> Vec<Event> {
        let mut cx = StageCx::new();
        stage.on_event_at(ev, now, &mut cx);
        assert!(!cx.overflowed());
        cx.as_slice().to_vec()
    }

    fn tick(stage: &mut KeymapStage, now: Instant) -> Vec<Event> {
        let mut cx = StageCx::new();
        stage.on_tick(now, &mut cx);
        assert!(!cx.overflowed());
        cx.as_slice().to_vec()
    }

    #[test]
    fn tap_hold_quick_tap_before_timeout() {
        let mut builder = KeymapStage::builder();
        builder.bind_base(
            KeyCode::CAPS_LOCK,
            KeyBinding::TapHold {
                tap: KeyCode::ESC,
                hold: HoldAction::Key(KeyCode::LEFT_CTRL),
                timeout_ms: 200,
            },
        );
        let mut stage = builder.build();
        let t0 = Instant::now();

        assert!(feed(&mut stage, press(KeyCode::CAPS_LOCK), t0).is_empty());
        assert_eq!(stage.next_deadline(), Some(t0 + Duration::from_millis(200)));

        // Released at 80ms -> emits tap Press + Release.
        let out = feed(
            &mut stage,
            release(KeyCode::CAPS_LOCK),
            t0 + Duration::from_millis(80),
        );
        assert_eq!(out, vec![press(KeyCode::ESC), release(KeyCode::ESC)]);
        assert_eq!(stage.next_deadline(), None);
    }

    #[test]
    fn tap_hold_timeout_resolves_as_hold_key() {
        let mut builder = KeymapStage::builder();
        builder.bind_base(
            KeyCode::CAPS_LOCK,
            KeyBinding::TapHold {
                tap: KeyCode::ESC,
                hold: HoldAction::Key(KeyCode::LEFT_CTRL),
                timeout_ms: 200,
            },
        );
        let mut stage = builder.build();
        let t0 = Instant::now();

        assert!(feed(&mut stage, press(KeyCode::CAPS_LOCK), t0).is_empty());

        // Tick before deadline does nothing.
        assert!(tick(&mut stage, t0 + Duration::from_millis(199)).is_empty());
        assert!(stage.has_pending_tap_hold());

        // Tick at deadline resolves hold.
        assert_eq!(
            tick(&mut stage, t0 + Duration::from_millis(200)),
            vec![press(KeyCode::LEFT_CTRL)]
        );
        assert_eq!(stage.next_deadline(), None);

        // Typematic repeat while held repeats the hold key.
        assert_eq!(
            feed(
                &mut stage,
                press(KeyCode::CAPS_LOCK),
                t0 + Duration::from_millis(250)
            ),
            vec![press(KeyCode::LEFT_CTRL)]
        );

        // Physical release emits hold key Release.
        assert_eq!(
            feed(
                &mut stage,
                release(KeyCode::CAPS_LOCK),
                t0 + Duration::from_millis(300)
            ),
            vec![release(KeyCode::LEFT_CTRL)]
        );
    }

    #[test]
    fn tap_hold_zero_timeout_uses_default_200ms() {
        let mut builder = KeymapStage::builder();
        builder.bind_base(
            KeyCode::CAPS_LOCK,
            KeyBinding::TapHold {
                tap: KeyCode::ESC,
                hold: HoldAction::Key(KeyCode::LEFT_CTRL),
                timeout_ms: 0,
            },
        );
        let mut stage = builder.build();
        let t0 = Instant::now();

        assert!(feed(&mut stage, press(KeyCode::CAPS_LOCK), t0).is_empty());
        assert_eq!(
            stage.next_deadline(),
            Some(t0 + Duration::from_millis(u64::from(DEFAULT_TAP_HOLD_TIMEOUT_MS)))
        );
    }

    #[test]
    fn permissive_hold_activates_nav_layer_before_timeout() {
        let nav: LayerId = 1;
        let mut builder = KeymapStage::builder();
        builder
            .bind_base(
                KeyCode::SPACE,
                KeyBinding::TapHold {
                    tap: KeyCode::SPACE,
                    hold: HoldAction::MomentaryLayer(nav),
                    timeout_ms: 200,
                },
            )
            .bind(nav, KeyCode::H, KeyBinding::Remap(KeyCode::LEFT));
        let mut stage = builder.build();
        let t0 = Instant::now();

        // Space down, H down, H up, Space up — all within 100ms.
        assert!(feed(&mut stage, press(KeyCode::SPACE), t0).is_empty());
        assert!(
            feed(
                &mut stage,
                press(KeyCode::H),
                t0 + Duration::from_millis(30)
            )
            .is_empty()
        );
        // H release triggers permissive hold: nav activates, H resolves to Left Press + Release.
        assert_eq!(
            feed(
                &mut stage,
                release(KeyCode::H),
                t0 + Duration::from_millis(80)
            ),
            vec![press(KeyCode::LEFT), release(KeyCode::LEFT)]
        );
        assert!(stage.is_layer_active(nav));

        // Space release deactivates nav, emitting zero Space events.
        assert!(
            feed(
                &mut stage,
                release(KeyCode::SPACE),
                t0 + Duration::from_millis(100)
            )
            .is_empty()
        );
        assert!(!stage.is_layer_active(nav));
    }

    #[test]
    fn fast_roll_typing_resolves_as_tap_then_second_key() {
        let nav: LayerId = 1;
        let mut builder = KeymapStage::builder();
        builder
            .bind_base(
                KeyCode::SPACE,
                KeyBinding::TapHold {
                    tap: KeyCode::SPACE,
                    hold: HoldAction::MomentaryLayer(nav),
                    timeout_ms: 200,
                },
            )
            .bind(nav, KeyCode::A, KeyBinding::Remap(KeyCode::HOME));
        let mut stage = builder.build();
        let t0 = Instant::now();

        // Space down -> A down -> Space up -> A up (within timeout).
        assert!(feed(&mut stage, press(KeyCode::SPACE), t0).is_empty());
        assert!(
            feed(
                &mut stage,
                press(KeyCode::A),
                t0 + Duration::from_millis(40)
            )
            .is_empty()
        );
        assert_eq!(
            feed(
                &mut stage,
                release(KeyCode::SPACE),
                t0 + Duration::from_millis(80)
            ),
            vec![
                press(KeyCode::SPACE),
                release(KeyCode::SPACE),
                press(KeyCode::A),
            ]
        );
        assert!(!stage.is_layer_active(nav));
        assert_eq!(
            feed(
                &mut stage,
                release(KeyCode::A),
                t0 + Duration::from_millis(120)
            ),
            vec![release(KeyCode::A)]
        );
    }

    #[test]
    fn releasing_layer_key_before_inner_key_still_releases_inner_output() {
        let nav: LayerId = 1;
        let mut builder = KeymapStage::builder();
        builder
            .bind_base(
                KeyCode::SPACE,
                KeyBinding::TapHold {
                    tap: KeyCode::SPACE,
                    hold: HoldAction::MomentaryLayer(nav),
                    timeout_ms: 200,
                },
            )
            .bind(nav, KeyCode::H, KeyBinding::Remap(KeyCode::LEFT));
        let mut stage = builder.build();
        let t0 = Instant::now();

        // Space down -> H down -> timeout -> Space up -> H up.
        assert!(feed(&mut stage, press(KeyCode::SPACE), t0).is_empty());
        assert!(
            feed(
                &mut stage,
                press(KeyCode::H),
                t0 + Duration::from_millis(50)
            )
            .is_empty()
        );
        assert_eq!(
            tick(&mut stage, t0 + Duration::from_millis(200)),
            vec![press(KeyCode::LEFT)]
        );
        assert!(stage.is_layer_active(nav));

        // Release Space first: nav deactivates, Left stays held until H is released.
        assert!(
            feed(
                &mut stage,
                release(KeyCode::SPACE),
                t0 + Duration::from_millis(240)
            )
            .is_empty()
        );
        assert!(!stage.is_layer_active(nav));

        // Release H: must emit Left Release, not H Release!
        assert_eq!(
            feed(
                &mut stage,
                release(KeyCode::H),
                t0 + Duration::from_millis(280)
            ),
            vec![release(KeyCode::LEFT)]
        );
    }

    #[test]
    fn momentary_and_toggle_layers_and_repeat_suppression() {
        let mo_layer: LayerId = 1;
        let tg_layer: LayerId = 2;
        let mut builder = KeymapStage::builder();
        builder
            .bind_base(KeyCode::RIGHT_ALT, KeyBinding::MomentaryLayer(mo_layer))
            .bind_base(KeyCode::F12, KeyBinding::ToggleLayer(tg_layer))
            .bind(mo_layer, KeyCode::J, KeyBinding::Remap(KeyCode::DOWN))
            .bind(tg_layer, KeyCode::K, KeyBinding::Remap(KeyCode::UP));
        let mut stage = builder.build();
        let t0 = Instant::now();

        // MO activates on press, ignores repeat presses, deactivates on release.
        assert!(feed(&mut stage, press(KeyCode::RIGHT_ALT), t0).is_empty());
        assert!(stage.is_layer_active(mo_layer));
        assert!(
            feed(
                &mut stage,
                press(KeyCode::RIGHT_ALT),
                t0 + Duration::from_millis(50)
            )
            .is_empty()
        );
        assert_eq!(
            feed(
                &mut stage,
                press(KeyCode::J),
                t0 + Duration::from_millis(60)
            ),
            vec![press(KeyCode::DOWN)]
        );
        assert!(
            feed(
                &mut stage,
                release(KeyCode::RIGHT_ALT),
                t0 + Duration::from_millis(70)
            )
            .is_empty()
        );
        assert!(!stage.is_layer_active(mo_layer));
        assert_eq!(
            feed(
                &mut stage,
                release(KeyCode::J),
                t0 + Duration::from_millis(80)
            ),
            vec![release(KeyCode::DOWN)]
        );

        // TG toggles on, ignores repeat presses, stays on after release, toggles off on next press.
        assert!(
            feed(
                &mut stage,
                press(KeyCode::F12),
                t0 + Duration::from_millis(100)
            )
            .is_empty()
        );
        assert!(stage.is_layer_active(tg_layer));
        assert!(
            feed(
                &mut stage,
                press(KeyCode::F12),
                t0 + Duration::from_millis(110)
            )
            .is_empty()
        );
        assert!(stage.is_layer_active(tg_layer));
        assert!(
            feed(
                &mut stage,
                release(KeyCode::F12),
                t0 + Duration::from_millis(120)
            )
            .is_empty()
        );
        assert!(stage.is_layer_active(tg_layer));
        assert_eq!(
            feed(
                &mut stage,
                press(KeyCode::K),
                t0 + Duration::from_millis(130)
            ),
            vec![press(KeyCode::UP)]
        );
        assert_eq!(
            feed(
                &mut stage,
                release(KeyCode::K),
                t0 + Duration::from_millis(140)
            ),
            vec![release(KeyCode::UP)]
        );

        // Second press toggles off (falling through Transparent on tg_layer to base).
        assert!(
            feed(
                &mut stage,
                press(KeyCode::F12),
                t0 + Duration::from_millis(150)
            )
            .is_empty()
        );
        assert!(!stage.is_layer_active(tg_layer));
        assert!(
            feed(
                &mut stage,
                release(KeyCode::F12),
                t0 + Duration::from_millis(160)
            )
            .is_empty()
        );
        assert_eq!(
            feed(
                &mut stage,
                press(KeyCode::K),
                t0 + Duration::from_millis(170)
            ),
            vec![press(KeyCode::K)]
        );
    }

    #[test]
    fn multi_layer_priority_and_transparent_fallthrough() {
        let mut builder = KeymapStage::builder();
        builder
            .bind_base(KeyCode::F1, KeyBinding::MomentaryLayer(1))
            .bind_base(KeyCode::F2, KeyBinding::MomentaryLayer(2))
            .bind_base(KeyCode::A, KeyBinding::Remap(KeyCode::B))
            .bind(1, KeyCode::A, KeyBinding::Remap(KeyCode::C))
            .bind(1, KeyCode::D, KeyBinding::Remap(KeyCode::E))
            .bind(2, KeyCode::A, KeyBinding::Transparent)
            .bind(2, KeyCode::D, KeyBinding::Remap(KeyCode::F));
        let mut stage = builder.build();
        let t0 = Instant::now();

        // Activate both layer 1 and layer 2.
        feed(&mut stage, press(KeyCode::F1), t0);
        feed(&mut stage, press(KeyCode::F2), t0);
        assert!(stage.is_layer_active(1));
        assert!(stage.is_layer_active(2));

        // D is bound on layer 2 (higher priority than layer 1) -> F.
        assert_eq!(
            feed(&mut stage, press(KeyCode::D), t0),
            vec![press(KeyCode::F)]
        );
        // A is Transparent on layer 2 -> falls through to layer 1 -> C.
        assert_eq!(
            feed(&mut stage, press(KeyCode::A), t0),
            vec![press(KeyCode::C)]
        );
        // Z is unbound everywhere -> falls through to raw physical key Z.
        assert_eq!(
            feed(&mut stage, press(KeyCode::Z), t0),
            vec![press(KeyCode::Z)]
        );
    }

    #[test]
    fn focus_lost_releases_held_keys_and_clears_momentary_and_pending() {
        let nav: LayerId = 1;
        let mut builder = KeymapStage::builder();
        builder
            .bind_base(KeyCode::RIGHT_ALT, KeyBinding::MomentaryLayer(nav))
            .bind_base(
                KeyCode::SPACE,
                KeyBinding::TapHold {
                    tap: KeyCode::SPACE,
                    hold: HoldAction::Key(KeyCode::LEFT_CTRL),
                    timeout_ms: 200,
                },
            )
            .bind(nav, KeyCode::H, KeyBinding::Remap(KeyCode::LEFT));
        let mut stage = builder.build();
        let t0 = Instant::now();

        // Hold MO(nav), press H (-> Left), and start a pending TapHold on Space.
        feed(&mut stage, press(KeyCode::RIGHT_ALT), t0);
        assert_eq!(
            feed(
                &mut stage,
                press(KeyCode::H),
                t0 + Duration::from_millis(10)
            ),
            vec![press(KeyCode::LEFT)]
        );
        assert!(
            feed(
                &mut stage,
                press(KeyCode::SPACE),
                t0 + Duration::from_millis(20)
            )
            .is_empty()
        );
        assert!(stage.is_layer_active(nav));
        assert!(stage.has_pending_tap_hold());

        // Focus lost: Left is released, momentary nav is deactivated, pending Space is cleared.
        let mut cx = StageCx::new();
        stage.on_focus_change(FocusChange::Lost, &mut cx);
        assert!(!cx.overflowed());
        assert_eq!(cx.as_slice(), &[release(KeyCode::LEFT)]);
        assert!(!stage.is_layer_active(nav));
        assert!(!stage.has_pending_tap_hold());
        assert_eq!(stage.next_deadline(), None);
    }

    #[test]
    fn pointer_events_pass_through_while_tap_hold_is_pending() {
        let mut builder = KeymapStage::builder();
        builder.bind_base(
            KeyCode::SPACE,
            KeyBinding::TapHold {
                tap: KeyCode::SPACE,
                hold: HoldAction::Key(KeyCode::LEFT_CTRL),
                timeout_ms: 200,
            },
        );
        let mut stage = builder.build();
        let t0 = Instant::now();

        assert!(feed(&mut stage, press(KeyCode::SPACE), t0).is_empty());
        let motion = Event::PointerMotion { dx: 12, dy: -4 };
        assert_eq!(
            feed(&mut stage, motion, t0 + Duration::from_millis(10)),
            vec![motion]
        );
        assert!(stage.has_pending_tap_hold());
    }

    #[test]
    fn releasing_prior_held_key_does_not_trigger_permissive_hold() {
        let mut builder = KeymapStage::builder();
        builder.bind_base(
            KeyCode::SPACE,
            KeyBinding::TapHold {
                tap: KeyCode::SPACE,
                hold: HoldAction::Key(KeyCode::LEFT_CTRL),
                timeout_ms: 200,
            },
        );
        let mut stage = builder.build();
        let t0 = Instant::now();

        // Press A before Space, then press Space, then release A, then release Space.
        assert_eq!(
            feed(&mut stage, press(KeyCode::A), t0),
            vec![press(KeyCode::A)]
        );
        assert!(
            feed(
                &mut stage,
                press(KeyCode::SPACE),
                t0 + Duration::from_millis(20)
            )
            .is_empty()
        );
        // Releasing A must release A immediately without resolving Space as Hold.
        assert_eq!(
            feed(
                &mut stage,
                release(KeyCode::A),
                t0 + Duration::from_millis(40)
            ),
            vec![release(KeyCode::A)]
        );
        assert!(stage.has_pending_tap_hold());

        // Releasing Space resolves as Tap.
        assert_eq!(
            feed(
                &mut stage,
                release(KeyCode::SPACE),
                t0 + Duration::from_millis(80)
            ),
            vec![press(KeyCode::SPACE), release(KeyCode::SPACE)]
        );
    }

    #[test]
    fn permissive_hold_with_hold_key_modifier() {
        let mut builder = KeymapStage::builder();
        builder.bind_base(
            KeyCode::CAPS_LOCK,
            KeyBinding::TapHold {
                tap: KeyCode::ESC,
                hold: HoldAction::Key(KeyCode::LEFT_CTRL),
                timeout_ms: 200,
            },
        );
        let mut stage = builder.build();
        let t0 = Instant::now();

        assert!(feed(&mut stage, press(KeyCode::CAPS_LOCK), t0).is_empty());
        assert!(
            feed(
                &mut stage,
                press(KeyCode::C),
                t0 + Duration::from_millis(30)
            )
            .is_empty()
        );
        assert_eq!(
            feed(
                &mut stage,
                release(KeyCode::C),
                t0 + Duration::from_millis(70)
            ),
            vec![
                press(KeyCode::LEFT_CTRL),
                press(KeyCode::C),
                release(KeyCode::C),
            ]
        );
        assert_eq!(
            feed(
                &mut stage,
                release(KeyCode::CAPS_LOCK),
                t0 + Duration::from_millis(110)
            ),
            vec![release(KeyCode::LEFT_CTRL)]
        );
    }

    #[test]
    fn momentary_layer_reference_counts_multiple_holders() {
        let layer: LayerId = 1;
        let mut builder = KeymapStage::builder();
        builder
            .bind_base(KeyCode::F1, KeyBinding::MomentaryLayer(layer))
            .bind_base(KeyCode::F2, KeyBinding::MomentaryLayer(layer));
        let mut stage = builder.build();
        let t0 = Instant::now();

        feed(&mut stage, press(KeyCode::F1), t0);
        feed(&mut stage, press(KeyCode::F2), t0);
        assert!(stage.is_layer_active(layer));

        // Releasing F1 keeps the layer active while F2 is still held.
        feed(&mut stage, release(KeyCode::F1), t0);
        assert!(stage.is_layer_active(layer));

        // Releasing F2 deactivates the layer.
        feed(&mut stage, release(KeyCode::F2), t0);
        assert!(!stage.is_layer_active(layer));
    }
}
