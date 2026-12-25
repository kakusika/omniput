//! OS-independent tablet button & ring translation state machine.

use std::collections::BTreeMap;

use omniput_proto::KeyCode;

use crate::config::{
    DisplayCommand, DisplayRef, Fit, MapTarget, OverlayTriggerMode, PointerMode,
    ResolvedTabletConfig, TabletAction, TabletCommand, glob_matches,
};
use crate::mapping::{Axis, Desktop, Display, PenMap, PlacedDisplay};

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
    /// The tablet now covers these displays: point them out to the user.
    OutlineDisplays(Vec<String>),
    /// The tablet now covers this display of another PC: let that PC point it out.
    AnnounceRemote {
        pc: String,
        display: String,
    },
    /// Keyboard and mouse follow the pen to this PC, or home.
    FocusPc(Option<String>),
    /// Something the user asked for cannot be done.
    Notice(String),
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
    desktop: Desktop,
    targets: Vec<TargetState>,
    map_revision: u64,
}

/// Where the samples of a pen go.
#[derive(Debug, Clone, PartialEq)]
pub enum Route {
    /// To this PC, unchanged while its displays are unknown.
    Local(Option<PenMap>),
    Remote {
        /// Fingerprint of the PC.
        pc: String,
        display: String,
        map: PenMap,
    },
}

/// What one device rule currently covers.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TargetState {
    current: MapTarget,
    /// Target to return to from the whole desktop.
    before_all: Option<MapTarget>,
}

