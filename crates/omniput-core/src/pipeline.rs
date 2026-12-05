//! Hot-path input pipeline primitives: pre-stage [`EmergencyHomeGuard`],
//! allocation-free [`HotkeyDetector`], and `StageChain` construction from
//! `omniput-config` rule sets.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use omniput_backend::{GuardVerdict, RawGuard};
use omniput_config::{
    Action, Condition, EmergencyConfig, HotkeyConfig, LayoutDirection, MAX_EMERGENCY_COUNT,
    RuleSet, Target, UserConfig,
};
use omniput_net::EvdevBitset;
use omniput_proto::{ButtonCode, Event, KeyCode, KeyState};
use omniput_remap_engine::{
    ChordMapStage, PointerFactorHandle, PointerSpeedStage, RemapStage, StageChain, SwapStage,
};

/// Required simultaneous hold duration of left and right pointer buttons to
/// trigger the mouse-only emergency escape.
pub const MOUSE_EMERGENCY_HOLD: Duration = Duration::from_secs(2);

/// Which raw emergency escape gesture fired [`EmergencyHomeGuard`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmergencyTrigger {
    /// Left + Right pointer buttons held simultaneously for 2 seconds.
    Mouse,
    /// Configured keyboard emergency key pressed rapidly within its time window.
    Keyboard,
}

/// Lock-free packed [`EmergencyConfig`] handle read by [`EmergencyHomeGuard`]
/// on the raw input path without locking or allocating.
#[derive(Debug, Clone)]
pub struct EmergencyConfigHandle {
    packed: Arc<AtomicU64>,
}

impl Default for EmergencyConfigHandle {
    fn default() -> Self {
        Self::new(&EmergencyConfig::default())
    }
}

impl EmergencyConfigHandle {
    /// Creates a handle initialized from `cfg`.
    #[must_use]
    pub fn new(cfg: &EmergencyConfig) -> Self {
        Self {
            packed: Arc::new(AtomicU64::new(pack_emergency_config(cfg))),
        }
    }

    /// Atomically publishes an updated [`EmergencyConfig`].
    pub fn set(&self, cfg: &EmergencyConfig) {
        self.packed
            .store(pack_emergency_config(cfg), Ordering::Release);
    }

    #[inline]
    fn get_packed(&self) -> u64 {
        self.packed.load(Ordering::Acquire)
    }
}

fn pack_emergency_config(cfg: &EmergencyConfig) -> u64 {
    let key = u64::from(cfg.key.code().raw());
    let count = u64::from(cfg.count.clamp(1, MAX_EMERGENCY_COUNT));
    let window_ms = cfg.window_ms.clamp(1, 10_000);
    (key << 48) | (count << 32) | window_ms
}

fn unpack_emergency_config(packed: u64) -> (KeyCode, usize, Duration) {
    let key = KeyCode::from_raw((packed >> 48) as u16);
    let count = (((packed >> 32) & 0xFFFF) as usize).clamp(1, MAX_EMERGENCY_COUNT as usize);
    let window_ms = (packed & 0xFFFF_FFFF).max(1);
    (key, count, Duration::from_millis(window_ms))
}

/// Pre-stage emergency escape guard evaluated on raw input before any remap
/// stage runs:
///
/// 1. **Mouse-only emergency:** holding `BTN_LEFT` and `BTN_RIGHT` together
///    for [`MOUSE_EMERGENCY_HOLD`] (`2 s`).
/// 2. **Keyboard emergency:** pressing the configured key (`Esc` by default)
///    `count` times (`3` by default) within `window_ms` (`600 ms` total by
///    default, presses only).
///
/// Never allocates on the hot path, never blocks, and never logs key presses.
#[derive(Debug)]
pub struct EmergencyHomeGuard {
    left_held: bool,
    right_held: bool,
    both_held_since: Option<Instant>,
    key: KeyCode,
    required_count: usize,
    window: Duration,
    tap_ring: [Option<Instant>; MAX_EMERGENCY_COUNT as usize],
    tap_len: usize,
    last_trigger: Option<EmergencyTrigger>,
    shared_cfg: Option<EmergencyConfigHandle>,
    last_packed: u64,
}

