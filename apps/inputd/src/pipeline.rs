//! OS-independent hot-path local remap engine for `omniput-inputd`.
//!
//! Combines a pre-stage raw [`EmergencyHomeGuard`] (evaluated before any remap
//! stage so a broken or experimental keymap can never lock the user out) with
//! a hot-swappable [`StageChain`] compiled from `omniput-config` [`RuleSet`]s.
//!
//! # Hot-Path Invariants
//!
//! - Zero heap allocations on [`InputdEngine::on_raw_key`] and
//!   [`InputdEngine::on_tick`].
//! - Never blocks and never logs which keys the user presses.
//! - Pausing, emergency tripping, hot-reloading rules, and shutting down all
//!   flush `FocusChange::Lost` through the outgoing [`StageChain`] so no output
//!   key or momentary layer ever sticks down.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::sync::Arc;
use std::time::Instant;

use omniput_backend::GuardVerdict;
use omniput_config::RuleSet;
use omniput_core::EmergencyHomeGuard;
use omniput_core::pipeline::build_all_stage_chains;
use omniput_proto::{Event, KeyCode, KeyState};
use omniput_remap_engine::{FocusChange, Stage, StageChain, StageCx};

use crate::hotkey::{
    OverlayHotkeyBinding, OverlayHotkeyDetector, OverlayHotkeyEvent, OverlayHotkeyOutcome,
};

/// Outcome of processing a single raw physical key transition in [`InputdEngine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeyProcessOutcome {
    /// `true` if the pre-stage emergency escape guard tripped on this event.
    pub emergency_tripped: bool,
    /// `Some((binding_idx, event))` if a configured `omniput-overlay` global
    /// hotkey pressed or released on this event.
    pub overlay_event: Option<(usize, OverlayHotkeyEvent)>,
}

/// Pure local remap engine wrapping the pre-stage raw emergency guard, the
/// pre-stage `omniput-overlay` hotkey detector, and the active local
/// [`StageChain`].
pub struct InputdEngine {
    guard: EmergencyHomeGuard,
    overlay_hotkey: OverlayHotkeyDetector,
    local_chain: StageChain,
    cx: StageCx,
    focus_is_local: bool,
    paused: bool,
    emergency_tripped: bool,
}

impl Default for InputdEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl InputdEngine {
    /// Creates an empty engine with the default pre-stage emergency guard
    /// (`Esc` x3 within 600 ms), disabled overlay hotkey detector, and an
    /// identity (pass-through) stage chain.
    #[must_use]
    pub fn new() -> Self {
        Self {
            guard: EmergencyHomeGuard::new(),
            overlay_hotkey: OverlayHotkeyDetector::new(),
            local_chain: StageChain::new(),
            cx: StageCx::new(),
            focus_is_local: true,
            paused: false,
            emergency_tripped: false,
        }
    }

    const fn is_local_chain_active(&self) -> bool {
        self.focus_is_local && !self.paused && !self.emergency_tripped
    }

    /// Updates whether `omniput-daemon` focus is currently local (`true`) or
    /// controlling a remote peer (`false`).
    ///
    /// On a `true -> false` transition, flushes `FocusChange::Lost` on
    /// `local_chain` so held local output keys never stick down and resets
    /// `OverlayHotkeyDetector`. While remote, physical key events pass straight
    /// through raw to `uinput` so the remote peer receives unmodified KVM input
    /// (including overlay hotkeys) without double-remapping.
    pub fn set_focus_local(&mut self, is_local: bool, mut emit: impl FnMut(Event)) {
        if self.focus_is_local == is_local {
            return;
        }
        if !is_local {
            if !self.paused && !self.emergency_tripped {
                self.flush_local_chain(FocusChange::Lost, &mut emit);
            }
            self.overlay_hotkey.reset();
            self.focus_is_local = false;
        } else {
            self.focus_is_local = true;
            if !self.paused && !self.emergency_tripped {
                self.flush_local_chain(FocusChange::Gained, &mut emit);
            }
        }
    }