fn initial_targets(config: &ResolvedTabletConfig) -> Vec<TargetState> {
    config
        .devices
        .iter()
        .map(|rule| TargetState {
            current: rule.target.clone(),
            before_all: None,
        })
        .collect()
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
            targets: initial_targets(&config),
            config,
            pointer_modes,
            ..Self::default()
        }
    }

    /// Replaces the active configuration, releasing any currently held outputs first.
    pub fn update_config(&mut self, config: ResolvedTabletConfig) -> Vec<TabletOutputEvent> {
        let mut out = self.release_all();
        self.pointer_modes = config
            .devices
            .iter()
            .enumerate()
            .map(|(i, r)| (i, r.pointer_mode))
            .collect();
        self.targets = initial_targets(&config);
        self.config = config;
        self.rings.clear();
        self.map_revision += 1;
        out.extend(self.missing_target_notices());
        out
    }

    /// Replaces the displays of this PC.
    pub fn update_displays(
        &mut self,
        pc_name: String,
        displays: Vec<Display>,
    ) -> Vec<TabletOutputEvent> {
        self.desktop.pc_name = pc_name;
        self.desktop.set_displays(displays);
        self.map_revision += 1;
        self.missing_target_notices()
    }

    /// Records which display has focus.
    pub fn update_focused_display(&mut self, name: String) {
        if self.desktop.focused.as_deref() != Some(name.as_str()) {
            self.desktop.focused = Some(name);
            self.map_revision += 1;
        }
    }

    /// Changes whenever a map from [`Self::pen_map`] may be outdated.
    pub fn map_revision(&self) -> u64 {
        self.map_revision
    }

    /// Replaces the placement of all displays of the group.
    pub fn update_layout(&mut self, placed: Vec<PlacedDisplay>) {
        self.desktop.set_layout(placed);
        self.map_revision += 1;
    }

    /// Records whether another PC accepts the pen. A pen that is on it comes
    /// back to this PC when it no longer does.
    pub fn update_reachable(&mut self, pc: &str, reachable: bool) -> Vec<TabletOutputEvent> {
        if !self.desktop.set_reachable(pc, reachable) {
            return Vec::new();
        }
        self.map_revision += 1;
        let mut out = Vec::new();
        for state in &self.targets {
            if !reachable
                && let MapTarget::Display(display) = &state.current
                && let Some(remote) = self.desktop.remote(display)
                && remote.fingerprint == pc
            {
                let reason = format!("{} no longer accepts the pen", remote.pc_name);
                push_unique(&mut out, TabletOutputEvent::Notice(reason));
            }
        }
        out
    }

    /// The displays of this PC.
    #[cfg(target_os = "linux")]
    pub fn desktop(&self) -> &Desktop {
        &self.desktop
    }

    /// Where a pen of rule `rule_idx` goes.
    pub fn route(&self, rule_idx: usize, x: Axis, y: Axis) -> Route {
        if let Some(state) = self.targets.get(rule_idx)
            && let Some(remote) = self.reached_remote(&state.current)
        {
            let fit = self.config.devices[rule_idx].fit;
            return Route::Remote {
                pc: remote.fingerprint.clone(),
                display: remote.display.name.clone(),
                map: PenMap::onto_display(x, y, remote.display.rect, fit),
            };
        }
        Route::Local(self.pen_map(rule_idx, x, y))
    }

    /// The display of another PC that `target` stands for, if the pen can go
    /// there now.
    fn reached_remote(&self, target: &MapTarget) -> Option<&PlacedDisplay> {
        let MapTarget::Display(display) = target else {
            return None;
        };
        if self.desktop.is_local(display) {
            return None;
        }
        self.desktop
            .remote(display)
            .filter(|r| self.desktop.is_reachable(&r.fingerprint))
    }

    /// Transform onto this PC for a pen of rule `rule_idx`, or `None` while the
    /// displays are unknown.
    fn pen_map(&self, rule_idx: usize, x: Axis, y: Axis) -> Option<PenMap> {
        let target = &self.targets.get(rule_idx)?.current;
        let fit = self
            .config
            .devices
            .get(rule_idx)
            .map_or(Fit::default(), |r| r.fit);
        PenMap::new(x, y, &self.desktop, target, fit)
    }

    /// Says why `display` cannot be a target, or `None` if it can.
    fn unavailable(&self, display: &DisplayRef) -> Option<String> {
        if let Some(pc) = &display.pc
            && !self.desktop.is_local(display)
        {
            return match self.desktop.remote(display) {
                None => Some(format!("There is no display {pc}/{}", display.name)),
                Some(remote) if self.desktop.is_reachable(&remote.fingerprint) => None,
                Some(remote) => Some(format!("{} does not accept the pen now", remote.pc_name)),
            };
        }
        self.desktop
            .displays()
            .iter()
            .all(|d| d.name != display.name)
            .then(|| format!("Display {} is not connected", display.name))
    }

    /// Reports configured or chosen targets that fell back to the whole desktop.
    fn missing_target_notices(&self) -> Vec<TabletOutputEvent> {
        if self.desktop.displays().is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for state in &self.targets {
            // Other PCs come and go; see `update_reachable`.
            if let MapTarget::Display(display) = &state.current
                && self.desktop.is_local(display)
                && let Some(reason) = self.unavailable(display)
            {
                push_unique(&mut out, TabletOutputEvent::Notice(reason));
            }
        }
        out
    }

    /// Runs `command` for one device rule, or for all of them.
    pub fn run_command(
        &mut self,
        rule_idx: Option<usize>,
        command: &TabletCommand,
    ) -> Vec<TabletOutputEvent> {
        if !self.config.enabled {
            return Vec::new();
        }
        let rules = match rule_idx {
            Some(idx) => idx..idx + 1,
            None => 0..self.config.devices.len(),
        };
        let mut out = Vec::new();
        for idx in rules {
            match command {
                TabletCommand::TogglePointerMode => {
                    let next = match self.pointer_mode(idx) {
                        PointerMode::Tablet => PointerMode::Mouse,
                        PointerMode::Mouse => PointerMode::Tablet,
                    };
                    self.pointer_modes.insert(idx, next);
                    out.push(TabletOutputEvent::PointerModeChanged(idx, next));
                }
                TabletCommand::Display(command) => {
                    for ev in self.switch_display(idx, command) {
                        push_unique(&mut out, ev);
                    }
                }
            }
        }
        out
    }

    fn switch_display(
        &mut self,
        rule_idx: usize,
        command: &DisplayCommand,
    ) -> Vec<TabletOutputEvent> {
        let Some(state) = self.targets.get(rule_idx).cloned() else {
            return Vec::new();
        };
        let was_on = self.reached_remote(&state.current).cloned();
        let Some(next) = self.next_target(&state, was_on.as_ref(), command) else {
            return Vec::new();
        };
        if let MapTarget::Display(display) = &next
            && let Some(reason) = self.unavailable(display)
        {
            return vec![TabletOutputEvent::Notice(reason)];
        }

        let mut out = Vec::new();
        let now_on = self.reached_remote(&next).map(|r| r.fingerprint.clone());
        match self.reached_remote(&next) {
            Some(remote) => out.push(TabletOutputEvent::AnnounceRemote {
                pc: remote.fingerprint.clone(),
                display: remote.display.name.clone(),
            }),
            None => out.push(TabletOutputEvent::OutlineDisplays(
                match self.desktop.display_for(&next) {
                    Some(display) => vec![display.name.clone()],
                    None => self
                        .desktop
                        .displays()
                        .iter()
                        .map(|d| d.name.clone())
                        .collect(),
                },
            )),
        }
        if now_on != was_on.map(|r| r.fingerprint) {
            out.push(TabletOutputEvent::FocusPc(now_on));
        }

        let slot = &mut self.targets[rule_idx];
        if next == MapTarget::All && state.current != MapTarget::All {
            slot.before_all = Some(state.current);
        }
        slot.current = next;
        self.map_revision += 1;
        out
    }

    /// The target `command` leads to, or `None` while no display is known.
    fn next_target(
        &self,
        state: &TargetState,
        on_remote: Option<&PlacedDisplay>,
        command: &DisplayCommand,
    ) -> Option<MapTarget> {
        let walk = self.desktop.walk();
        let current = match on_remote {
            Some(remote) => Some(DisplayRef {
                pc: Some(remote.fingerprint.clone()),
                name: remote.display.name.clone(),
            }),
            None => self
                .desktop
                .display_for(&state.current)
                .map(|d| DisplayRef {
                    pc: None,
                    name: d.name.clone(),
                }),
        };
        let position = current.and_then(|cur| walk.iter().position(|d| *d == cur));
        let at = |idx: usize| walk.get(idx).cloned().map(MapTarget::Display);
        match command {
            DisplayCommand::Next => at(position.map_or(0, |i| (i + 1) % walk.len())),
            DisplayCommand::Previous => at(match position {
                Some(i) => (i + walk.len() - 1) % walk.len(),
                None => walk.len().checked_sub(1)?,
            }),
            DisplayCommand::ToggleAll if state.current != MapTarget::All => Some(MapTarget::All),
            DisplayCommand::ToggleAll => state.before_all.clone().or_else(|| at(0)),
            DisplayCommand::Set(target) => Some(target.clone()),
        }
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
            TabletAction::Command(command) => self.run_command(Some(rule_idx), &command),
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
        let (steps, action) = if cw > 0 {
            (cw, ring_cfg.cw.clone())
        } else {
            (ccw, ring_cfg.ccw.clone())
        };
        let Some(action) = action else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(steps);
        for _ in 0..steps {
            match &action {
                TabletAction::Keys(keys) => out.push(TabletOutputEvent::KeyChordTap(keys.clone())),
                TabletAction::Overlay { id, .. } => {
                    out.push(TabletOutputEvent::OverlayToggle(id.clone()));
                }
                TabletAction::Command(command) => {
                    out.extend(self.run_command(Some(rule_idx), command));
                }
            }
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

fn push_unique(out: &mut Vec<TabletOutputEvent>, ev: TabletOutputEvent) {
    if !out.contains(&ev) {
        out.push(ev);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ResolvedDeviceRules, ResolvedRing};
    use crate::mapping::Rect;

    fn sample_config() -> ResolvedTabletConfig {
        ResolvedTabletConfig {
            enabled: true,
            devices: vec![ResolvedDeviceRules {
                match_pattern: "Wacom*".into(),
                pointer_mode: PointerMode::Tablet,
                target: MapTarget::All,
                fit: Fit::Contain,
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
                    (
                        0x101,
                        TabletAction::Command(TabletCommand::TogglePointerMode),
                    ),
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

    fn display(name: &str, x: f64) -> Display {
        Display {
            name: name.into(),
            rect: Rect {
                x,
                y: 0.0,
                w: 1920.0,
                h: 1080.0,
            },
        }
    }

    fn outline(names: &[&str]) -> Vec<TabletOutputEvent> {
        vec![TabletOutputEvent::OutlineDisplays(
            names.iter().map(|n| n.to_string()).collect(),
        )]
    }

    fn run(engine: &mut TabletEngine, action: &str) -> Vec<TabletOutputEvent> {
        engine.run_command(None, &TabletCommand::parse(action).unwrap())
    }

    #[test]
    fn display_commands_walk_the_displays_from_left_to_right() {
        let mut engine = TabletEngine::new(sample_config());
        // Nothing to switch to before the displays are known.
        assert!(run(&mut engine, "next_display").is_empty());
        assert!(run(&mut engine, "prev_display").is_empty());

        engine.update_displays("pc".into(), vec![display("B", 1920.0), display("A", 0.0)]);
        assert_eq!(run(&mut engine, "next_display"), outline(&["A"]));
        assert_eq!(run(&mut engine, "next_display"), outline(&["B"]));
        assert_eq!(run(&mut engine, "next_display"), outline(&["A"]));
        assert_eq!(run(&mut engine, "prev_display"), outline(&["B"]));
        assert_eq!(
            run(&mut engine, "toggle_all_displays"),
            outline(&["A", "B"])
        );
        assert_eq!(run(&mut engine, "toggle_all_displays"), outline(&["B"]));
        assert_eq!(run(&mut engine, "display:pc/A"), outline(&["A"]));
    }

    #[test]
    fn unavailable_targets_are_refused_and_reported() {
        let mut engine = TabletEngine::new(sample_config());
        engine.update_displays("pc".into(), vec![display("A", 0.0), display("B", 1920.0)]);
        run(&mut engine, "display:B");
        for action in ["display:C", "display:win/A"] {
            let revision = engine.map_revision();
            assert!(matches!(
                run(&mut engine, action)[..],
                [TabletOutputEvent::Notice(_)]
            ));
            assert_eq!(engine.map_revision(), revision);
        }

        // Unplugging the target is reported; plugging it back restores it.
        assert!(matches!(
            engine.update_displays("pc".into(), vec![display("A", 0.0)])[..],
            [TabletOutputEvent::Notice(_)]
        ));
        assert!(
            engine
                .update_displays("pc".into(), vec![display("A", 0.0), display("B", 1920.0)])
                .is_empty()
        );
        assert_eq!(run(&mut engine, "next_display"), outline(&["A"]));
    }

    #[test]
    fn the_map_follows_focus_and_configuration() {
        let axis = Axis {
            min: 0,
            max: 1000,
            resolution: 0,
        };
        let mut engine = TabletEngine::new(sample_config());
        assert!(engine.pen_map(0, axis, axis).is_none());
        engine.update_displays("pc".into(), vec![display("A", 0.0), display("B", 1920.0)]);

        run(&mut engine, "display:focused");
        let whole_desktop = engine.pen_map(0, axis, axis);
        engine.update_focused_display("B".into());
        let on_b = engine.pen_map(0, axis, axis).unwrap();
        assert_ne!(whole_desktop.as_ref(), Some(&on_b));
        assert!(on_b.map(0, 0).0 >= 500);
        let revision = engine.map_revision();
        engine.update_focused_display("B".into());
        assert_eq!(engine.map_revision(), revision);

        let mut config = sample_config();
        config.devices[0].fit = Fit::Stretch;
        assert!(engine.update_config(config).is_empty());
        assert_ne!(engine.map_revision(), revision);
    }

    /// This PC with A and B; "win" with one display to the right, above it "old".
    fn group() -> Vec<PlacedDisplay> {
        let placed = |pc: &str, name: &str, x: f64, y: f64| {
            let mut display = display(name, x);
            display.rect.y = y;
            PlacedDisplay {
                pc_name: pc.into(),
                fingerprint: format!("fp-{pc}"),
                is_local: pc == "pc",
                display,
            }
        };
        vec![
            placed("win", "D1", 3840.0, 0.0),
            placed("old", "D1", 3840.0, -1080.0),
            placed("pc", "A", 0.0, 0.0),
            placed("pc", "B", 1920.0, 0.0),
        ]
    }

    fn engine_in_group() -> TabletEngine {
        let mut engine = TabletEngine::new(sample_config());
        engine.update_displays("pc".into(), vec![display("A", 0.0), display("B", 1920.0)]);
        engine.update_layout(group());
        assert!(engine.update_reachable("fp-win", true).is_empty());
        engine
    }

    fn remote_events(pc: &str, focus: bool) -> Vec<TabletOutputEvent> {
        let mut events = vec![TabletOutputEvent::AnnounceRemote {
            pc: pc.into(),
            display: "D1".into(),
        }];
        if focus {
            events.push(TabletOutputEvent::FocusPc(Some(pc.into())));
        }
        events
    }

    const AXIS: Axis = Axis {
        min: 0,
        max: 1000,
        resolution: 0,
    };

    #[test]
    fn walking_crosses_to_other_pcs_and_takes_focus_along() {
        let mut engine = engine_in_group();
        run(&mut engine, "display:B");
        assert_eq!(
            run(&mut engine, "next_display"),
            remote_events("fp-win", true)
        );
        assert!(matches!(engine.route(0, AXIS, AXIS), Route::Remote { pc, .. } if pc == "fp-win"));
        // "old" does not run a tablet module, so the walk wraps around to A.
        let mut home = outline(&["A"]);
        home.push(TabletOutputEvent::FocusPc(None));
        assert_eq!(run(&mut engine, "next_display"), home);
        assert!(matches!(engine.route(0, AXIS, AXIS), Route::Local(Some(_))));
        // By name, and again without moving focus twice.
        assert_eq!(
            run(&mut engine, "display:win/D1"),
            remote_events("fp-win", true)
        );
        assert_eq!(
            run(&mut engine, "display:win/D1"),
            remote_events("fp-win", false)
        );
        // The whole desktop means this PC.
        let mut all = outline(&["A", "B"]);
        all.push(TabletOutputEvent::FocusPc(None));
        assert_eq!(run(&mut engine, "toggle_all_displays"), all);
        assert_eq!(
            run(&mut engine, "toggle_all_displays"),
            remote_events("fp-win", true)
        );
    }

    #[test]
    fn a_pen_comes_home_when_the_other_pc_goes_away() {
        let mut engine = engine_in_group();
        run(&mut engine, "display:win/D1");
        assert!(matches!(
            engine.update_reachable("fp-win", false)[..],
            [TabletOutputEvent::Notice(_)]
        ));
        assert!(matches!(engine.route(0, AXIS, AXIS), Route::Local(Some(_))));
        // It goes back by itself, without grabbing focus.
        assert!(engine.update_reachable("fp-win", true).is_empty());
        assert!(matches!(engine.route(0, AXIS, AXIS), Route::Remote { .. }));

        for action in ["display:old/D1", "display:win/D2", "display:nobody/D1"] {
            assert!(matches!(
                run(&mut engine, action)[..],
                [TabletOutputEvent::Notice(_)]
            ));
        }
    }

    #[test]
    fn a_remote_pen_covers_its_display_but_not_the_border() {
        let mut engine = engine_in_group();
        run(&mut engine, "display:win/D1");
        let Route::Remote { map, .. } = engine.route(0, AXIS, AXIS) else {
            panic!("expected a remote route");
        };
        let (x0, _) = map.fraction(0, 500);
        let (x1, y1) = map.fraction(1000, 500);
        assert!((x0 * 1920.0 - 2.0).abs() < 1e-6 && (x1 * 1920.0 - 1918.0).abs() < 1e-6);
        assert!((y1 - 0.5).abs() < 1e-6);
    }
}
