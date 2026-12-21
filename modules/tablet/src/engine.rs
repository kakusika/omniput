//! OS-independent tablet button & ring translation state machine.

use std::collections::BTreeMap;

use omniput_proto::KeyCode;

use crate::config::{
    OverlayTriggerMode, PointerMode, ResolvedTabletConfig, TabletAction, glob_matches,
};

/// High-level output action emitted by [`TabletEngine`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabletOutputEvent {
    KeyChordDown(Vec<KeyCode>),
    KeyChordUp(Vec<KeyCode>),
    KeyChordTap(Vec<KeyCode>),
    OverlayPress(String),
    OverlayRelease(String),
    OverlayToggle(String),
    PointerModeChanged(usize, PointerMode),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ActiveButtonKind {
    Keys(Vec<KeyCode>),
    OverlayHybrid(String),
}

/// Accumulates touch-ring / dial deltas into discrete CW/CCW steps.
#[derive(Debug, Clone, Default)]
pub struct RingAccumulator {
    last_raw: Option<i32>,
    accum: i32,
}

impl RingAccumulator {
    pub fn reset(&mut self) {
        self.last_raw = None;
        self.accum = 0;
    }

    /// Feeds a raw wheel value (`0..=max_value`, where `max_value > 0` enables
    /// wrap-around shortest-delta calculation). Returns `(cw_steps, ccw_steps)`.
    pub fn on_sample(&mut self, raw: i32, step: i32, max_value: i32) -> (usize, usize) {
        let step = step.max(1);
        let Some(prev) = self.last_raw else {
            self.last_raw = Some(raw);
            return (0, 0);
        };
        self.last_raw = Some(raw);

        let mut delta = raw - prev;
        if max_value > 0 {
            let span = max_value + 1;
            let half = span / 2;
            if delta > half {
                delta -= span;
            } else if delta < -half {
                delta += span;
            }
        }
        self.accum += delta;

        let mut cw = 0usize;
        let mut ccw = 0usize;
        while self.accum >= step {
            self.accum -= step;
            cw += 1;
        }
        while self.accum <= -step {
            self.accum += step;
            ccw += 1;
        }
        (cw, ccw)
    }
}

/// Pure translation state machine for connected tablet devices.
#[derive(Debug, Default)]
pub struct TabletEngine {
    config: ResolvedTabletConfig,
    active_buttons: BTreeMap<(usize, bool, u16), ActiveButtonKind>,
    rings: BTreeMap<usize, RingAccumulator>,
    pointer_modes: BTreeMap<usize, PointerMode>,
}

impl TabletEngine {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new(config: ResolvedTabletConfig) -> Self {
        let pointer_modes = config
            .devices
            .iter()
            .enumerate()
            .map(|(i, r)| (i, r.pointer_mode))
            .collect();
        Self {
            config,
            active_buttons: BTreeMap::new(),
            rings: BTreeMap::new(),
            pointer_modes,
        }
    }

    /// Replaces the active configuration, releasing any currently held outputs first.
    pub fn update_config(&mut self, config: ResolvedTabletConfig) -> Vec<TabletOutputEvent> {
        let released = self.release_all();
        self.pointer_modes = config
            .devices
            .iter()
            .enumerate()
            .map(|(i, r)| (i, r.pointer_mode))
            .collect();
        self.config = config;
        self.rings.clear();
        released
    }

    /// Returns the active [`PointerMode`] for `rule_idx`.
    pub fn pointer_mode(&self, rule_idx: usize) -> PointerMode {
        self.pointer_modes
            .get(&rule_idx)
            .copied()
            .or_else(|| self.config.devices.get(rule_idx).map(|r| r.pointer_mode))
            .unwrap_or_default()
    }

    /// Returns the index of the first matching device rule for `device_name`, if enabled.
    pub fn match_device(&self, device_name: &str) -> Option<usize> {
        if !self.config.enabled {
            return None;
        }
        self.config
            .devices
            .iter()
            .position(|rule| glob_matches(&rule.match_pattern, device_name))
    }

    /// Returns whether `code` on a stylus (`is_stylus = true`) or pad (`false`)
    /// is intercepted by the rule at `rule_idx`.
    pub fn handles_button(&self, rule_idx: usize, is_stylus: bool, code: u16) -> bool {
        if !self.config.enabled {
            return false;
        }
        let Some(rule) = self.config.devices.get(rule_idx) else {
            return false;
        };
        if is_stylus {
            rule.stylus_buttons.contains_key(&code)
        } else {
            rule.pad_buttons.contains_key(&code)
        }
    }