    /// Updates the active `omniput-overlay` global hotkey bindings.
    ///
    /// Pass an empty `Vec` when `omniput-overlay` is not registered or is disabled.
    pub fn set_overlay_hotkeys(&mut self, bindings: Vec<OverlayHotkeyBinding>) {
        self.overlay_hotkey.set_bindings(bindings);
    }

    /// Returns the pre-allocated overlay `id` for `binding_idx`, if valid.
    #[must_use]
    pub fn overlay_hotkey_id(&self, binding_idx: usize) -> Option<&Arc<str>> {
        self.overlay_hotkey.binding_id(binding_idx)
    }

    /// Returns whether remapping is currently paused (either explicitly via IPC
    /// or because the pre-stage emergency guard tripped).
    #[cfg(test)]
    #[must_use]
    pub const fn is_paused(&self) -> bool {
        self.paused || self.emergency_tripped
    }

    /// Returns whether the pre-stage emergency guard has tripped and not yet
    /// been explicitly resumed.
    #[cfg(test)]
    #[must_use]
    pub const fn is_emergency_tripped(&self) -> bool {
        self.emergency_tripped
    }

    /// Processes a single raw physical key transition at timestamp `now`,
    /// emitting transformed (or raw passthrough) events via `emit`.
    ///
    /// Evaluation order on raw physical input:
    /// 1. Pre-stage emergency escape guard (`Esc` x3 within 600 ms).
    /// 2. `omniput-overlay` global hotkey detector (works even while remapping
    ///    is paused, suppressing the trigger key so no stray keystroke leaks).
    /// 3. Active local [`StageChain`] (or raw passthrough when paused).
    pub fn on_raw_key(
        &mut self,
        code: KeyCode,
        state: KeyState,
        now: Instant,
        mut emit: impl FnMut(Event),
    ) -> KeyProcessOutcome {
        let raw_ev = Event::Key { code, state };

        // While controlling a remote peer over KVM, pass physical keys straight
        // through raw to `uinput` (skipping local emergency pause, local
        // overlay hotkey interception, and `local_chain`).
        if !self.focus_is_local {
            emit(raw_ev);
            return KeyProcessOutcome::default();
        }

        // Evaluate the emergency escape strictly on raw input before any remap
        // stage runs, even if the emergency key itself is remapped.
        if self.guard.inspect_raw_at(raw_ev, now) == GuardVerdict::TriggerHome {
            let newly_tripped = !self.emergency_tripped;
            if !self.paused && !self.emergency_tripped {
                self.flush_local_chain(FocusChange::Lost, &mut emit);
            }
            self.emergency_tripped = true;
            self.paused = true;
            // Forward the raw event through so the subsequent physical release
            // pairs cleanly in passthrough mode.
            emit(raw_ev);
            return KeyProcessOutcome {
                emergency_tripped: newly_tripped,
                overlay_event: None,
            };
        }

        // Evaluate the overlay hotkey after the raw emergency guard and before
        // `local_chain` so the radial switcher remains usable even when key
        // remapping is paused, without leaking the trigger key to apps.
        let mut overlay_event = None;
        match self.overlay_hotkey.on_key(code, state) {
            OverlayHotkeyOutcome::FirePressAndSuppress(idx) => {
                return KeyProcessOutcome {
                    emergency_tripped: false,
                    overlay_event: Some((idx, OverlayHotkeyEvent::Press)),
                };
            }
            OverlayHotkeyOutcome::FireReleaseAndSuppress(idx) => {
                return KeyProcessOutcome {
                    emergency_tripped: false,
                    overlay_event: Some((idx, OverlayHotkeyEvent::Release)),
                };
            }
            OverlayHotkeyOutcome::FireReleaseAndPass(idx) => {
                overlay_event = Some((idx, OverlayHotkeyEvent::Release));
            }
            OverlayHotkeyOutcome::SuppressRelease => {
                return KeyProcessOutcome::default();
            }
            OverlayHotkeyOutcome::Pass => {}
        }

        if self.paused || self.emergency_tripped {
            emit(raw_ev);
            return KeyProcessOutcome {
                emergency_tripped: false,
                overlay_event,
            };
        }

        self.cx.clear();
        self.local_chain.on_event(raw_ev, &mut self.cx);
        for &ev in self.cx.as_slice() {
            emit(ev);
        }
        KeyProcessOutcome {
            emergency_tripped: false,
            overlay_event,
        }
    }