impl Default for EmergencyHomeGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl EmergencyHomeGuard {
    /// Creates a guard with the default emergency configuration (`Esc` x3 within
    /// 600 ms, plus mouse Left+Right 2 s hold).
    #[must_use]
    pub fn new() -> Self {
        Self::from_config(&EmergencyConfig::default())
    }

    /// Creates a guard configured from [`EmergencyConfig`].
    #[must_use]
    pub fn from_config(cfg: &EmergencyConfig) -> Self {
        let packed = pack_emergency_config(cfg);
        let (key, required_count, window) = unpack_emergency_config(packed);
        Self {
            left_held: false,
            right_held: false,
            both_held_since: None,
            key,
            required_count,
            window,
            tap_ring: [None; MAX_EMERGENCY_COUNT as usize],
            tap_len: 0,
            last_trigger: None,
            shared_cfg: None,
            last_packed: packed,
        }
    }

    /// Creates a guard backed by a live atomic [`EmergencyConfigHandle`].
    #[must_use]
    pub fn from_handle(handle: EmergencyConfigHandle) -> Self {
        let packed = handle.get_packed();
        let (key, required_count, window) = unpack_emergency_config(packed);
        Self {
            left_held: false,
            right_held: false,
            both_held_since: None,
            key,
            required_count,
            window,
            tap_ring: [None; MAX_EMERGENCY_COUNT as usize],
            tap_len: 0,
            last_trigger: None,
            shared_cfg: Some(handle),
            last_packed: packed,
        }
    }

    #[inline]
    fn sync_shared_config(&mut self) {
        if let Some(handle) = &self.shared_cfg {
            let packed = handle.get_packed();
            if packed != self.last_packed {
                self.last_packed = packed;
                let (next_key, count, window) = unpack_emergency_config(packed);
                if self.key != next_key {
                    self.tap_ring = [None; MAX_EMERGENCY_COUNT as usize];
                    self.tap_len = 0;
                }
                self.key = next_key;
                self.required_count = count;
                self.window = window;
            }
        }
    }

    /// Resets transient held-button and tap-sequence state when a grab ends.
    pub fn reset(&mut self) {
        self.left_held = false;
        self.right_held = false;
        self.both_held_since = None;
        self.tap_ring = [None; MAX_EMERGENCY_COUNT as usize];
        self.tap_len = 0;
        self.last_trigger = None;
    }

    /// Applies an updated [`EmergencyConfig`] atomically (used by config hot reload).
    pub fn update_config(&mut self, cfg: &EmergencyConfig) {
        let next_key = cfg.key.code();
        if self.key != next_key {
            self.tap_ring = [None; MAX_EMERGENCY_COUNT as usize];
            self.tap_len = 0;
        }
        self.key = next_key;
        self.required_count = (cfg.count as usize).clamp(1, MAX_EMERGENCY_COUNT as usize);
        self.window = Duration::from_millis(cfg.window_ms.max(1));
    }

    /// Returns which emergency gesture triggered most recently in this grab
    /// session, if any.
    #[must_use]
    pub const fn last_trigger(&self) -> Option<EmergencyTrigger> {
        self.last_trigger
    }

    /// Evaluates a raw [`Event`] at explicit timestamp `now`.
    pub fn inspect_raw_at(&mut self, event: Event, now: Instant) -> GuardVerdict {
        self.sync_shared_config();
        match event {
            Event::Button {
                code: ButtonCode::LEFT,
                state,
            } => {
                if let Some(since) = self.both_held_since
                    && now.saturating_duration_since(since) >= MOUSE_EMERGENCY_HOLD
                {
                    self.last_trigger = Some(EmergencyTrigger::Mouse);
                    return GuardVerdict::TriggerHome;
                }
                self.left_held = state.is_pressed();
                self.sync_mouse_hold(now);
                GuardVerdict::Pass
            }
            Event::Button {
                code: ButtonCode::RIGHT,
                state,
            } => {
                if let Some(since) = self.both_held_since
                    && now.saturating_duration_since(since) >= MOUSE_EMERGENCY_HOLD
                {
                    self.last_trigger = Some(EmergencyTrigger::Mouse);
                    return GuardVerdict::TriggerHome;
                }
                self.right_held = state.is_pressed();
                self.sync_mouse_hold(now);
                GuardVerdict::Pass
            }
            Event::Key {
                code,
                state: KeyState::Press,
            } => {
                if code == self.key {
                    self.record_key_tap(now)
                } else {
                    self.tap_len = 0;
                    GuardVerdict::Pass
                }
            }
            Event::Key {
                state: KeyState::Release,
                ..
            } => GuardVerdict::Pass,
            _ => GuardVerdict::Pass,
        }
    }

