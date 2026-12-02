//! Hot-path input pipeline primitives: pre-stage [`EmergencyHomeGuard`],
//! allocation-free [`HotkeyDetector`], and `StageChain` construction from
//! `omniput-config` rule sets.

use std::path::Path;

use omniput_backend::{GuardVerdict, RawGuard};
use omniput_config::{
    Action, Condition, HotkeyConfig, LayoutDirection, RuleSet, Target, UserConfig,
};
use omniput_net::EvdevBitset;
use omniput_proto::{Event, KeyCode, KeyState};
use omniput_remap_engine::{ChordMapStage, RemapStage, StageChain, SwapStage};

/// Pre-stage emergency escape guard: `LeftShift + RightShift + Esc`.
///
/// Evaluated on raw events inside [`omniput_backend::run_guarded`] before any
/// remap stage runs, guaranteeing the user can always release an exclusive grab
/// regardless of remap rules. Never allocates, blocks, or logs keys.
#[derive(Debug, Default)]
pub struct EmergencyHomeGuard {
    left_shift_held: bool,
    right_shift_held: bool,
}

impl EmergencyHomeGuard {
    /// Creates a fresh guard with no shift keys held.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            left_shift_held: false,
            right_shift_held: false,
        }
    }

    /// Resets held shift tracking when a grab ends.
    pub fn reset(&mut self) {
        self.left_shift_held = false;
        self.right_shift_held = false;
    }
}

impl RawGuard for EmergencyHomeGuard {
    fn inspect_raw(&mut self, event: Event) -> GuardVerdict {
        match event {
            Event::Key {
                code: KeyCode::LEFT_SHIFT,
                state,
            } => {
                self.left_shift_held = state.is_pressed();
                GuardVerdict::Pass
            }
            Event::Key {
                code: KeyCode::RIGHT_SHIFT,
                state,
            } => {
                self.right_shift_held = state.is_pressed();
                GuardVerdict::Pass
            }
            Event::Key {
                code: KeyCode::ESC,
                state: KeyState::Press,
            } if self.left_shift_held && self.right_shift_held => GuardVerdict::TriggerHome,
            _ => GuardVerdict::Pass,
        }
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
                    eprintln!(
                        "omniput-core: skipping rule file `{}` (note: call-syntax rules await tomet Value::Call support): {err}",
                        path.display()
                    );
                }
            },
            Err(err) => {
                eprintln!(
                    "omniput-core: could not read rule file `{}`: {err}",
                    path.display()
                );
            }
        }
    }

    build_stage_chains(local_name, &rulesets)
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
    fn emergency_guard_requires_both_shifts_and_esc_press() {
        let mut guard = EmergencyHomeGuard::new();

        assert_eq!(
            guard.inspect_raw(Event::Key {
                code: KeyCode::ESC,
                state: KeyState::Press,
            }),
            GuardVerdict::Pass
        );

        assert_eq!(
            guard.inspect_raw(Event::Key {
                code: KeyCode::LEFT_SHIFT,
                state: KeyState::Press,
            }),
            GuardVerdict::Pass
        );
        assert_eq!(
            guard.inspect_raw(Event::Key {
                code: KeyCode::ESC,
                state: KeyState::Press,
            }),
            GuardVerdict::Pass
        );

        assert_eq!(
            guard.inspect_raw(Event::Key {
                code: KeyCode::RIGHT_SHIFT,
                state: KeyState::Press,
            }),
            GuardVerdict::Pass
        );
        assert_eq!(
            guard.inspect_raw(Event::Key {
                code: KeyCode::ESC,
                state: KeyState::Press,
            }),
            GuardVerdict::TriggerHome
        );

        // Releasing one shift disarms the guard.
        assert_eq!(
            guard.inspect_raw(Event::Key {
                code: KeyCode::LEFT_SHIFT,
                state: KeyState::Release,
            }),
            GuardVerdict::Pass
        );
        assert_eq!(
            guard.inspect_raw(Event::Key {
                code: KeyCode::ESC,
                state: KeyState::Press,
            }),
            GuardVerdict::Pass
        );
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
