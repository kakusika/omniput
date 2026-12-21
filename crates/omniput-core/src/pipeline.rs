//! Hot-path input pipeline primitives: pre-stage [`EmergencyHomeGuard`],
//! allocation-free [`HotkeyDetector`], and `StageChain` construction from
//! `omniput-config` rule sets.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use omniput_backend::{GuardVerdict, RawGuard};
use omniput_config::{
    Action, Chord, Condition, ConfigError, EmergencyConfig, HoldTarget, HotkeyConfig, KeyName,
    LayoutDirection, MAX_EMERGENCY_COUNT, NamedRule, Rule, RuleSet, Target, UserConfig,
    validate_ruleset,
};
use omniput_proto::EvdevBitset;
use omniput_proto::ipc_wire::ipc;
use omniput_proto::{ButtonCode, Event, KeyCode, KeyState};
use omniput_remap_engine::{
    BASE_LAYER, ChordMapStage, FocusChange, HoldAction, KeyBinding, KeymapBuilder, LayerId,
    MAX_LAYERS, PointerFactorHandle, PointerSpeedStage, Stage, StageChain, StageCx, SwapStage,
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

/// Compiled runtime stage chains and metadata built from one or more [`RuleSet`]s.
pub struct BuiltStageChains {
    /// Global remap rules applied on the capture thread before forwarding to
    /// remote peers (excludes [`PointerSpeedStage`]).
    pub source_rules: StageChain,
    /// Per-target remap rules applied on the capture thread when controlling a
    /// specific remote peer PC (keyed by peer PC name, for `to(pc("X"))` rules
    /// where `X != local_name`).
    pub source_per_target: HashMap<String, StageChain>,
    /// Target remap rules applied on the emit thread when this PC receives
    /// remote input (for `to(pc(local_name))` rules).
    pub target_chain: StageChain,
    /// Local remap rules applied when this PC has local focus (global rules
    /// without `to(...)`, excluding [`PointerSpeedStage`]).
    pub local_chain: StageChain,
    /// Physical evdev keycodes referenced by `local_chain` (used by Phase 2
    /// selective local interception).
    pub local_remap_keys: EvdevBitset,
}

/// Builds all runtime stage chains ([`BuiltStageChains`]) from parsed [`RuleSet`]s.
///
/// - Rules with `to(pc(...))` conditions:
///   - When matching `local_name`, placed in `target_chain` (applied on this PC
///     when receiving remote input).
///   - When matching a specific remote PC `pc_name != local_name`, placed in
///     `source_per_target[pc_name]` (applied on the capture thread when this PC
///     controls `pc_name`).
/// - Rules without `to(...)` conditions whose remaining `app`/`device`
///   conditions match globally (`*` or absent) are placed in both `source_rules`
///   and `local_chain`, and all physical trigger/source keys across all layers
///   are recorded in `local_remap_keys`.
/// - Within each scope, `Remap`, `TapHold`, `LayerHold`, and `LayerToggle`
///   actions compile into a single [`omniput_remap_engine::KeymapStage`] with
///   deterministic sorted layer IDs (`1..MAX_LAYERS`), followed by any
///   [`SwapStage`] and [`ChordMapStage`] instances.
#[must_use]
pub fn build_all_stage_chains(local_name: &str, rulesets: &[RuleSet]) -> BuiltStageChains {
    type ScopedActions<'a> = Vec<(Option<&'a str>, &'a [Action])>;
    let mut global_entries: ScopedActions<'_> = Vec::new();
    let mut target_entries: ScopedActions<'_> = Vec::new();
    let mut per_target_entries: HashMap<String, ScopedActions<'_>> = HashMap::new();
    let mut local_remap_keys = EvdevBitset::new();

    for ruleset in rulesets {
        for named in &ruleset.rules {
            let layer_name = extract_layer_condition(&named.rule.when);
            if named.rule.when.iter().any(contains_to_condition) {
                if eval_when(&named.rule.when, Some(local_name)) {
                    target_entries.push((layer_name, &named.rule.r#do));
                }
                for target_pc in collect_positive_to_pcs(&named.rule.when) {
                    if target_pc != local_name && eval_when(&named.rule.when, Some(target_pc)) {
                        per_target_entries
                            .entry(target_pc.to_string())
                            .or_default()
                            .push((layer_name, &named.rule.r#do));
                    }
                }
            } else if eval_when(&named.rule.when, None) {
                global_entries.push((layer_name, &named.rule.r#do));
                collect_action_keys(&named.rule.r#do, &mut local_remap_keys);
            }
        }
    }

    let source_rules = compile_scope_chain(&global_entries);
    let local_chain = compile_scope_chain(&global_entries);
    let target_chain = compile_scope_chain(&target_entries);
    let source_per_target = per_target_entries
        .into_iter()
        .map(|(pc, entries)| (pc, compile_scope_chain(&entries)))
        .collect();

    BuiltStageChains {
        source_rules,
        source_per_target,
        target_chain,
        local_chain,
        local_remap_keys,
    }
}

/// Builds `(source_chain, target_chain)` from parsed [`RuleSet`]s.
///
/// - Rules with `to(pc(...))` conditions are evaluated against `local_name` and
///   placed in `target_chain` when they match this PC as target.
/// - Rules without `to(...)` conditions whose remaining `app`/`device`
///   conditions match globally (`*` or absent) are placed in `source_chain`.
#[must_use]
pub fn build_stage_chains(local_name: &str, rulesets: &[RuleSet]) -> (StageChain, StageChain) {
    let built = build_all_stage_chains(local_name, rulesets);
    (built.source_rules, built.target_chain)
}

/// Loads all parseable rule files referenced by `user_cfg` (or the default
/// sibling `rules.ctmt` when `rule_files` is empty) and builds [`BuiltStageChains`].
pub(crate) fn load_all_stage_chains_with_logger(
    local_name: &str,
    user_cfg: &UserConfig,
    config_path: Option<&Path>,
    logger: &crate::DaemonLogger,
) -> BuiltStageChains {
    let explicit_rules = !user_cfg.rule_files.is_empty();
    let paths = user_cfg.effective_rule_files(config_path);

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
            Err(err) if !explicit_rules && err.kind() == std::io::ErrorKind::NotFound => {
                // Default sibling `rules.ctmt` is optional until created.
            }
            Err(err) => {
                logger.log(&format!(
                    "omniput-core: could not read rule file `{}`: {err}",
                    path.display()
                ));
            }
        }
    }

    build_all_stage_chains(local_name, &rulesets)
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
    let built = load_all_stage_chains_with_logger(local_name, user_cfg, config_path, logger);
    let mut source_chain = StageChain::new();
    source_chain.push(Box::new(PointerSpeedStage::with_handle(pointer_factor)));
    source_chain.push(Box::new(built.source_rules));
    (source_chain, built.target_chain)
}

/// Allocation-free hot-path capture pipeline combining [`PointerSpeedStage`]
/// (always active) with hot-swappable global and per-target remap [`StageChain`]s.
///
/// Pausing or hot-swapping releases any held remapped keys via
/// [`Stage::on_focus_change`] before transitioning so no key ever sticks down.
pub struct SourcePipeline {
    pointer_speed: PointerSpeedStage,
    global_rules: StageChain,
    per_target: HashMap<String, StageChain>,
    paused: bool,
    scratch_a: StageCx,
    scratch_b: StageCx,
}

impl SourcePipeline {
    /// Creates a new capture pipeline with the given pointer factor handle and
    /// initial remap chains.
    #[must_use]
    pub fn new(
        pointer_factor: PointerFactorHandle,
        global_rules: StageChain,
        per_target: HashMap<String, StageChain>,
    ) -> Self {
        Self {
            pointer_speed: PointerSpeedStage::with_handle(pointer_factor),
            global_rules,
            per_target,
            paused: false,
            scratch_a: StageCx::new(),
            scratch_b: StageCx::new(),
        }
    }

    /// Returns whether remapping is currently paused.
    #[must_use]
    pub const fn is_paused(&self) -> bool {
        self.paused
    }

    /// Processes a single raw input event through `pointer_speed` and (when
    /// not paused) `global_rules` followed by the active target's per-target chain.
    pub fn on_event(&mut self, active_target: Option<&str>, ev: Event, out: &mut StageCx) {
        self.scratch_a.clear();
        self.pointer_speed.on_event(ev, &mut self.scratch_a);
        if self.paused {
            for &e in self.scratch_a.as_slice() {
                out.emit(e);
            }
            return;
        }
        self.scratch_b.clear();
        for &e in self.scratch_a.as_slice() {
            self.global_rules.on_event(e, &mut self.scratch_b);
        }
        if let Some(target_chain) = active_target.and_then(|name| self.per_target.get_mut(name)) {
            for &e in self.scratch_b.as_slice() {
                target_chain.on_event(e, out);
            }
        } else {
            for &e in self.scratch_b.as_slice() {
                out.emit(e);
            }
        }
    }

    /// Returns the earliest timer deadline across active remap stages.
    #[must_use]
    pub fn next_deadline(&self, active_target: Option<&str>) -> Option<Instant> {
        if self.paused {
            return None;
        }
        let global_dl = self.global_rules.next_deadline();
        let target_dl = active_target
            .and_then(|name| self.per_target.get(name))
            .and_then(Stage::next_deadline);
        match (global_dl, target_dl) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Fires timer callbacks for active remap stages at `now`.
    pub fn on_tick(&mut self, active_target: Option<&str>, now: Instant, out: &mut StageCx) {
        if self.paused {
            return;
        }
        self.scratch_a.clear();
        self.global_rules.on_tick(now, &mut self.scratch_a);
        if let Some(target_chain) = active_target.and_then(|name| self.per_target.get_mut(name)) {
            for &e in self.scratch_a.as_slice() {
                target_chain.on_event(e, out);
            }
            target_chain.on_tick(now, out);
        } else {
            for &e in self.scratch_a.as_slice() {
                out.emit(e);
            }
        }
    }

    /// Delivers a focus transition to `pointer_speed` and active remap stages.
    pub fn on_focus_change(
        &mut self,
        active_target: Option<&str>,
        change: FocusChange,
        out: &mut StageCx,
    ) {
        self.pointer_speed.on_focus_change(change, out);
        if self.paused {
            return;
        }
        self.flush_remap_focus_change(active_target, change, out);
    }

    /// Updates pause state, emitting held-key releases into `out` when
    /// transitioning from active to paused.
    pub fn set_paused(&mut self, active_target: Option<&str>, paused: bool, out: &mut StageCx) {
        if self.paused == paused {
            return;
        }
        if paused {
            self.flush_remap_focus_change(active_target, FocusChange::Lost, out);
            self.paused = true;
        } else {
            self.paused = false;
            if active_target.is_some() {
                self.flush_remap_focus_change(active_target, FocusChange::Gained, out);
            }
        }
    }

    /// Atomically swaps in newly built remap chains after releasing any held
    /// keys from the outgoing chains into `out`.
    pub fn swap_rules(
        &mut self,
        active_target: Option<&str>,
        new_global: StageChain,
        new_per_target: HashMap<String, StageChain>,
        out: &mut StageCx,
    ) {
        if !self.paused {
            self.flush_remap_focus_change(active_target, FocusChange::Lost, out);
        }
        self.global_rules = new_global;
        self.per_target = new_per_target;
        if !self.paused && active_target.is_some() {
            self.flush_remap_focus_change(active_target, FocusChange::Gained, out);
        }
    }

    fn flush_remap_focus_change(
        &mut self,
        active_target: Option<&str>,
        change: FocusChange,
        out: &mut StageCx,
    ) {
        self.scratch_a.clear();
        self.global_rules
            .on_focus_change(change, &mut self.scratch_a);
        if let Some(target_chain) = active_target.and_then(|name| self.per_target.get_mut(name)) {
            for &e in self.scratch_a.as_slice() {
                target_chain.on_event(e, out);
            }
            target_chain.on_focus_change(change, out);
        } else {
            for &e in self.scratch_a.as_slice() {
                out.emit(e);
            }
        }
    }
}

/// Converts a validated [`RuleSet`] into protobuf [`ipc::RemapRule`] entries.
#[must_use]
pub fn ruleset_to_proto(ruleset: &RuleSet) -> Vec<ipc::RemapRule> {
    ruleset
        .rules
        .iter()
        .map(|entry| ipc::RemapRule {
            name: entry.name.clone(),
            when: entry.rule.when.iter().map(condition_to_proto).collect(),
            actions: entry.rule.r#do.iter().map(action_to_proto).collect(),
        })
        .collect()
}

fn condition_to_proto(cond: &Condition) -> ipc::RemapCondition {
    let kind = match cond {
        Condition::App(pattern) => ipc::remap_condition::Kind::App(pattern.clone()),
        Condition::Device(pattern) => ipc::remap_condition::Kind::Device(pattern.clone()),
        Condition::To(Target::Pc(name)) => ipc::remap_condition::Kind::ToPc(name.clone()),
        Condition::Layer(name) => ipc::remap_condition::Kind::Layer(name.clone()),
        Condition::Not(inner) => {
            ipc::remap_condition::Kind::NotCond(Box::new(condition_to_proto(inner)))
        }
    };
    ipc::RemapCondition { kind: Some(kind) }
}

fn key_name_str(key: KeyName) -> String {
    key.code()
        .name()
        .map(str::to_string)
        .unwrap_or_else(|| format!("Key({})", key.code().raw()))
}

fn action_to_proto(action: &Action) -> ipc::RemapAction {
    let kind = match action {
        Action::Remap(from, to) => ipc::remap_action::Kind::Remap(ipc::RemapActionRemap {
            from_key: key_name_str(*from),
            to_key: key_name_str(*to),
        }),
        Action::Swap(a, b) => ipc::remap_action::Kind::Swap(ipc::RemapActionSwap {
            key_a: key_name_str(*a),
            key_b: key_name_str(*b),
        }),
        Action::Map(chord, to) => ipc::remap_action::Kind::Map(ipc::RemapActionMap {
            chord: chord.0.iter().copied().map(key_name_str).collect(),
            to_key: key_name_str(*to),
        }),
        Action::TapHold {
            from,
            tap,
            hold,
            ms,
        } => {
            let hold_field = match hold {
                HoldTarget::Key(k) => ipc::remap_action_tap_hold::Hold::HoldKey(key_name_str(*k)),
                HoldTarget::Layer(l) => ipc::remap_action_tap_hold::Hold::HoldLayer(l.clone()),
            };
            ipc::remap_action::Kind::TapHold(ipc::RemapActionTapHold {
                from_key: key_name_str(*from),
                tap_key: key_name_str(*tap),
                hold: Some(hold_field),
                ms: ms.unwrap_or(0),
                has_ms: ms.is_some(),
            })
        }
        Action::LayerHold { from, layer } => {
            ipc::remap_action::Kind::LayerHold(ipc::RemapActionLayerHold {
                from_key: key_name_str(*from),
                layer: layer.clone(),
            })
        }
        Action::LayerToggle { from, layer } => {
            ipc::remap_action::Kind::LayerToggle(ipc::RemapActionLayerToggle {
                from_key: key_name_str(*from),
                layer: layer.clone(),
            })
        }
    };
    ipc::RemapAction { kind: Some(kind) }
}

/// Parses and validates protobuf [`ipc::RemapRule`] entries into a [`RuleSet`].
pub fn proto_to_ruleset(rules: &[ipc::RemapRule]) -> Result<RuleSet, ConfigError> {
    let mut out = Vec::with_capacity(rules.len());
    for rule in rules {
        let mut when = Vec::with_capacity(rule.when.len());
        for cond in &rule.when {
            when.push(proto_to_condition(&rule.name, cond)?);
        }
        let mut actions = Vec::with_capacity(rule.actions.len());
        for action in &rule.actions {
            actions.push(proto_to_action(&rule.name, action)?);
        }
        out.push(NamedRule {
            name: rule.name.clone(),
            rule: Rule {
                when,
                r#do: actions,
            },
        });
    }
    let ruleset = RuleSet { rules: out };
    validate_ruleset(None, &ruleset)?;
    Ok(ruleset)
}

fn parse_key_name(rule: &str, name: &str) -> Result<KeyName, ConfigError> {
    KeyCode::from_name(name)
        .map(KeyName)
        .ok_or_else(|| ConfigError::Validation {
            file: None,
            rule: rule.to_string(),
            message: format!("unknown key name `{name}`"),
        })
}

fn proto_to_condition(rule: &str, cond: &ipc::RemapCondition) -> Result<Condition, ConfigError> {
    match &cond.kind {
        Some(ipc::remap_condition::Kind::App(p)) => Ok(Condition::App(p.clone())),
        Some(ipc::remap_condition::Kind::Device(p)) => Ok(Condition::Device(p.clone())),
        Some(ipc::remap_condition::Kind::ToPc(pc)) => Ok(Condition::To(Target::Pc(pc.clone()))),
        Some(ipc::remap_condition::Kind::Layer(name)) => Ok(Condition::Layer(name.clone())),
        Some(ipc::remap_condition::Kind::NotCond(inner)) => {
            Ok(Condition::Not(Box::new(proto_to_condition(rule, inner)?)))
        }
        None => Err(ConfigError::Validation {
            file: None,
            rule: rule.to_string(),
            message: "condition must specify a variant".to_string(),
        }),
    }
}

fn proto_to_action(rule: &str, action: &ipc::RemapAction) -> Result<Action, ConfigError> {
    match &action.kind {
        Some(ipc::remap_action::Kind::Remap(r)) => Ok(Action::Remap(
            parse_key_name(rule, &r.from_key)?,
            parse_key_name(rule, &r.to_key)?,
        )),
        Some(ipc::remap_action::Kind::Swap(s)) => Ok(Action::Swap(
            parse_key_name(rule, &s.key_a)?,
            parse_key_name(rule, &s.key_b)?,
        )),
        Some(ipc::remap_action::Kind::Map(m)) => {
            let mut chord = Vec::with_capacity(m.chord.len());
            for k in &m.chord {
                chord.push(parse_key_name(rule, k)?);
            }
            Ok(Action::Map(Chord(chord), parse_key_name(rule, &m.to_key)?))
        }
        Some(ipc::remap_action::Kind::TapHold(th)) => {
            let from = parse_key_name(rule, &th.from_key)?;
            let tap = parse_key_name(rule, &th.tap_key)?;
            let hold = match &th.hold {
                Some(ipc::remap_action_tap_hold::Hold::HoldKey(k)) => {
                    HoldTarget::Key(parse_key_name(rule, k)?)
                }
                Some(ipc::remap_action_tap_hold::Hold::HoldLayer(l)) => {
                    HoldTarget::Layer(l.clone())
                }
                None => {
                    return Err(ConfigError::Validation {
                        file: None,
                        rule: rule.to_string(),
                        message: "`tap_hold` must specify a hold key or layer".to_string(),
                    });
                }
            };
            let ms = th.has_ms.then_some(th.ms);
            Ok(Action::TapHold {
                from,
                tap,
                hold,
                ms,
            })
        }
        Some(ipc::remap_action::Kind::LayerHold(lh)) => Ok(Action::LayerHold {
            from: parse_key_name(rule, &lh.from_key)?,
            layer: lh.layer.clone(),
        }),
        Some(ipc::remap_action::Kind::LayerToggle(lt)) => Ok(Action::LayerToggle {
            from: parse_key_name(rule, &lt.from_key)?,
            layer: lt.layer.clone(),
        }),
        None => Err(ConfigError::Validation {
            file: None,
            rule: rule.to_string(),
            message: "action must specify a variant".to_string(),
        }),
    }
}

fn collect_positive_to_pcs(when: &[Condition]) -> Vec<&str> {
    let mut out = Vec::new();
    for cond in when {
        if let Condition::To(Target::Pc(name)) = cond {
            out.push(name.as_str());
        }
    }
    out
}

fn extract_layer_condition(when: &[Condition]) -> Option<&str> {
    when.iter().find_map(|cond| match cond {
        Condition::Layer(name) => Some(name.as_str()),
        _ => None,
    })
}

fn collect_action_keys(actions: &[Action], keys: &mut EvdevBitset) {
    for action in actions {
        match action {
            Action::Remap(from, _) => {
                keys.insert(from.code().raw());
            }
            Action::Swap(a, b) => {
                keys.insert(a.code().raw());
                keys.insert(b.code().raw());
            }
            Action::Map(chord, _) => {
                for k in &chord.0 {
                    keys.insert(k.code().raw());
                }
            }
            Action::TapHold { from, .. }
            | Action::LayerHold { from, .. }
            | Action::LayerToggle { from, .. } => {
                keys.insert(from.code().raw());
            }
        }
    }
}

fn contains_to_condition(cond: &Condition) -> bool {
    match cond {
        Condition::To(_) => true,
        Condition::Not(inner) => contains_to_condition(inner),
        Condition::App(_) | Condition::Device(_) | Condition::Layer(_) => false,
    }
}

fn eval_when(when: &[Condition], local_target_name: Option<&str>) -> bool {
    when.iter().all(|c| eval_condition(c, local_target_name))
}

fn eval_condition(cond: &Condition, local_target_name: Option<&str>) -> bool {
    match cond {
        Condition::To(Target::Pc(name)) => local_target_name == Some(name.as_str()),
        Condition::App(pattern) | Condition::Device(pattern) => pattern == "*",
        Condition::Layer(_) => true,
        Condition::Not(inner) => !eval_condition(inner, local_target_name),
    }
}

fn compile_scope_chain(entries: &[(Option<&str>, &[Action])]) -> StageChain {
    let mut layer_names: BTreeSet<&str> = BTreeSet::new();
    for (layer_opt, actions) in entries {
        if let Some(name) = layer_opt {
            layer_names.insert(name);
        }
        for action in *actions {
            match action {
                Action::TapHold {
                    hold: HoldTarget::Layer(name),
                    ..
                }
                | Action::LayerHold { layer: name, .. }
                | Action::LayerToggle { layer: name, .. } => {
                    layer_names.insert(name.as_str());
                }
                _ => {}
            }
        }
    }

    let mut layer_ids: HashMap<&str, LayerId> = HashMap::with_capacity(layer_names.len());
    for (idx, name) in layer_names.into_iter().enumerate() {
        let id = idx + 1;
        if id < MAX_LAYERS {
            layer_ids.insert(name, id as LayerId);
        }
    }

    let mut keymap = KeymapBuilder::new();
    let mut has_keymap_bindings = false;
    let mut post_stages: Vec<Box<dyn Stage>> = Vec::new();

    for (layer_opt, actions) in entries {
        let layer_id = match layer_opt {
            None => Some(BASE_LAYER),
            Some(name) => layer_ids.get(name).copied(),
        };

        for action in *actions {
            match action {
                Action::Remap(from, to) => {
                    if let Some(lid) = layer_id {
                        keymap.bind(lid, from.code(), KeyBinding::Remap(to.code()));
                        has_keymap_bindings = true;
                    }
                }
                Action::TapHold {
                    from,
                    tap,
                    hold,
                    ms,
                } => {
                    if let Some(lid) = layer_id {
                        let hold_action = match hold {
                            HoldTarget::Key(k) => Some(HoldAction::Key(k.code())),
                            HoldTarget::Layer(l) => layer_ids
                                .get(l.as_str())
                                .copied()
                                .map(HoldAction::MomentaryLayer),
                        };
                        if let Some(hold_action) = hold_action {
                            keymap.bind(
                                lid,
                                from.code(),
                                KeyBinding::TapHold {
                                    tap: tap.code(),
                                    hold: hold_action,
                                    timeout_ms: ms.unwrap_or(0),
                                },
                            );
                            has_keymap_bindings = true;
                        }
                    }
                }
                Action::LayerHold { from, layer } => {
                    if let (Some(lid), Some(&target_lid)) =
                        (layer_id, layer_ids.get(layer.as_str()))
                    {
                        keymap.bind(lid, from.code(), KeyBinding::MomentaryLayer(target_lid));
                        has_keymap_bindings = true;
                    }
                }
                Action::LayerToggle { from, layer } => {
                    if let (Some(lid), Some(&target_lid)) =
                        (layer_id, layer_ids.get(layer.as_str()))
                    {
                        keymap.bind(lid, from.code(), KeyBinding::ToggleLayer(target_lid));
                        has_keymap_bindings = true;
                    }
                }
                Action::Swap(a, b) => {
                    post_stages.push(Box::new(SwapStage::new(a.code(), b.code())));
                }
                Action::Map(chord, to) => {
                    let codes: Vec<KeyCode> = chord.0.iter().map(|k| k.code()).collect();
                    if let Some(stage) = ChordMapStage::from_chord(&codes, to.code()) {
                        post_stages.push(Box::new(stage));
                    }
                }
            }
        }
    }

    let mut chain = StageChain::new();
    if has_keymap_bindings {
        chain.push(Box::new(keymap.build()));
    }
    for stage in post_stages {
        chain.push(stage);
    }
    chain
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

    #[test]
    fn build_all_stage_chains_populates_local_per_target_and_key_bitset() {
        let src = r#"
local-caps: (
  when: ()
  do: (remap: (CapsLock, Esc))
)
win-mods: (
  when: (to: (pc: "winbox"))
  do: (swap: (LeftCtrl, LeftMeta))
)
self-mods: (
  when: (to: (pc: "laptop"))
  do: (remap: (A, B))
)
"#;
        let rs = omniput_config::parse_rules(src).unwrap();
        let mut built = build_all_stage_chains("laptop", &[rs]);

        // Local chain has CapsLock -> Esc and bitset records CAPS_LOCK.
        assert!(built.local_remap_keys.contains(KeyCode::CAPS_LOCK.raw()));
        assert!(!built.local_remap_keys.contains(KeyCode::LEFT_CTRL.raw()));

        let mut cx = StageCx::new();
        built.local_chain.on_event(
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

        // Per-target source chain for "winbox" swaps LeftCtrl <-> LeftMeta.
        assert!(built.source_per_target.contains_key("winbox"));
        assert!(!built.source_per_target.contains_key("laptop"));

        // Target chain on "laptop" has A -> B.
        cx.clear();
        built.target_chain.on_event(
            Event::Key {
                code: KeyCode::A,
                state: KeyState::Press,
            },
            &mut cx,
        );
        assert_eq!(
            cx.as_slice(),
            &[Event::Key {
                code: KeyCode::B,
                state: KeyState::Press,
            }]
        );
    }

    #[test]
    fn source_pipeline_hot_swap_and_pause_release_held_keys_while_preserving_pointer_speed() {
        let initial_rs = omniput_config::parse_rules(
            r#"
local-caps: (
  when: ()
  do: (remap: (CapsLock, Esc))
)
win-mods: (
  when: (to: (pc: "winbox"))
  do: (swap: (LeftCtrl, LeftMeta))
)
"#,
        )
        .unwrap();
        let initial = build_all_stage_chains("laptop", &[initial_rs]);
        let factor = PointerFactorHandle::new(2.0);
        let mut pipe = SourcePipeline::new(factor, initial.source_rules, initial.source_per_target);

        let mut cx = StageCx::new();
        // Press CapsLock (global -> Esc) and LeftCtrl (per-target winbox -> LeftMeta).
        pipe.on_event(
            Some("winbox"),
            Event::Key {
                code: KeyCode::CAPS_LOCK,
                state: KeyState::Press,
            },
            &mut cx,
        );
        pipe.on_event(
            Some("winbox"),
            Event::Key {
                code: KeyCode::LEFT_CTRL,
                state: KeyState::Press,
            },
            &mut cx,
        );
        assert_eq!(
            cx.as_slice(),
            &[
                Event::Key {
                    code: KeyCode::ESC,
                    state: KeyState::Press,
                },
                Event::Key {
                    code: KeyCode::LEFT_META,
                    state: KeyState::Press,
                },
            ]
        );

        // Hot-swap to new rules (A -> B): must release held Esc and LeftMeta first!
        let next_rs = omniput_config::parse_rules(
            r#"
ab: (
  when: ()
  do: (remap: (A, B))
)
"#,
        )
        .unwrap();
        let next = build_all_stage_chains("laptop", &[next_rs]);
        cx.clear();
        pipe.swap_rules(
            Some("winbox"),
            next.source_rules,
            next.source_per_target,
            &mut cx,
        );
        assert_eq!(
            cx.as_slice(),
            &[
                Event::Key {
                    code: KeyCode::ESC,
                    state: KeyState::Release,
                },
                Event::Key {
                    code: KeyCode::LEFT_META,
                    state: KeyState::Release,
                },
            ]
        );

        // New rule A -> B is active immediately.
        cx.clear();
        pipe.on_event(
            Some("winbox"),
            Event::Key {
                code: KeyCode::A,
                state: KeyState::Press,
            },
            &mut cx,
        );
        assert_eq!(
            cx.as_slice(),
            &[Event::Key {
                code: KeyCode::B,
                state: KeyState::Press,
            }]
        );

        // Pausing releases held B and lets subsequent A pass through unchanged,
        // while PointerSpeedStage (2.0x) continues scaling pointer motion.
        cx.clear();
        pipe.set_paused(Some("winbox"), true, &mut cx);
        assert_eq!(
            cx.as_slice(),
            &[Event::Key {
                code: KeyCode::B,
                state: KeyState::Release,
            }]
        );

        cx.clear();
        pipe.on_event(
            Some("winbox"),
            Event::Key {
                code: KeyCode::A,
                state: KeyState::Press,
            },
            &mut cx,
        );
        pipe.on_event(
            Some("winbox"),
            Event::PointerMotion { dx: 3, dy: -2 },
            &mut cx,
        );
        assert_eq!(
            cx.as_slice(),
            &[
                Event::Key {
                    code: KeyCode::A,
                    state: KeyState::Press,
                },
                Event::PointerMotion { dx: 6, dy: -4 },
            ]
        );

        // Resuming re-enables A -> B.
        cx.clear();
        pipe.set_paused(Some("winbox"), false, &mut cx);
        pipe.on_event(
            Some("winbox"),
            Event::Key {
                code: KeyCode::A,
                state: KeyState::Press,
            },
            &mut cx,
        );
        assert_eq!(
            cx.as_slice(),
            &[Event::Key {
                code: KeyCode::B,
                state: KeyState::Press,
            }]
        );
    }

    #[test]
    fn ruleset_proto_conversion_round_trips_and_rejects_invalid_keys() {
        let rs = omniput_config::parse_rules(
            r#"
local-caps: (
  when: ()
  do: (
    (remap: (CapsLock, Esc))
    (tap_hold: (from: Space, tap: Space, hold: (layer: "nav"), ms: 150))
    (layer_hold: (from: RightAlt, layer: "nav"))
    (layer_toggle: (from: ScrollLock, layer: "num"))
  )
)
nav-arrows: (
  when: (layer: "nav")
  do: (remap: (H, Left))
)
win-mods: (
  when: (to: (pc: "winbox"))
  do: (swap: (LeftCtrl, LeftMeta))
)
"#,
        )
        .unwrap();
        let proto = ruleset_to_proto(&rs);
        let round_tripped = proto_to_ruleset(&proto).unwrap();
        assert_eq!(round_tripped, rs);

        let bad = vec![ipc::RemapRule {
            name: "bad".into(),
            when: Vec::new(),
            actions: vec![ipc::RemapAction {
                kind: Some(ipc::remap_action::Kind::Remap(ipc::RemapActionRemap {
                    from_key: "NotARealKey".into(),
                    to_key: "Esc".into(),
                })),
            }],
        }];
        assert!(proto_to_ruleset(&bad).is_err());
    }

    #[test]
    fn build_all_stage_chains_compiles_keymap_layers_tap_hold_and_records_inner_keys() {
        let rs = omniput_config::parse_rules(
            r#"
base-keys: (
  when: ()
  do: (
    (tap_hold: (from: Space, tap: Space, hold: (layer: "nav"), ms: 100))
    (layer_hold: (from: RightAlt, layer: "nav"))
    (layer_toggle: (from: ScrollLock, layer: "num"))
  )
)
nav-layer: (
  when: (layer: "nav")
  do: (
    (remap: (H, Left))
    (remap: (J, Down))
  )
)
num-layer: (
  when: (layer: "num")
  do: (remap: (U, Key4))
)
win-nav-trigger: (
  when: (to: (pc: "winbox"))
  do: (tap_hold: (from: CapsLock, tap: Esc, hold: (layer: "nav"), ms: 80))
)
win-nav-keys: (
  when: ((to: (pc: "winbox")), (layer: "nav"))
  do: (remap: (K, Up))
)
"#,
        )
        .unwrap();

        let mut built = build_all_stage_chains("laptop", &[rs]);

        // local_remap_keys must include both layer trigger keys and inner-layer keys,
        // and exclude destination-specific keys for "winbox".
        for key in [
            KeyCode::SPACE,
            KeyCode::RIGHT_ALT,
            KeyCode::SCROLL_LOCK,
            KeyCode::H,
            KeyCode::J,
            KeyCode::U,
        ] {
            assert!(
                built.local_remap_keys.contains(key.raw()),
                "expected local_remap_keys to contain {key:?}"
            );
        }
        assert!(!built.local_remap_keys.contains(KeyCode::CAPS_LOCK.raw()));
        assert!(!built.local_remap_keys.contains(KeyCode::K.raw()));

        // Verify LayerHold (RightAlt -> MO(nav)) activates H -> Left in local_chain.
        let mut cx = StageCx::new();
        built.local_chain.on_event(
            Event::Key {
                code: KeyCode::RIGHT_ALT,
                state: KeyState::Press,
            },
            &mut cx,
        );
        assert!(cx.is_empty());

        built.local_chain.on_event(
            Event::Key {
                code: KeyCode::H,
                state: KeyState::Press,
            },
            &mut cx,
        );
        assert_eq!(
            cx.as_slice(),
            &[Event::Key {
                code: KeyCode::LEFT,
                state: KeyState::Press,
            }]
        );

        cx.clear();
        built.local_chain.on_event(
            Event::Key {
                code: KeyCode::RIGHT_ALT,
                state: KeyState::Release,
            },
            &mut cx,
        );
        built.local_chain.on_event(
            Event::Key {
                code: KeyCode::H,
                state: KeyState::Release,
            },
            &mut cx,
        );
        assert_eq!(
            cx.as_slice(),
            &[Event::Key {
                code: KeyCode::LEFT,
                state: KeyState::Release,
            }]
        );

        // Verify LayerToggle (ScrollLock -> TG(num)) toggles U -> Key4 on and off.
        cx.clear();
        built.local_chain.on_event(
            Event::Key {
                code: KeyCode::SCROLL_LOCK,
                state: KeyState::Press,
            },
            &mut cx,
        );
        built.local_chain.on_event(
            Event::Key {
                code: KeyCode::SCROLL_LOCK,
                state: KeyState::Release,
            },
            &mut cx,
        );
        built.local_chain.on_event(
            Event::Key {
                code: KeyCode::U,
                state: KeyState::Press,
            },
            &mut cx,
        );
        assert_eq!(
            cx.as_slice(),
            &[Event::Key {
                code: KeyCode::KEY_4,
                state: KeyState::Press,
            }]
        );

        // Verify TapHold timeout via next_deadline() + on_tick() on per-target winbox chain.
        let win_chain = built
            .source_per_target
            .get_mut("winbox")
            .expect("winbox per-target chain");
        cx.clear();
        win_chain.on_event(
            Event::Key {
                code: KeyCode::CAPS_LOCK,
                state: KeyState::Press,
            },
            &mut cx,
        );
        assert!(cx.is_empty());
        let deadline = win_chain
            .next_deadline()
            .expect("tap_hold must schedule a deadline");
        win_chain.on_tick(deadline, &mut cx);
        assert!(cx.is_empty(), "holding nav layer emits no key");

        win_chain.on_event(
            Event::Key {
                code: KeyCode::K,
                state: KeyState::Press,
            },
            &mut cx,
        );
        assert_eq!(
            cx.as_slice(),
            &[Event::Key {
                code: KeyCode::UP,
                state: KeyState::Press,
            }]
        );
    }
}