    /// Evaluates time-based emergency triggers at explicit timestamp `now`.
    pub fn on_tick_at(&mut self, now: Instant) -> GuardVerdict {
        if let Some(since) = self.both_held_since
            && now.saturating_duration_since(since) >= MOUSE_EMERGENCY_HOLD
        {
            self.last_trigger = Some(EmergencyTrigger::Mouse);
            return GuardVerdict::TriggerHome;
        }
        GuardVerdict::Pass
    }

    /// Returns the next deadline at which the mouse two-button hold will fire.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        self.both_held_since
            .map(|since| since + MOUSE_EMERGENCY_HOLD)
    }

    fn sync_mouse_hold(&mut self, now: Instant) {
        if self.left_held && self.right_held {
            if self.both_held_since.is_none() {
                self.both_held_since = Some(now);
            }
        } else {
            self.both_held_since = None;
        }
    }

    fn record_key_tap(&mut self, now: Instant) -> GuardVerdict {
        if self.required_count <= 1 {
            self.tap_len = 0;
            self.last_trigger = Some(EmergencyTrigger::Keyboard);
            return GuardVerdict::TriggerHome;
        }

        // Drop taps outside `self.window` relative to `now`.
        let mut keep_from = 0usize;
        while keep_from < self.tap_len {
            if let Some(ts) = self.tap_ring[keep_from]
                && now.saturating_duration_since(ts) <= self.window
            {
                break;
            }
            keep_from += 1;
        }
        if keep_from > 0 {
            let remaining = self.tap_len - keep_from;
            for i in 0..remaining {
                self.tap_ring[i] = self.tap_ring[keep_from + i];
            }
            for i in remaining..self.tap_len {
                self.tap_ring[i] = None;
            }
            self.tap_len = remaining;
        }

        if self.tap_len + 1 >= self.required_count {
            self.tap_len = 0;
            self.tap_ring = [None; MAX_EMERGENCY_COUNT as usize];
            self.last_trigger = Some(EmergencyTrigger::Keyboard);
            return GuardVerdict::TriggerHome;
        }

        self.tap_ring[self.tap_len] = Some(now);
        self.tap_len += 1;
        GuardVerdict::Pass
    }
}

impl RawGuard for EmergencyHomeGuard {
    fn inspect_raw(&mut self, event: Event) -> GuardVerdict {
        self.inspect_raw_at(event, Instant::now())
    }

    fn on_tick(&mut self, now: Instant) -> GuardVerdict {
        self.on_tick_at(now)
    }

    fn next_deadline(&self) -> Option<Instant> {
        Self::next_deadline(self)
    }
}

/// Focus-switching action triggered by a configured hotkey chord.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    Switch(LayoutDirection),
    Home,
}

/// Result of feeding a single [`Event`] to [`HotkeyDetector`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyOutcome {
    /// Event was not consumed by any hotkey; forward it normally.
    Pass,
    /// Event was consumed by a hotkey (`Some(action)` on trigger press, or
    /// `None` when suppressing the matching release of that trigger key).
    Consumed(Option<HotkeyAction>),
}

#[derive(Debug, Clone)]
struct HotkeyBinding {
    keys: Vec<KeyCode>,
    action: HotkeyAction,
}

/// Allocation-free chord matcher for focus-switching hotkeys.
#[derive(Debug, Clone)]
pub struct HotkeyDetector {
    bindings: [Option<HotkeyBinding>; 5],
    held: EvdevBitset,
    suppressed_release: Option<KeyCode>,
}