    /// Processes a button press/release on a matched device.
    pub fn on_button(
        &mut self,
        rule_idx: usize,
        is_stylus: bool,
        code: u16,
        pressed: bool,
    ) -> Vec<TabletOutputEvent> {
        if !self.config.enabled {
            return Vec::new();
        }
        let key = (rule_idx, is_stylus, code);
        if !pressed {
            return match self.active_buttons.remove(&key) {
                Some(ActiveButtonKind::Keys(keys)) => vec![TabletOutputEvent::KeyChordUp(keys)],
                Some(ActiveButtonKind::OverlayHybrid(id)) => {
                    vec![TabletOutputEvent::OverlayRelease(id)]
                }
                None => Vec::new(),
            };
        }

        let Some(rule) = self.config.devices.get(rule_idx) else {
            return Vec::new();
        };
        let action = if is_stylus {
            rule.stylus_buttons.get(&code)
        } else {
            rule.pad_buttons.get(&code)
        };
        let Some(action) = action.cloned() else {
            return Vec::new();
        };

        if self.active_buttons.contains_key(&key) {
            return Vec::new();
        }

        match action {
            TabletAction::Keys(keys) => {
                self.active_buttons
                    .insert(key, ActiveButtonKind::Keys(keys.clone()));
                vec![TabletOutputEvent::KeyChordDown(keys)]
            }
            TabletAction::Overlay {
                id,
                mode: OverlayTriggerMode::Hybrid,
            } => {
                self.active_buttons
                    .insert(key, ActiveButtonKind::OverlayHybrid(id.clone()));
                vec![TabletOutputEvent::OverlayPress(id)]
            }
            TabletAction::Overlay {
                id,
                mode: OverlayTriggerMode::Toggle,
            } => vec![TabletOutputEvent::OverlayToggle(id)],
            TabletAction::TogglePointerMode => {
                let next = match self.pointer_mode(rule_idx) {
                    PointerMode::Tablet => PointerMode::Mouse,
                    PointerMode::Mouse => PointerMode::Tablet,
                };
                self.pointer_modes.insert(rule_idx, next);
                vec![TabletOutputEvent::PointerModeChanged(rule_idx, next)]
            }
        }
    }

    /// Processes a ring/wheel sample on a matched device (`active = false` resets).
    pub fn on_wheel(
        &mut self,
        rule_idx: usize,
        raw: i32,
        active: bool,
        max_value: i32,
    ) -> Vec<TabletOutputEvent> {
        if !self.config.enabled {
            return Vec::new();
        }
        let Some(ring_cfg) = self
            .config
            .devices
            .get(rule_idx)
            .and_then(|r| r.ring.as_ref())
        else {
            return Vec::new();
        };

        let acc = self.rings.entry(rule_idx).or_default();
        if !active {
            acc.reset();
            return Vec::new();
        }

        let (cw, ccw) = acc.on_sample(raw, ring_cfg.step, max_value);
        let mut out = Vec::with_capacity(cw + ccw);
        for _ in 0..cw {
            if let Some(action) = &ring_cfg.cw {
                emit_ring_action(action, &mut out);
            }
        }
        for _ in 0..ccw {
            if let Some(action) = &ring_cfg.ccw {
                emit_ring_action(action, &mut out);
            }
        }
        out
    }