    /// Fires timer callbacks (such as `tap_hold` timeouts) at timestamp `now`.
    pub fn on_tick(&mut self, now: Instant, mut emit: impl FnMut(Event)) {
        if !self.is_local_chain_active() {
            return;
        }
        self.cx.clear();
        self.local_chain.on_tick(now, &mut self.cx);
        for &ev in self.cx.as_slice() {
            emit(ev);
        }
    }

    /// Returns the next timer deadline required by active remap stages, if any.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        if !self.is_local_chain_active() {
            return None;
        }
        self.local_chain.next_deadline()
    }

    /// Replaces the active local stage chain from `ruleset` after flushing
    /// `FocusChange::Lost` on the outgoing chain so held keys never stick down.
    pub fn update_rules(
        &mut self,
        local_name: &str,
        ruleset: &RuleSet,
        mut emit: impl FnMut(Event),
    ) {
        let was_active = self.is_local_chain_active();
        if was_active {
            self.flush_local_chain(FocusChange::Lost, &mut emit);
        }
        let built = build_all_stage_chains(local_name, std::slice::from_ref(ruleset));
        self.local_chain = built.local_chain;
        if was_active {
            self.flush_local_chain(FocusChange::Gained, &mut emit);
        }
    }

    /// Updates pause state, flushing held output keys when entering pause and
    /// clearing any prior emergency trip when explicitly resumed.
    pub fn set_paused(&mut self, paused: bool, mut emit: impl FnMut(Event)) {
        if paused {
            if self.is_local_chain_active() {
                self.flush_local_chain(FocusChange::Lost, &mut emit);
            }
            self.paused = true;
        } else {
            let was_inactive = self.paused || self.emergency_tripped;
            self.paused = false;
            self.emergency_tripped = false;
            self.guard.reset();
            if was_inactive && self.focus_is_local {
                self.flush_local_chain(FocusChange::Gained, &mut emit);
            }
        }
    }

    /// Releases all held output keys and momentary layers (used on shutdown).
    pub fn flush_all(&mut self, mut emit: impl FnMut(Event)) {
        self.flush_local_chain(FocusChange::Lost, &mut emit);
    }

    fn flush_local_chain(&mut self, change: FocusChange, emit: &mut impl FnMut(Event)) {
        self.cx.clear();
        self.local_chain.on_focus_change(change, &mut self.cx);
        for &ev in self.cx.as_slice() {
            emit(ev);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use omniput_config::{Action, Condition, HoldTarget, KeyName, NamedRule, Rule, RuleSet};

    use super::*;

    fn key_ev(code: KeyCode, state: KeyState) -> Event {
        Event::Key { code, state }
    }

    fn simple_remap_ruleset(from: KeyCode, to: KeyCode) -> RuleSet {
        RuleSet {
            rules: vec![NamedRule {
                name: "remap".to_string(),
                rule: Rule {
                    when: vec![],
                    r#do: vec![Action::Remap(KeyName(from), KeyName(to))],
                },
            }],
        }
    }

    fn tap_hold_nav_ruleset(timeout_ms: u32) -> RuleSet {
        RuleSet {
            rules: vec![
                NamedRule {
                    name: "space_nav".to_string(),
                    rule: Rule {
                        when: vec![],
                        r#do: vec![Action::TapHold {
                            from: KeyName(KeyCode::SPACE),
                            tap: KeyName(KeyCode::SPACE),
                            hold: HoldTarget::Layer("nav".to_string()),
                            ms: Some(timeout_ms),
                        }],
                    },
                },
                NamedRule {
                    name: "nav_arrows".to_string(),
                    rule: Rule {
                        when: vec![Condition::Layer("nav".to_string())],
                        r#do: vec![
                            Action::Remap(KeyName(KeyCode::H), KeyName(KeyCode::LEFT)),
                            Action::Remap(KeyName(KeyCode::J), KeyName(KeyCode::DOWN)),
                        ],
                    },
                },
            ],
        }
    }

    #[test]
    fn remaps_a_to_b() {
        let mut engine = InputdEngine::new();
        let mut out = Vec::new();
        let t0 = Instant::now();

        engine.update_rules(
            "linux-pc",
            &simple_remap_ruleset(KeyCode::A, KeyCode::B),
            |e| {
                out.push(e);
            },
        );
        assert!(out.is_empty());

        assert!(
            !engine
                .on_raw_key(KeyCode::A, KeyState::Press, t0, |e| out.push(e))
                .emergency_tripped
        );
        assert!(
            !engine
                .on_raw_key(
                    KeyCode::A,
                    KeyState::Release,
                    t0 + Duration::from_millis(20),
                    |e| out.push(e),
                )
                .emergency_tripped
        );

        assert_eq!(
            out,
            vec![
                key_ev(KeyCode::B, KeyState::Press),
                key_ev(KeyCode::B, KeyState::Release),
            ]
        );
    }

    #[test]
    fn tap_hold_nav_layer_permissive_hold_and_tick_timeout() {
        let mut engine = InputdEngine::new();
        let mut out = Vec::new();
        engine.update_rules("linux-pc", &tap_hold_nav_ruleset(150), |e| out.push(e));

        // 1. Permissive hold: press Space, press+release H while Space is held, release Space.
        let t0 = Instant::now();
        engine.on_raw_key(KeyCode::SPACE, KeyState::Press, t0, |e| out.push(e));
        assert!(out.is_empty(), "tap_hold must wait for decision");
        assert!(engine.next_deadline().is_some());

        engine.on_raw_key(
            KeyCode::H,
            KeyState::Press,
            t0 + Duration::from_millis(20),
            |e| out.push(e),
        );
        engine.on_raw_key(
            KeyCode::H,
            KeyState::Release,
            t0 + Duration::from_millis(40),
            |e| out.push(e),
        );
        engine.on_raw_key(
            KeyCode::SPACE,
            KeyState::Release,
            t0 + Duration::from_millis(60),
            |e| out.push(e),
        );
        assert_eq!(
            out,
            vec![
                key_ev(KeyCode::LEFT, KeyState::Press),
                key_ev(KeyCode::LEFT, KeyState::Release),
            ]
        );

        // 2. Timeout hold via on_tick: hold Space past 150ms, then press J -> Down.
        out.clear();
        let t1 = t0 + Duration::from_millis(300);
        engine.on_raw_key(KeyCode::SPACE, KeyState::Press, t1, |e| out.push(e));
        let deadline = engine.next_deadline().expect("expected tap_hold deadline");
        engine.on_tick(deadline + Duration::from_millis(1), |e| out.push(e));
        assert!(engine.next_deadline().is_none());

        engine.on_raw_key(
            KeyCode::J,
            KeyState::Press,
            deadline + Duration::from_millis(10),
            |e| out.push(e),
        );
        engine.on_raw_key(
            KeyCode::J,
            KeyState::Release,
            deadline + Duration::from_millis(20),
            |e| out.push(e),
        );
        engine.on_raw_key(
            KeyCode::SPACE,
            KeyState::Release,
            deadline + Duration::from_millis(30),
            |e| out.push(e),
        );
        assert_eq!(
            out,
            vec![
                key_ev(KeyCode::DOWN, KeyState::Press),
                key_ev(KeyCode::DOWN, KeyState::Release),
            ]
        );
    }

    #[test]
    fn hot_reload_releases_held_keys() {
        let mut engine = InputdEngine::new();
        let mut out = Vec::new();
        let t0 = Instant::now();

        engine.update_rules(
            "linux-pc",
            &simple_remap_ruleset(KeyCode::A, KeyCode::B),
            |e| {
                out.push(e);
            },
        );
        engine.on_raw_key(KeyCode::A, KeyState::Press, t0, |e| out.push(e));
        assert_eq!(out, vec![key_ev(KeyCode::B, KeyState::Press)]);
        out.clear();

        // Hot-reload to A -> C while A is still held must release B first.
        engine.update_rules(
            "linux-pc",
            &simple_remap_ruleset(KeyCode::A, KeyCode::C),
            |e| {
                out.push(e);
            },
        );
        assert_eq!(out, vec![key_ev(KeyCode::B, KeyState::Release)]);
    }

    #[test]
    fn pause_and_resume_release_held_keys_and_toggle_passthrough() {
        let mut engine = InputdEngine::new();
        let mut out = Vec::new();
        let t0 = Instant::now();

        engine.update_rules(
            "linux-pc",
            &simple_remap_ruleset(KeyCode::A, KeyCode::B),
            |e| {
                out.push(e);
            },
        );
        engine.on_raw_key(KeyCode::A, KeyState::Press, t0, |e| out.push(e));
        out.clear();

        // Pausing while A is held releases B.
        engine.set_paused(true, |e| out.push(e));
        assert!(engine.is_paused());
        assert_eq!(out, vec![key_ev(KeyCode::B, KeyState::Release)]);
        out.clear();

        // While paused, A passes through raw.
        engine.on_raw_key(
            KeyCode::A,
            KeyState::Press,
            t0 + Duration::from_millis(50),
            |e| out.push(e),
        );
        assert_eq!(out, vec![key_ev(KeyCode::A, KeyState::Press)]);
        out.clear();

        // Resuming re-enables A -> B.
        engine.set_paused(false, |e| out.push(e));
        assert!(!engine.is_paused());
        engine.on_raw_key(
            KeyCode::A,
            KeyState::Press,
            t0 + Duration::from_millis(100),
            |e| out.push(e),
        );
        assert_eq!(out, vec![key_ev(KeyCode::B, KeyState::Press)]);
    }

    #[test]
    fn pre_stage_emergency_guard_trips_even_when_esc_is_remapped() {
        let mut engine = InputdEngine::new();
        let mut out = Vec::new();
        let t0 = Instant::now();

        // Remap Esc -> CapsLock and A -> B so both are active.
        let ruleset = RuleSet {
            rules: vec![NamedRule {
                name: "remap_esc_and_a".to_string(),
                rule: Rule {
                    when: vec![],
                    r#do: vec![
                        Action::Remap(KeyName(KeyCode::ESC), KeyName(KeyCode::CAPS_LOCK)),
                        Action::Remap(KeyName(KeyCode::A), KeyName(KeyCode::B)),
                    ],
                },
            }],
        };
        engine.update_rules("linux-pc", &ruleset, |e| out.push(e));

        // Hold A (emits B Press).
        engine.on_raw_key(KeyCode::A, KeyState::Press, t0, |e| out.push(e));
        assert_eq!(out, vec![key_ev(KeyCode::B, KeyState::Press)]);
        out.clear();

        // Tap Esc 3 times rapidly within 600ms.
        let outcome1 = engine.on_raw_key(
            KeyCode::ESC,
            KeyState::Press,
            t0 + Duration::from_millis(50),
            |e| out.push(e),
        );
        engine.on_raw_key(
            KeyCode::ESC,
            KeyState::Release,
            t0 + Duration::from_millis(80),
            |e| out.push(e),
        );
        let outcome2 = engine.on_raw_key(
            KeyCode::ESC,
            KeyState::Press,
            t0 + Duration::from_millis(150),
            |e| out.push(e),
        );
        engine.on_raw_key(
            KeyCode::ESC,
            KeyState::Release,
            t0 + Duration::from_millis(180),
            |e| out.push(e),
        );
        assert!(!outcome1.emergency_tripped);
        assert!(!outcome2.emergency_tripped);
        assert!(!engine.is_emergency_tripped());
        out.clear();

        // 3rd Esc press within 600ms trips emergency guard: flushes held B Release,
        // enters passthrough, and emits raw Esc Press.
        let outcome3 = engine.on_raw_key(
            KeyCode::ESC,
            KeyState::Press,
            t0 + Duration::from_millis(250),
            |e| out.push(e),
        );
        assert!(outcome3.emergency_tripped);
        assert_eq!(outcome3.overlay_event, None);
        assert!(engine.is_emergency_tripped());
        assert!(engine.is_paused());
        assert_eq!(
            out,
            vec![
                key_ev(KeyCode::B, KeyState::Release),
                key_ev(KeyCode::ESC, KeyState::Press),
            ]
        );
        out.clear();

        // Subsequent A press passes through raw instead of remapping to B.
        engine.on_raw_key(
            KeyCode::A,
            KeyState::Press,
            t0 + Duration::from_millis(300),
            |e| out.push(e),
        );
        assert_eq!(out, vec![key_ev(KeyCode::A, KeyState::Press)]);
        out.clear();

        // Explicit unpause via IPC clears emergency trip and restores remapping.
        engine.set_paused(false, |e| out.push(e));
        assert!(!engine.is_emergency_tripped());
        assert!(!engine.is_paused());
        engine.on_raw_key(
            KeyCode::A,
            KeyState::Press,
            t0 + Duration::from_millis(400),
            |e| out.push(e),
        );
        assert_eq!(out, vec![key_ev(KeyCode::B, KeyState::Press)]);
    }

    #[test]
    fn overlay_hotkey_fires_and_suppresses_space_without_blocking_emergency_guard() {
        let mut engine = InputdEngine::new();
        let mut out = Vec::new();
        let t0 = Instant::now();

        engine.set_overlay_hotkeys(vec![OverlayHotkeyBinding::default()]);

        // Press Ctrl+Alt+Space: modifiers pass through, Space press & release are suppressed,
        // emitting Press on trigger press and Release on trigger release.
        let o_ctrl = engine.on_raw_key(KeyCode::LEFT_CTRL, KeyState::Press, t0, |e| out.push(e));
        assert_eq!(o_ctrl.overlay_event, None);
        let o_alt = engine.on_raw_key(
            KeyCode::LEFT_ALT,
            KeyState::Press,
            t0 + Duration::from_millis(10),
            |e| out.push(e),
        );
        assert_eq!(o_alt.overlay_event, None);
        let o_space_press = engine.on_raw_key(
            KeyCode::SPACE,
            KeyState::Press,
            t0 + Duration::from_millis(20),
            |e| out.push(e),
        );
        assert_eq!(
            o_space_press.overlay_event,
            Some((0, OverlayHotkeyEvent::Press))
        );
        assert!(!o_space_press.emergency_tripped);

        let o_space_rel = engine.on_raw_key(
            KeyCode::SPACE,
            KeyState::Release,
            t0 + Duration::from_millis(30),
            |e| out.push(e),
        );
        assert_eq!(
            o_space_rel.overlay_event,
            Some((0, OverlayHotkeyEvent::Release))
        );

        let o_alt_rel = engine.on_raw_key(
            KeyCode::LEFT_ALT,
            KeyState::Release,
            t0 + Duration::from_millis(40),
            |e| out.push(e),
        );
        assert_eq!(o_alt_rel.overlay_event, None);
        let o_ctrl_rel = engine.on_raw_key(
            KeyCode::LEFT_CTRL,
            KeyState::Release,
            t0 + Duration::from_millis(50),
            |e| out.push(e),
        );
        assert_eq!(o_ctrl_rel.overlay_event, None);

        assert_eq!(
            out,
            vec![
                key_ev(KeyCode::LEFT_CTRL, KeyState::Press),
                key_ev(KeyCode::LEFT_ALT, KeyState::Press),
                key_ev(KeyCode::LEFT_ALT, KeyState::Release),
                key_ev(KeyCode::LEFT_CTRL, KeyState::Release),
            ],
            "Space press and release must not leak to uinput"
        );
        out.clear();

        // Modifier released before trigger: emits Release immediately (passing the
        // modifier release through so it does not stick), and still suppresses the
        // eventual Space release without emitting a duplicate Release.
        engine.on_raw_key(
            KeyCode::LEFT_CTRL,
            KeyState::Press,
            t0 + Duration::from_millis(60),
            |e| out.push(e),
        );
        engine.on_raw_key(
            KeyCode::LEFT_ALT,
            KeyState::Press,
            t0 + Duration::from_millis(65),
            |e| out.push(e),
        );
        let o_press2 = engine.on_raw_key(
            KeyCode::SPACE,
            KeyState::Press,
            t0 + Duration::from_millis(70),
            |e| out.push(e),
        );
        assert_eq!(o_press2.overlay_event, Some((0, OverlayHotkeyEvent::Press)));
        let o_mod_rel = engine.on_raw_key(
            KeyCode::LEFT_ALT,
            KeyState::Release,
            t0 + Duration::from_millis(75),
            |e| out.push(e),
        );
        assert_eq!(
            o_mod_rel.overlay_event,
            Some((0, OverlayHotkeyEvent::Release))
        );
        let o_space_rel2 = engine.on_raw_key(
            KeyCode::SPACE,
            KeyState::Release,
            t0 + Duration::from_millis(80),
            |e| out.push(e),
        );
        assert_eq!(o_space_rel2.overlay_event, None);
        let o_ctrl_rel2 = engine.on_raw_key(
            KeyCode::LEFT_CTRL,
            KeyState::Release,
            t0 + Duration::from_millis(85),
            |e| out.push(e),
        );
        assert_eq!(o_ctrl_rel2.overlay_event, None);
        assert_eq!(
            out,
            vec![
                key_ev(KeyCode::LEFT_CTRL, KeyState::Press),
                key_ev(KeyCode::LEFT_ALT, KeyState::Press),
                key_ev(KeyCode::LEFT_ALT, KeyState::Release),
                key_ev(KeyCode::LEFT_CTRL, KeyState::Release),
            ],
            "Modifier releases must pass through while Space stays suppressed"
        );
        out.clear();

        // Works even while remapping is paused.
        engine.set_paused(true, |e| out.push(e));
        engine.on_raw_key(
            KeyCode::LEFT_CTRL,
            KeyState::Press,
            t0 + Duration::from_millis(100),
            |e| out.push(e),
        );
        engine.on_raw_key(
            KeyCode::LEFT_ALT,
            KeyState::Press,
            t0 + Duration::from_millis(110),
            |e| out.push(e),
        );
        let o_paused = engine.on_raw_key(
            KeyCode::SPACE,
            KeyState::Press,
            t0 + Duration::from_millis(120),
            |e| out.push(e),
        );
        assert_eq!(
            o_paused.overlay_event,
            Some((0, OverlayHotkeyEvent::Press))
        );
        assert!(!out.contains(&key_ev(KeyCode::SPACE, KeyState::Press)));
        let o_paused_rel = engine.on_raw_key(
            KeyCode::SPACE,
            KeyState::Release,
            t0 + Duration::from_millis(130),
            |e| out.push(e),
        );
        assert_eq!(
            o_paused_rel.overlay_event,
            Some((0, OverlayHotkeyEvent::Release))
        );
        engine.on_raw_key(
            KeyCode::LEFT_ALT,
            KeyState::Release,
            t0 + Duration::from_millis(140),
            |e| out.push(e),
        );
        engine.on_raw_key(
            KeyCode::LEFT_CTRL,
            KeyState::Release,
            t0 + Duration::from_millis(150),
            |e| out.push(e),
        );
        engine.set_paused(false, |e| out.push(e));
        out.clear();

        // Esc x3 pre-stage emergency guard still trips cleanly while overlay hotkey is enabled.
        let t_esc = t0 + Duration::from_millis(300);
        for i in 0..3u64 {
            let outcome = engine.on_raw_key(
                KeyCode::ESC,
                KeyState::Press,
                t_esc + Duration::from_millis(i * 80),
                |e| out.push(e),
            );
            if i < 2 {
                assert!(!outcome.emergency_tripped);
            } else {
                assert!(outcome.emergency_tripped);
                assert_eq!(outcome.overlay_event, None);
            }
            engine.on_raw_key(
                KeyCode::ESC,
                KeyState::Release,
                t_esc + Duration::from_millis(i * 80 + 20),
                |e| out.push(e),
            );
        }
        assert!(engine.is_emergency_tripped());
    }

    #[test]
    fn remote_focus_passes_overlay_hotkey_and_remapped_keys_raw_without_intercept() {
        let mut engine = InputdEngine::new();
        let mut out = Vec::new();
        let t0 = Instant::now();

        engine.set_overlay_hotkeys(vec![OverlayHotkeyBinding::default()]);
        engine.update_rules(
            "linux-pc",
            &simple_remap_ruleset(KeyCode::A, KeyCode::B),
            |e| {
                out.push(e);
            },
        );
        engine.set_focus_local(false, |e| out.push(e));
        assert!(out.is_empty());

        // Ctrl+Alt+Space must pass straight through raw without firing OverlayHotkeyEvent.
        for (idx, (code, state)) in [
            (KeyCode::LEFT_CTRL, KeyState::Press),
            (KeyCode::LEFT_ALT, KeyState::Press),
            (KeyCode::SPACE, KeyState::Press),
            (KeyCode::SPACE, KeyState::Release),
            (KeyCode::LEFT_ALT, KeyState::Release),
            (KeyCode::LEFT_CTRL, KeyState::Release),
        ]
        .into_iter()
        .enumerate()
        {
            let outcome = engine.on_raw_key(
                code,
                state,
                t0 + Duration::from_millis((idx as u64) * 10),
                |e| out.push(e),
            );
            assert_eq!(outcome.overlay_event, None);
            assert!(!outcome.emergency_tripped);
        }

        assert_eq!(
            out,
            vec![
                key_ev(KeyCode::LEFT_CTRL, KeyState::Press),
                key_ev(KeyCode::LEFT_ALT, KeyState::Press),
                key_ev(KeyCode::SPACE, KeyState::Press),
                key_ev(KeyCode::SPACE, KeyState::Release),
                key_ev(KeyCode::LEFT_ALT, KeyState::Release),
                key_ev(KeyCode::LEFT_CTRL, KeyState::Release),
            ]
        );
        out.clear();

        // A -> B local rule must not apply while focus is remote: A passes through raw.
        engine.on_raw_key(
            KeyCode::A,
            KeyState::Press,
            t0 + Duration::from_millis(100),
            |e| out.push(e),
        );
        engine.on_raw_key(
            KeyCode::A,
            KeyState::Release,
            t0 + Duration::from_millis(120),
            |e| out.push(e),
        );
        assert_eq!(
            out,
            vec![
                key_ev(KeyCode::A, KeyState::Press),
                key_ev(KeyCode::A, KeyState::Release),
            ]
        );
        out.clear();

        // Returning focus to local restores both A -> B and Ctrl+Alt+Space detection.
        engine.set_focus_local(true, |e| out.push(e));
        engine.on_raw_key(
            KeyCode::A,
            KeyState::Press,
            t0 + Duration::from_millis(200),
            |e| out.push(e),
        );
        assert_eq!(out, vec![key_ev(KeyCode::B, KeyState::Press)]);
    }

    #[test]
    fn switching_focus_local_to_remote_releases_held_remapped_output_key() {
        let mut engine = InputdEngine::new();
        let mut out = Vec::new();
        let t0 = Instant::now();

        engine.set_overlay_hotkeys(vec![OverlayHotkeyBinding::default()]);
        engine.update_rules(
            "linux-pc",
            &simple_remap_ruleset(KeyCode::A, KeyCode::B),
            |e| {
                out.push(e);
            },
        );

        // Hold A locally -> emits B Press.
        engine.on_raw_key(KeyCode::A, KeyState::Press, t0, |e| out.push(e));
        assert_eq!(out, vec![key_ev(KeyCode::B, KeyState::Press)]);
        out.clear();

        // Transitioning focus from local -> remote must flush held B Release.
        engine.set_focus_local(false, |e| out.push(e));
        assert_eq!(out, vec![key_ev(KeyCode::B, KeyState::Release)]);
        out.clear();

        // Repeated set_focus_local(false) is a no-op.
        engine.set_focus_local(false, |e| out.push(e));
        assert!(out.is_empty());
    }
}