impl HotkeyDetector {
    /// Builds a detector from [`HotkeyConfig`], resolving key chords once at startup.
    #[must_use]
    pub fn from_config(cfg: &HotkeyConfig) -> Self {
        let make = |keys: &[omniput_config::KeyName], action: HotkeyAction| {
            if keys.is_empty() {
                None
            } else {
                Some(HotkeyBinding {
                    keys: keys.iter().map(|k| k.code()).collect(),
                    action,
                })
            }
        };

        Self {
            bindings: [
                make(&cfg.home.0, HotkeyAction::Home),
                make(
                    &cfg.switch_left.0,
                    HotkeyAction::Switch(LayoutDirection::Left),
                ),
                make(
                    &cfg.switch_right.0,
                    HotkeyAction::Switch(LayoutDirection::Right),
                ),
                cfg.switch_up
                    .as_ref()
                    .and_then(|c| make(&c.0, HotkeyAction::Switch(LayoutDirection::Up))),
                cfg.switch_down
                    .as_ref()
                    .and_then(|c| make(&c.0, HotkeyAction::Switch(LayoutDirection::Down))),
            ],
            held: EvdevBitset::new(),
            suppressed_release: None,
        }
    }

    /// Resets held-key tracking (for example when returning to local control).
    pub fn reset(&mut self) {
        self.held.clear();
        self.suppressed_release = None;
    }

    /// Replaces the active hotkey bindings from `cfg` (used by config hot reload).
    pub fn update_config(&mut self, cfg: &HotkeyConfig) {
        let next = Self::from_config(cfg);
        self.bindings = next.bindings;
    }

    /// Updates held state and checks whether `ev` triggers a focus hotkey.
    pub fn on_event(&mut self, ev: Event) -> HotkeyOutcome {
        match ev {
            Event::Key {
                code,
                state: KeyState::Press,
            } => {
                let newly_pressed = !self.held.contains(code.raw());
                self.held.insert(code.raw());
                if !newly_pressed {
                    return HotkeyOutcome::Pass;
                }
                for binding in self.bindings.iter().flatten() {
                    if binding.keys.contains(&code)
                        && binding.keys.iter().all(|k| self.held.contains(k.raw()))
                    {
                        self.suppressed_release = Some(code);
                        return HotkeyOutcome::Consumed(Some(binding.action));
                    }
                }
                HotkeyOutcome::Pass
            }
            Event::Key {
                code,
                state: KeyState::Release,
            } => {
                self.held.remove(code.raw());
                if self.suppressed_release == Some(code) {
                    self.suppressed_release = None;
                    return HotkeyOutcome::Consumed(None);
                }
                HotkeyOutcome::Pass
            }
            _ => HotkeyOutcome::Pass,
        }
    }
}