    /// Toggles [`PointerMode`] for every configured device rule.
    pub fn toggle_all_pointer_modes(&mut self) -> Vec<TabletOutputEvent> {
        if !self.config.enabled {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(self.config.devices.len());
        for idx in 0..self.config.devices.len() {
            let next = match self.pointer_mode(idx) {
                PointerMode::Tablet => PointerMode::Mouse,
                PointerMode::Mouse => PointerMode::Tablet,
            };
            self.pointer_modes.insert(idx, next);
            out.push(TabletOutputEvent::PointerModeChanged(idx, next));
        }
        out
    }

    /// Releases all currently held keys and hybrid overlays.
    pub fn release_all(&mut self) -> Vec<TabletOutputEvent> {
        let held = std::mem::take(&mut self.active_buttons);
        let mut out = Vec::with_capacity(held.len());
        for (_, kind) in held {
            match kind {
                ActiveButtonKind::Keys(keys) => out.push(TabletOutputEvent::KeyChordUp(keys)),
                ActiveButtonKind::OverlayHybrid(id) => {
                    out.push(TabletOutputEvent::OverlayRelease(id));
                }
            }
        }
        out
    }
}

fn emit_ring_action(action: &TabletAction, out: &mut Vec<TabletOutputEvent>) {
    match action {
        TabletAction::Keys(keys) => out.push(TabletOutputEvent::KeyChordTap(keys.clone())),
        TabletAction::Overlay { id, .. } => out.push(TabletOutputEvent::OverlayToggle(id.clone())),
        TabletAction::TogglePointerMode => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ResolvedDeviceRules, ResolvedRing};

    fn sample_config() -> ResolvedTabletConfig {
        ResolvedTabletConfig {
            enabled: true,
            devices: vec![ResolvedDeviceRules {
                match_pattern: "Wacom*".into(),
                pointer_mode: PointerMode::Tablet,
                stylus_buttons: BTreeMap::from([(
                    0x14b,
                    TabletAction::Overlay {
                        id: "main".into(),
                        mode: OverlayTriggerMode::Hybrid,
                    },
                )]),
                pad_buttons: BTreeMap::from([
                    (
                        0x100,
                        TabletAction::Keys(vec![KeyCode::LEFT_CTRL, KeyCode::Z]),
                    ),
                    (0x101, TabletAction::TogglePointerMode),
                ]),
                ring: Some(ResolvedRing {
                    cw: Some(TabletAction::Keys(vec![KeyCode::RIGHT_BRACE])),
                    ccw: Some(TabletAction::Keys(vec![KeyCode::LEFT_BRACE])),
                    step: 10,
                }),
            }],
        }
    }

    #[test]
    fn hybrid_stylus_button_and_pad_keys_lifecycle() {
        let mut engine = TabletEngine::new(sample_config());
        let idx = engine.match_device("Wacom Intuos Pro M Pen").unwrap();
        assert!(engine.handles_button(idx, true, 0x14b));
        assert!(!engine.handles_button(idx, true, 0x14c));

        assert_eq!(
            engine.on_button(idx, true, 0x14b, true),
            vec![TabletOutputEvent::OverlayPress("main".into())]
        );
        assert_eq!(
            engine.on_button(idx, true, 0x14b, false),
            vec![TabletOutputEvent::OverlayRelease("main".into())]
        );

        assert_eq!(
            engine.on_button(idx, false, 0x100, true),
            vec![TabletOutputEvent::KeyChordDown(vec![
                KeyCode::LEFT_CTRL,
                KeyCode::Z
            ])]
        );
        assert_eq!(
            engine.release_all(),
            vec![TabletOutputEvent::KeyChordUp(vec![
                KeyCode::LEFT_CTRL,
                KeyCode::Z
            ])]
        );
    }

    #[test]
    fn ring_accumulator_handles_steps_and_wraparound() {
        let mut engine = TabletEngine::new(sample_config());
        assert!(engine.on_wheel(0, 65, true, 71).is_empty());
        // 65 -> 5 on 0..71 is +12 (wraps past 71), step 10 => 1 CW step.
        assert_eq!(
            engine.on_wheel(0, 5, true, 71),
            vec![TabletOutputEvent::KeyChordTap(vec![KeyCode::RIGHT_BRACE])]
        );
        // Reset on lift, then move -12 => 1 CCW step.
        assert!(engine.on_wheel(0, 0, false, 71).is_empty());
        assert!(engine.on_wheel(0, 20, true, 71).is_empty());
        assert_eq!(
            engine.on_wheel(0, 8, true, 71),
            vec![TabletOutputEvent::KeyChordTap(vec![KeyCode::LEFT_BRACE])]
        );
    }

    #[test]
    fn toggle_pointer_mode_flips_state() {
        let mut engine = TabletEngine::new(sample_config());
        assert_eq!(engine.pointer_mode(0), PointerMode::Tablet);
        assert_eq!(
            engine.on_button(0, false, 0x101, true),
            vec![TabletOutputEvent::PointerModeChanged(0, PointerMode::Mouse)]
        );
        assert_eq!(engine.pointer_mode(0), PointerMode::Mouse);
        assert_eq!(
            engine.on_button(0, false, 0x101, true),
            vec![TabletOutputEvent::PointerModeChanged(
                0,
                PointerMode::Tablet
            )]
        );
        assert_eq!(engine.pointer_mode(0), PointerMode::Tablet);
    }
}