/// Builds `(source_chain, target_chain)` from parsed [`RuleSet`]s.
///
/// - Rules with `to(pc(...))` conditions are evaluated against `local_name` and
///   placed in `target_chain` when they match this PC as target.
/// - Rules without `to(...)` conditions whose remaining `app`/`device`
///   conditions match globally (`*` or absent) are placed in `source_chain`.
/// - `tap_hold` actions have no runtime stage in `omniput-remap-engine` yet
///   and are skipped.
#[must_use]
pub fn build_stage_chains(local_name: &str, rulesets: &[RuleSet]) -> (StageChain, StageChain) {
    let mut source_chain = StageChain::new();
    let mut target_chain = StageChain::new();

    for ruleset in rulesets {
        for named in &ruleset.rules {
            if named.rule.when.iter().any(contains_to_condition) {
                if eval_when(&named.rule.when, Some(local_name)) {
                    push_actions(&mut target_chain, &named.rule.r#do);
                }
            } else if eval_when(&named.rule.when, None) {
                push_actions(&mut source_chain, &named.rule.r#do);
            }
        }
    }

    (source_chain, target_chain)
}

/// Loads all parseable rule files referenced by `user_cfg` and builds `(source_chain, target_chain)`.
///
/// Rule files that fail to parse (for example, call-syntax rule files blocked
/// on upstream `tomet` `Value::Call` serde support) are logged with a warning
/// and skipped so the daemon remains functional with whatever parses.
pub fn load_stage_chains(
    local_name: &str,
    user_cfg: &UserConfig,
    config_path: Option<&Path>,
) -> (StageChain, StageChain) {
    load_stage_chains_with_pointer_factor(
        local_name,
        user_cfg,
        config_path,
        PointerFactorHandle::default(),
    )
}

/// Loads all parseable rule files referenced by `user_cfg` and builds
/// `(source_chain, target_chain)`, inserting [`PointerSpeedStage`] at the front
/// of `source_chain` backed by `pointer_factor`.
pub fn load_stage_chains_with_pointer_factor(
    local_name: &str,
    user_cfg: &UserConfig,
    config_path: Option<&Path>,
    pointer_factor: PointerFactorHandle,
) -> (StageChain, StageChain) {
    load_stage_chains_with_pointer_factor_and_logger(
        local_name,
        user_cfg,
        config_path,
        pointer_factor,
        &crate::DaemonLogger::default(),
    )
}

pub(crate) fn load_stage_chains_with_pointer_factor_and_logger(
    local_name: &str,
    user_cfg: &UserConfig,
    config_path: Option<&Path>,
    pointer_factor: PointerFactorHandle,
    logger: &crate::DaemonLogger,
) -> (StageChain, StageChain) {
    let paths = match config_path {
        Some(p) => user_cfg.resolved_rule_files(p),
        None => user_cfg.rule_files.clone(),
    };

    let mut rulesets = Vec::new();
    for path in paths {
        match std::fs::read_to_string(&path) {
            Ok(src) => match omniput_config::check_str(Some(&path), &src) {
                Ok(rs) => rulesets.push(rs),
                Err(err) => {
                    logger.log(&format!(
                        "omniput-core: skipping rule file `{}` (note: call-syntax rules await tomet Value::Call support): {err}",
                        path.display()
                    ));
                }
            },
            Err(err) => {
                logger.log(&format!(
                    "omniput-core: could not read rule file `{}`: {err}",
                    path.display()
                ));
            }
        }
    }

    let (rules_source, target_chain) = build_stage_chains(local_name, &rulesets);
    let mut source_chain = StageChain::new();
    source_chain.push(Box::new(PointerSpeedStage::with_handle(pointer_factor)));
    source_chain.push(Box::new(rules_source));
    (source_chain, target_chain)
}

fn contains_to_condition(cond: &Condition) -> bool {
    match cond {
        Condition::To(_) => true,
        Condition::Not(inner) => contains_to_condition(inner),
        Condition::App(_) | Condition::Device(_) => false,
    }
}

fn eval_when(when: &[Condition], local_target_name: Option<&str>) -> bool {
    when.iter().all(|c| eval_condition(c, local_target_name))
}

fn eval_condition(cond: &Condition, local_target_name: Option<&str>) -> bool {
    match cond {
        Condition::To(Target::Pc(name)) => local_target_name == Some(name.as_str()),
        Condition::App(pattern) | Condition::Device(pattern) => pattern == "*",
        Condition::Not(inner) => !eval_condition(inner, local_target_name),
    }
}

fn push_actions(chain: &mut StageChain, actions: &[Action]) {
    for action in actions {
        match action {
            Action::Remap(from, to) => {
                chain.push(Box::new(RemapStage::new(from.code(), to.code())));
            }
            Action::Swap(a, b) => {
                chain.push(Box::new(SwapStage::new(a.code(), b.code())));
            }
            Action::Map(chord, to) => {
                let codes: Vec<KeyCode> = chord.0.iter().map(|k| k.code()).collect();
                if let Some(stage) = ChordMapStage::from_chord(&codes, to.code()) {
                    chain.push(Box::new(stage));
                }
            }
            Action::TapHold { .. } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omniput_remap_engine::{FocusChange, Stage, StageCx};

    #[test]
    fn emergency_guard_default_esc_x3_within_window_triggers_and_slower_does_not() {
        let mut guard = EmergencyHomeGuard::new();
        let t0 = Instant::now();

        // Slow Esc taps (> 600 ms total) must not trigger.
        assert_eq!(
            guard.inspect_raw_at(
                Event::Key {
                    code: KeyCode::ESC,
                    state: KeyState::Press,
                },
                t0,
            ),
            GuardVerdict::Pass
        );
        assert_eq!(
            guard.inspect_raw_at(
                Event::Key {
                    code: KeyCode::ESC,
                    state: KeyState::Release,
                },
                t0 + Duration::from_millis(50),
            ),
            GuardVerdict::Pass
        );
        assert_eq!(
            guard.inspect_raw_at(
                Event::Key {
                    code: KeyCode::ESC,
                    state: KeyState::Press,
                },
                t0 + Duration::from_millis(350),
            ),
            GuardVerdict::Pass
        );
        assert_eq!(
            guard.inspect_raw_at(
                Event::Key {
                    code: KeyCode::ESC,
                    state: KeyState::Press,
                },
                t0 + Duration::from_millis(650),
            ),
            GuardVerdict::Pass
        );

        // Quick follow-up within 600 ms of the second tap (350..=900 = 550 ms) triggers!
        assert_eq!(
            guard.inspect_raw_at(
                Event::Key {
                    code: KeyCode::ESC,
                    state: KeyState::Press,
                },
                t0 + Duration::from_millis(900),
            ),
            GuardVerdict::TriggerHome
        );
        assert_eq!(guard.last_trigger(), Some(EmergencyTrigger::Keyboard));

        // Legacy LeftShift + RightShift + Esc must NOT trigger anymore.
        guard.reset();
        for code in [KeyCode::LEFT_SHIFT, KeyCode::RIGHT_SHIFT, KeyCode::ESC] {
            assert_eq!(
                guard.inspect_raw_at(
                    Event::Key {
                        code,
                        state: KeyState::Press,
                    },
                    t0,
                ),
                GuardVerdict::Pass
            );
        }
    }

    #[test]
    fn emergency_guard_respects_custom_key_and_count_and_releases_ignore() {
        let cfg = EmergencyConfig {
            key: omniput_config::KeyName(KeyCode::F12),
            count: 2,
            window_ms: 400,
        };
        let mut guard = EmergencyHomeGuard::from_config(&cfg);
        let t0 = Instant::now();

        // Esc no longer triggers when configured to F12.
        for i in 0..3 {
            assert_eq!(
                guard.inspect_raw_at(
                    Event::Key {
                        code: KeyCode::ESC,
                        state: KeyState::Press,
                    },
                    t0 + Duration::from_millis(i * 50),
                ),
                GuardVerdict::Pass
            );
        }

        // Another key interrupts F12 streak.
        assert_eq!(
            guard.inspect_raw_at(
                Event::Key {
                    code: KeyCode::F12,
                    state: KeyState::Press,
                },
                t0 + Duration::from_millis(200),
            ),
            GuardVerdict::Pass
        );
        assert_eq!(
            guard.inspect_raw_at(
                Event::Key {
                    code: KeyCode::A,
                    state: KeyState::Press,
                },
                t0 + Duration::from_millis(220),
            ),
            GuardVerdict::Pass
        );
        assert_eq!(
            guard.inspect_raw_at(
                Event::Key {
                    code: KeyCode::F12,
                    state: KeyState::Press,
                },
                t0 + Duration::from_millis(250),
            ),
            GuardVerdict::Pass
        );
        // Releases do not count or break streak.
        assert_eq!(
            guard.inspect_raw_at(
                Event::Key {
                    code: KeyCode::F12,
                    state: KeyState::Release,
                },
                t0 + Duration::from_millis(280),
            ),
            GuardVerdict::Pass
        );
        assert_eq!(
            guard.inspect_raw_at(
                Event::Key {
                    code: KeyCode::F12,
                    state: KeyState::Press,
                },
                t0 + Duration::from_millis(350),
            ),
            GuardVerdict::TriggerHome
        );
        assert_eq!(guard.last_trigger(), Some(EmergencyTrigger::Keyboard));
    }

    #[test]
    fn emergency_guard_mouse_two_button_two_second_hold() {
        let mut guard = EmergencyHomeGuard::new();
        let t0 = Instant::now();

        // Single button held for 3s does not trigger.
        assert_eq!(
            guard.inspect_raw_at(
                Event::Button {
                    code: ButtonCode::LEFT,
                    state: KeyState::Press,
                },
                t0,
            ),
            GuardVerdict::Pass
        );
        assert_eq!(guard.next_deadline(), None);
        assert_eq!(
            guard.on_tick_at(t0 + Duration::from_secs(3)),
            GuardVerdict::Pass
        );

        // Press RIGHT at t+3s -> deadline at t+5s.
        assert_eq!(
            guard.inspect_raw_at(
                Event::Button {
                    code: ButtonCode::RIGHT,
                    state: KeyState::Press,
                },
                t0 + Duration::from_secs(3),
            ),
            GuardVerdict::Pass
        );
        assert_eq!(guard.next_deadline(), Some(t0 + Duration::from_secs(5)));

        // At 1.9s (t+4.9s), does NOT trigger; releasing RIGHT disarms.
        assert_eq!(
            guard.on_tick_at(t0 + Duration::from_millis(4900)),
            GuardVerdict::Pass
        );
        assert_eq!(
            guard.inspect_raw_at(
                Event::Button {
                    code: ButtonCode::RIGHT,
                    state: KeyState::Release,
                },
                t0 + Duration::from_millis(4900),
            ),
            GuardVerdict::Pass
        );
        assert_eq!(guard.next_deadline(), None);
        assert_eq!(
            guard.on_tick_at(t0 + Duration::from_secs(6)),
            GuardVerdict::Pass
        );

        // Hold both for full 2.0s (even with pointer motion in between) -> triggers!
        assert_eq!(
            guard.inspect_raw_at(
                Event::Button {
                    code: ButtonCode::RIGHT,
                    state: KeyState::Press,
                },
                t0 + Duration::from_secs(6),
            ),
            GuardVerdict::Pass
        );
        assert_eq!(
            guard.inspect_raw_at(
                Event::PointerMotion { dx: 1, dy: -1 },
                t0 + Duration::from_millis(7000),
            ),
            GuardVerdict::Pass
        );
        assert_eq!(
            guard.on_tick_at(t0 + Duration::from_millis(7900)),
            GuardVerdict::Pass
        );
        assert_eq!(
            guard.on_tick_at(t0 + Duration::from_secs(8)),
            GuardVerdict::TriggerHome
        );
        assert_eq!(guard.last_trigger(), Some(EmergencyTrigger::Mouse));
    }

    #[test]
    fn hotkey_detector_matches_default_chords_and_consumes_release() {
        let mut detector = HotkeyDetector::from_config(&HotkeyConfig::default());

        assert_eq!(
            detector.on_event(Event::Key {
                code: KeyCode::LEFT_META,
                state: KeyState::Press,
            }),
            HotkeyOutcome::Pass
        );
        assert_eq!(
            detector.on_event(Event::Key {
                code: KeyCode::LEFT_ALT,
                state: KeyState::Press,
            }),
            HotkeyOutcome::Pass
        );
        assert_eq!(
            detector.on_event(Event::Key {
                code: KeyCode::RIGHT,
                state: KeyState::Press,
            }),
            HotkeyOutcome::Consumed(Some(HotkeyAction::Switch(LayoutDirection::Right)))
        );
        assert_eq!(
            detector.on_event(Event::Key {
                code: KeyCode::RIGHT,
                state: KeyState::Release,
            }),
            HotkeyOutcome::Consumed(None)
        );
        assert_eq!(
            detector.on_event(Event::Key {
                code: KeyCode::HOME,
                state: KeyState::Press,
            }),
            HotkeyOutcome::Consumed(Some(HotkeyAction::Home))
        );
    }

    #[test]
    fn build_stage_chains_routes_source_and_target_rules() {
        let src = r#"
caps-esc: (
  when: (app: "*")
  do: (remap: (CapsLock, Esc))
)
win-mods: (
  when: (to: (pc: "winbox"))
  do: (swap: (LeftCtrl, LeftMeta))
)
other-mods: (
  when: (to: (pc: "mac"))
  do: (remap: (A, B))
)
"#;
        let rs = omniput_config::parse_rules(src).unwrap();
        let (mut source, mut target) = build_stage_chains("winbox", &[rs]);

        let mut cx = StageCx::new();
        source.on_event(
            Event::Key {
                code: KeyCode::CAPS_LOCK,
                state: KeyState::Press,
            },
            &mut cx,
        );
        assert_eq!(
            cx.as_slice(),
            &[Event::Key {
                code: KeyCode::ESC,
                state: KeyState::Press,
            }]
        );

        cx.clear();
        target.on_event(
            Event::Key {
                code: KeyCode::LEFT_CTRL,
                state: KeyState::Press,
            },
            &mut cx,
        );
        assert_eq!(
            cx.as_slice(),
            &[Event::Key {
                code: KeyCode::LEFT_META,
                state: KeyState::Press,
            }]
        );

        cx.clear();
        target.on_focus_change(FocusChange::Lost, &mut cx);
        assert_eq!(
            cx.as_slice(),
            &[Event::Key {
                code: KeyCode::LEFT_META,
                state: KeyState::Release,
            }]
        );
    }
}
