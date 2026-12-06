//! `omniput-remap-engine`: pure, OS-independent input transformation stages.
//!
//! # Design
//!
//! - [`Stage`] is the hot-path hook sketched in `tmtroot/architecture.tmt`:
//!   `on_event`, `on_tick`, `next_deadline`, and `on_focus_change`, taking a
//!   stack-backed [`StageCx`] so emitting `0..n` events never allocates on the
//!   heap or blocks.
//! - [`StageChain`] executes an ordered pipeline of `Box<dyn Stage>` instances
//!   with fault isolation. A stage faults when it panics (caught with
//!   `std::panic::catch_unwind`) or when it breaks the emit contract by
//!   overflowing [`StageCx`]. A faulted stage's output for the failing call is
//!   discarded, the whole input batch of that call passes through it
//!   unchanged, and it acts as the identity on all future calls. Events are
//!   never dropped silently: an overflow is a fault, not a truncation.
//! - P2 implements only actions with unambiguous semantics:
//!   - [`RemapStage`]: single-key remap (`remap(from, to)`), releasing `to` on
//!     focus change if held.
//!   - [`SwapStage`]: symmetric key swap (`swap(a, b)`), releasing held output
//!     keys on focus change.
//!   - [`ChordMapStage`]: chord-to-key mapping (`map(chord(mods..., trigger), to)`).
//!     Modifiers pass through on initial press; when the trigger is pressed
//!     while all chord modifiers are physically held, held modifiers are
//!     temporarily released, `to` is pressed, and modifiers are restored when
//!     the trigger is released (if still physically held) so chained chord rules
//!     compose cleanly.
//! - [`PointerSpeedStage`]: source-side per-target pointer motion multiplier
//!   driven by an atomic [`PointerFactorHandle`], carrying sub-count
//!   remainders per axis and resetting them on focus change.
//! - [`KeymapStage`]: QMK-style layer stack (`MO`, `TG`, `Transparent`
//!   fallthrough) and time-driven / permissive tap-hold stage with zero
//!   hot-path allocations.

pub mod keymap;

pub use keymap::{
    BASE_LAYER, DEFAULT_TAP_HOLD_TIMEOUT_MS, HoldAction, KeyBinding, KeymapBuilder, KeymapStage,
    LayerId, MAX_LAYERS,
};

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use omniput_proto::{Event, KeyCode, KeyState};

/// Maximum number of events a single stage step may emit into [`StageCx`].
pub const MAX_STAGE_EMIT: usize = 64;

const DUMMY_EVENT: Event = Event::PointerMotion { dx: 0, dy: 0 };

/// Focus transition delivered to [`Stage::on_focus_change`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FocusChange {
    /// Input focus entered this pipeline's target.
    Gained,
    /// Input focus left this pipeline's target; stages must release held keys
    /// and reset transient state.
    Lost,
}

/// Fixed-capacity stack buffer passed to [`Stage`] methods to emit `0..n`
/// events without heap allocation on the hot path.
///
/// Emitting more than [`MAX_STAGE_EMIT`] events is a contract violation: the
/// buffer records it as an overflow, and whoever runs the stage must treat the
/// whole call as failed (see [`StageChain`]). Dropping the excess would be
/// worse than failing: a lost key release leaves a key stuck down.
#[derive(Debug, Clone)]
pub struct StageCx {
    buf: [Event; MAX_STAGE_EMIT],
    len: usize,
    overflowed: bool,
}

impl Default for StageCx {
    fn default() -> Self {
        Self::new()
    }
}

impl StageCx {
    /// Creates an empty [`StageCx`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            buf: [DUMMY_EVENT; MAX_STAGE_EMIT],
            len: 0,
            overflowed: false,
        }
    }

    /// Emits a single [`Event`] downstream without allocating.
    ///
    /// Beyond [`MAX_STAGE_EMIT`] events the call is marked as overflowed
    /// instead of storing the event; see [`StageCx::overflowed`].
    pub fn emit(&mut self, ev: Event) {
        if self.len < MAX_STAGE_EMIT {
            self.buf[self.len] = ev;
            self.len += 1;
        } else {
            self.overflowed = true;
        }
    }

    /// Returns the emitted events slice.
    #[must_use]
    pub fn as_slice(&self) -> &[Event] {
        &self.buf[..self.len]
    }

    /// Number of events emitted so far.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Whether no event has been emitted.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Whether more than [`MAX_STAGE_EMIT`] events were emitted. The output of
    /// an overflowed call is incomplete and must not be used.
    #[must_use]
    pub const fn overflowed(&self) -> bool {
        self.overflowed
    }

    /// Clears all emitted events for reuse.
    pub fn clear(&mut self) {
        self.len = 0;
        self.overflowed = false;
    }

    fn extend_from_slice(&mut self, events: &[Event]) {
        for &ev in events {
            self.emit(ev);
        }
    }
}

/// A stateful input transformation stage in the hot-path pipeline.
pub trait Stage: Send {
    /// Processes 1 input event and emits `0..n` events via `cx.emit`.
    /// Must not block or allocate on the hot path.
    fn on_event(&mut self, ev: Event, cx: &mut StageCx);

    /// Timer callback for time-dependent stages. Called at [`Stage::next_deadline`].
    fn on_tick(&mut self, _now: Instant, _cx: &mut StageCx) {}

    /// Next timer deadline required by this stage, if any.
    fn next_deadline(&self) -> Option<Instant> {
        None
    }

    /// Called on focus changes so stages release any synthetically held keys
    /// and reset transient state.
    fn on_focus_change(&mut self, _change: FocusChange, _cx: &mut StageCx) {}
}

struct StageSlot {
    stage: Box<dyn Stage>,
    faulted: bool,
}

/// Ordered pipeline of [`Stage`] instances with panic isolation.
///
/// If a stage panics or overflows [`StageCx`] inside any [`Stage`] method, it
/// is marked faulted, everything it emitted during that call is discarded, the
/// call's whole input batch passes through unchanged, and events pass straight
/// through it thereafter.
///
/// When the chain itself runs as a [`Stage`], the caller's `cx` follows the
/// same contract: the caller must check [`StageCx::overflowed`].
pub struct StageChain {
    slots: Vec<StageSlot>,
    front: StageCx,
    back: StageCx,
    scratch: StageCx,
}

impl Default for StageChain {
    fn default() -> Self {
        Self::new()
    }
}

impl StageChain {
    /// Creates an empty stage chain.
    #[must_use]
    pub fn new() -> Self {
        Self {
            slots: Vec::new(),
            front: StageCx::new(),
            back: StageCx::new(),
            scratch: StageCx::new(),
        }
    }

    /// Appends a stage to the end of the pipeline.
    pub fn push(&mut self, stage: Box<dyn Stage>) {
        self.slots.push(StageSlot {
            stage,
            faulted: false,
        });
    }

    /// Returns the number of stages that have faulted due to a panic.
    #[must_use]
    pub fn faulted_count(&self) -> usize {
        self.slots.iter().filter(|s| s.faulted).count()
    }

    /// Returns whether the stage at `index` has been disabled due to a panic.
    #[must_use]
    pub fn is_faulted(&self, index: usize) -> Option<bool> {
        self.slots.get(index).map(|s| s.faulted)
    }

    /// Runs `front` through stages `start_idx..self.slots.len()`, writing final
    /// output into `out`.
    fn propagate_from(&mut self, start_idx: usize, out: &mut StageCx) {
        for idx in start_idx..self.slots.len() {
            if self.slots[idx].faulted {
                continue;
            }
            self.back.clear();
            let input_slice = self.front.as_slice();

            for &ev in input_slice {
                self.scratch.clear();
                let res = catch_unwind(AssertUnwindSafe(|| {
                    self.slots[idx].stage.on_event(ev, &mut self.scratch);
                }));
                let fits = self.back.len() + self.scratch.len() <= MAX_STAGE_EMIT;
                if res.is_ok() && !self.scratch.overflowed() && fits {
                    self.back.extend_from_slice(self.scratch.as_slice());
                } else {
                    // Panic or overflow: the stage becomes the identity, for
                    // this whole batch too. The input batch itself came from a
                    // StageCx, so it always fits.
                    self.slots[idx].faulted = true;
                    self.back.clear();
                    self.back.extend_from_slice(input_slice);
                    break;
                }
            }

            std::mem::swap(&mut self.front, &mut self.back);
        }
        out.extend_from_slice(self.front.as_slice());
    }
}

impl Stage for StageChain {
    fn on_event(&mut self, ev: Event, cx: &mut StageCx) {
        self.front.clear();
        self.front.emit(ev);
        self.propagate_from(0, cx);
    }

    fn on_tick(&mut self, now: Instant, cx: &mut StageCx) {
        for idx in 0..self.slots.len() {
            if self.slots[idx].faulted {
                continue;
            }
            self.scratch.clear();
            let res = catch_unwind(AssertUnwindSafe(|| {
                self.slots[idx].stage.on_tick(now, &mut self.scratch);
            }));
            match res {
                Ok(()) if !self.scratch.overflowed() => {
                    if !self.scratch.as_slice().is_empty() {
                        self.front.clear();
                        self.front.extend_from_slice(self.scratch.as_slice());
                        self.propagate_from(idx + 1, cx);
                    }
                }
                _ => {
                    self.slots[idx].faulted = true;
                }
            }
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.slots
            .iter()
            .filter(|slot| !slot.faulted)
            .filter_map(|slot| slot.stage.next_deadline())
            .min()
    }

    fn on_focus_change(&mut self, change: FocusChange, cx: &mut StageCx) {
        for idx in 0..self.slots.len() {
            if self.slots[idx].faulted {
                continue;
            }
            self.scratch.clear();
            let res = catch_unwind(AssertUnwindSafe(|| {
                self.slots[idx]
                    .stage
                    .on_focus_change(change, &mut self.scratch);
            }));
            match res {
                Ok(()) if !self.scratch.overflowed() => {
                    if !self.scratch.as_slice().is_empty() {
                        self.front.clear();
                        self.front.extend_from_slice(self.scratch.as_slice());
                        self.propagate_from(idx + 1, cx);
                    }
                }
                _ => {
                    self.slots[idx].faulted = true;
                }
            }
        }
    }
}

/// Unconditional single-key remap (`remap(from, to)`).
#[derive(Debug, Clone, Copy)]
pub struct RemapStage {
    from: KeyCode,
    to: KeyCode,
    held: bool,
}

impl RemapStage {
    /// Creates a stage that maps key `from` to `to`.
    #[must_use]
    pub const fn new(from: KeyCode, to: KeyCode) -> Self {
        Self {
            from,
            to,
            held: false,
        }
    }
}

impl Stage for RemapStage {
    fn on_event(&mut self, ev: Event, cx: &mut StageCx) {
        match ev {
            Event::Key { code, state } if code == self.from => {
                self.held = state.is_pressed();
                cx.emit(Event::Key {
                    code: self.to,
                    state,
                });
            }
            other => cx.emit(other),
        }
    }

    fn on_focus_change(&mut self, _change: FocusChange, cx: &mut StageCx) {
        if self.held {
            self.held = false;
            cx.emit(Event::Key {
                code: self.to,
                state: KeyState::Release,
            });
        }
    }
}

/// Symmetric swap of two keys (`swap(a, b)`).
#[derive(Debug, Clone, Copy)]
pub struct SwapStage {
    a: KeyCode,
    b: KeyCode,
    /// Whether `a` was pressed (resulting in `b` being held downstream).
    a_held: bool,
    /// Whether `b` was pressed (resulting in `a` being held downstream).
    b_held: bool,
}

impl SwapStage {
    /// Creates a stage that swaps keys `a` and `b`.
    #[must_use]
    pub const fn new(a: KeyCode, b: KeyCode) -> Self {
        Self {
            a,
            b,
            a_held: false,
            b_held: false,
        }
    }
}

impl Stage for SwapStage {
    fn on_event(&mut self, ev: Event, cx: &mut StageCx) {
        match ev {
            Event::Key { code, state } if code == self.a => {
                self.a_held = state.is_pressed();
                cx.emit(Event::Key {
                    code: self.b,
                    state,
                });
            }
            Event::Key { code, state } if code == self.b => {
                self.b_held = state.is_pressed();
                cx.emit(Event::Key {
                    code: self.a,
                    state,
                });
            }
            other => cx.emit(other),
        }
    }

    fn on_focus_change(&mut self, _change: FocusChange, cx: &mut StageCx) {
        if self.a_held {
            self.a_held = false;
            cx.emit(Event::Key {
                code: self.b,
                state: KeyState::Release,
            });
        }
        if self.b_held {
            self.b_held = false;
            cx.emit(Event::Key {
                code: self.a,
                state: KeyState::Release,
            });
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ChordModState {
    code: KeyCode,
    physically_held: bool,
    suppressed: bool,
}

/// Maps a key chord (`chord(mods..., trigger)`) to an output key (`to`).
#[derive(Debug, Clone)]
pub struct ChordMapStage {
    mods: Vec<ChordModState>,
    trigger: KeyCode,
    output: KeyCode,
    active: bool,
}

impl ChordMapStage {
    /// Creates a chord mapping where `modifiers` must be held when `trigger` is
    /// pressed in order to emit `output`.
    #[must_use]
    pub fn new(modifiers: &[KeyCode], trigger: KeyCode, output: KeyCode) -> Self {
        let mods = modifiers
            .iter()
            .copied()
            .map(|code| ChordModState {
                code,
                physically_held: false,
                suppressed: false,
            })
            .collect();
        Self {
            mods,
            trigger,
            output,
            active: false,
        }
    }

    /// Convenience constructor from a full chord slice `[mod1, ..., trigger]`.
    /// Returns `None` if `chord` is empty.
    #[must_use]
    pub fn from_chord(chord: &[KeyCode], output: KeyCode) -> Option<Self> {
        let (&trigger, modifiers) = chord.split_last()?;
        Some(Self::new(modifiers, trigger, output))
    }

    fn all_mods_held(&self) -> bool {
        self.mods.iter().all(|m| m.physically_held)
    }
}

impl Stage for ChordMapStage {
    fn on_event(&mut self, ev: Event, cx: &mut StageCx) {
        match ev {
            Event::Key { code, state } if code == self.trigger => match state {
                KeyState::Press => {
                    if self.active {
                        cx.emit(Event::Key {
                            code: self.output,
                            state: KeyState::Press,
                        });
                    } else if self.all_mods_held() {
                        for m in &mut self.mods {
                            if !m.suppressed {
                                cx.emit(Event::Key {
                                    code: m.code,
                                    state: KeyState::Release,
                                });
                                m.suppressed = true;
                            }
                        }
                        self.active = true;
                        cx.emit(Event::Key {
                            code: self.output,
                            state: KeyState::Press,
                        });
                    } else {
                        cx.emit(ev);
                    }
                }
                KeyState::Release => {
                    if self.active {
                        self.active = false;
                        cx.emit(Event::Key {
                            code: self.output,
                            state: KeyState::Release,
                        });
                        for m in &mut self.mods {
                            if m.suppressed {
                                m.suppressed = false;
                                if m.physically_held {
                                    cx.emit(Event::Key {
                                        code: m.code,
                                        state: KeyState::Press,
                                    });
                                }
                            }
                        }
                    } else {
                        cx.emit(ev);
                    }
                }
            },
            Event::Key { code, state } => {
                if let Some(m) = self.mods.iter_mut().find(|m| m.code == code) {
                    match state {
                        KeyState::Press => {
                            m.physically_held = true;
                            if !m.suppressed {
                                cx.emit(ev);
                            }
                        }
                        KeyState::Release => {
                            m.physically_held = false;
                            if m.suppressed {
                                m.suppressed = false;
                            } else {
                                cx.emit(ev);
                            }
                        }
                    }
                } else {
                    cx.emit(ev);
                }
            }
            other => cx.emit(other),
        }
    }

    fn on_focus_change(&mut self, _change: FocusChange, cx: &mut StageCx) {
        if self.active {
            self.active = false;
            cx.emit(Event::Key {
                code: self.output,
                state: KeyState::Release,
            });
        }
        for m in &mut self.mods {
            if m.physically_held && !m.suppressed {
                cx.emit(Event::Key {
                    code: m.code,
                    state: KeyState::Release,
                });
            }
            m.physically_held = false;
            m.suppressed = false;
        }
    }
}

fn sanitize_factor(factor: f64) -> f64 {
    if factor.is_finite() && factor > 0.0 {
        factor
    } else {
        1.0
    }
}

fn trunc_clamped_i32(v: f64) -> i32 {
    if !v.is_finite() {
        return 0;
    }
    let t = v.trunc();
    if t >= f64::from(i32::MAX) {
        i32::MAX
    } else if t <= f64::from(i32::MIN) {
        i32::MIN
    } else {
        t as i32
    }
}

/// Lock-free shared pointer speed multiplier read on the input hot path.
///
/// Stores `f64` bit patterns inside an [`AtomicU64`] so switching targets or
/// applying live overrides/reloads never locks, blocks, or allocates per event.
#[derive(Debug, Clone)]
pub struct PointerFactorHandle {
    bits: Arc<AtomicU64>,
}

impl Default for PointerFactorHandle {
    fn default() -> Self {
        Self::new(1.0)
    }
}

impl PointerFactorHandle {
    /// Creates a handle initialized to `factor` (defaulting to `1.0` if non-finite or `<= 0.0`).
    #[must_use]
    pub fn new(factor: f64) -> Self {
        Self {
            bits: Arc::new(AtomicU64::new(sanitize_factor(factor).to_bits())),
        }
    }

    /// Reads the current multiplier atomically without locking.
    #[must_use]
    pub fn get(&self) -> f64 {
        f64::from_bits(self.bits.load(Ordering::Acquire))
    }

    /// Updates the multiplier atomically (`1.0` if non-finite or `<= 0.0`).
    pub fn set(&self, factor: f64) {
        self.bits
            .store(sanitize_factor(factor).to_bits(), Ordering::Release);
    }
}

/// Source-side pipeline [`Stage`] that scales relative pointer motion
/// ([`Event::PointerMotion`]) by the active target's multiplier while carrying
/// sub-count remainders per axis.
///
/// Wheel ([`Event::Scroll`]), keyboard, and button events pass through
/// untouched. Focus transitions reset both axis remainders so fractional motion
/// from one target never leaks into another.
#[derive(Debug)]
pub struct PointerSpeedStage {
    factor: PointerFactorHandle,
    rem_x: f64,
    rem_y: f64,
}

impl PointerSpeedStage {
    /// Creates a stage with a fixed initial `factor`.
    #[must_use]
    pub fn new(factor: f64) -> Self {
        Self::with_handle(PointerFactorHandle::new(factor))
    }

    /// Creates a stage backed by a shared [`PointerFactorHandle`].
    #[must_use]
    pub const fn with_handle(factor: PointerFactorHandle) -> Self {
        Self {
            factor,
            rem_x: 0.0,
            rem_y: 0.0,
        }
    }
}

impl Stage for PointerSpeedStage {
    fn on_event(&mut self, ev: Event, cx: &mut StageCx) {
        let Event::PointerMotion { dx, dy } = ev else {
            cx.emit(ev);
            return;
        };

        let factor = sanitize_factor(self.factor.get());
        if factor.to_bits() == 1.0_f64.to_bits() && self.rem_x == 0.0 && self.rem_y == 0.0 {
            cx.emit(ev);
            return;
        }

        self.rem_x += f64::from(dx) * factor;
        self.rem_y += f64::from(dy) * factor;
        if !self.rem_x.is_finite() {
            self.rem_x = 0.0;
        }
        if !self.rem_y.is_finite() {
            self.rem_y = 0.0;
        }

        let out_dx = trunc_clamped_i32(self.rem_x);
        let out_dy = trunc_clamped_i32(self.rem_y);
        self.rem_x -= f64::from(out_dx);
        self.rem_y -= f64::from(out_dy);

        if out_dx != 0 || out_dy != 0 {
            cx.emit(Event::PointerMotion {
                dx: out_dx,
                dy: out_dy,
            });
        }
    }

    fn on_focus_change(&mut self, _change: FocusChange, _cx: &mut StageCx) {
        self.rem_x = 0.0;
        self.rem_y = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_event(stage: &mut dyn Stage, ev: Event) -> Vec<Event> {
        let mut cx = StageCx::new();
        stage.on_event(ev, &mut cx);
        cx.as_slice().to_vec()
    }

    fn key(code: KeyCode, state: KeyState) -> Event {
        Event::Key { code, state }
    }

    #[test]
    fn remap_stage_maps_and_releases_on_focus_change() {
        let mut stage = RemapStage::new(KeyCode::CAPS_LOCK, KeyCode::ESC);

        assert_eq!(
            run_event(&mut stage, key(KeyCode::CAPS_LOCK, KeyState::Press)),
            vec![key(KeyCode::ESC, KeyState::Press)]
        );
        assert_eq!(
            run_event(&mut stage, key(KeyCode::A, KeyState::Press)),
            vec![key(KeyCode::A, KeyState::Press)]
        );

        let mut cx = StageCx::new();
        stage.on_focus_change(FocusChange::Lost, &mut cx);
        assert_eq!(cx.as_slice(), &[key(KeyCode::ESC, KeyState::Release)]);
    }

    #[test]
    fn swap_stage_swaps_symmetrically() {
        let mut stage = SwapStage::new(KeyCode::LEFT_CTRL, KeyCode::LEFT_META);
        assert_eq!(
            run_event(&mut stage, key(KeyCode::LEFT_CTRL, KeyState::Press)),
            vec![key(KeyCode::LEFT_META, KeyState::Press)]
        );
        assert_eq!(
            run_event(&mut stage, key(KeyCode::LEFT_META, KeyState::Release)),
            vec![key(KeyCode::LEFT_CTRL, KeyState::Release)]
        );
    }

    #[test]
    fn chord_map_composes_consecutive_chords_and_handles_early_mod_release() {
        let mut chain = StageChain::new();
        chain.push(Box::new(
            ChordMapStage::from_chord(&[KeyCode::LEFT_CTRL, KeyCode::N], KeyCode::DOWN).unwrap(),
        ));
        chain.push(Box::new(
            ChordMapStage::from_chord(&[KeyCode::LEFT_CTRL, KeyCode::P], KeyCode::UP).unwrap(),
        ));

        assert_eq!(
            run_event(&mut chain, key(KeyCode::LEFT_CTRL, KeyState::Press)),
            vec![key(KeyCode::LEFT_CTRL, KeyState::Press)]
        );
        // Ctrl+N -> release Ctrl, press Down
        assert_eq!(
            run_event(&mut chain, key(KeyCode::N, KeyState::Press)),
            vec![
                key(KeyCode::LEFT_CTRL, KeyState::Release),
                key(KeyCode::DOWN, KeyState::Press),
            ]
        );
        // Release N -> release Down, restore Ctrl
        assert_eq!(
            run_event(&mut chain, key(KeyCode::N, KeyState::Release)),
            vec![
                key(KeyCode::DOWN, KeyState::Release),
                key(KeyCode::LEFT_CTRL, KeyState::Press),
            ]
        );
        // Ctrl+P immediately works while Ctrl stays held
        assert_eq!(
            run_event(&mut chain, key(KeyCode::P, KeyState::Press)),
            vec![
                key(KeyCode::LEFT_CTRL, KeyState::Release),
                key(KeyCode::UP, KeyState::Press),
            ]
        );
        // Releasing Ctrl before P does not duplicate Ctrl Release and does not restore Ctrl on P Release
        assert!(run_event(&mut chain, key(KeyCode::LEFT_CTRL, KeyState::Release)).is_empty());
        assert_eq!(
            run_event(&mut chain, key(KeyCode::P, KeyState::Release)),
            vec![key(KeyCode::UP, KeyState::Release)]
        );
    }

    #[test]
    fn overflowing_stage_faults_instead_of_dropping_events() {
        struct FloodStage;
        impl Stage for FloodStage {
            fn on_event(&mut self, _ev: Event, cx: &mut StageCx) {
                for _ in 0..=MAX_STAGE_EMIT {
                    cx.emit(key(KeyCode::X, KeyState::Press));
                }
            }
        }

        let mut chain = StageChain::new();
        chain.push(Box::new(FloodStage));
        chain.push(Box::new(RemapStage::new(KeyCode::CAPS_LOCK, KeyCode::ESC)));

        // The flood is discarded as a whole; the original event passes through
        // the faulted stage and is still remapped downstream.
        assert_eq!(
            run_event(&mut chain, key(KeyCode::CAPS_LOCK, KeyState::Release)),
            vec![key(KeyCode::ESC, KeyState::Release)]
        );
        assert_eq!(chain.is_faulted(0), Some(true));
    }

    #[test]
    fn panicking_stage_is_isolated_and_bypassed() {
        struct PanickingStage {
            emit_before_panic: bool,
        }
        impl Stage for PanickingStage {
            fn on_event(&mut self, ev: Event, cx: &mut StageCx) {
                if self.emit_before_panic {
                    cx.emit(key(KeyCode::X, KeyState::Press));
                }
                panic!("boom on {ev:?}");
            }
        }

        let mut chain = StageChain::new();
        chain.push(Box::new(RemapStage::new(KeyCode::CAPS_LOCK, KeyCode::ESC)));
        chain.push(Box::new(PanickingStage {
            emit_before_panic: true,
        }));
        chain.push(Box::new(RemapStage::new(KeyCode::ESC, KeyCode::TAB)));

        // Panicking stage's partial `X` emission is discarded; stage 1 output (`Esc`)
        // passes straight through faulted stage 2 into stage 3 (`Tab`).
        assert_eq!(
            run_event(&mut chain, key(KeyCode::CAPS_LOCK, KeyState::Press)),
            vec![key(KeyCode::TAB, KeyState::Press)]
        );
        assert_eq!(chain.faulted_count(), 1);
        assert_eq!(chain.is_faulted(1), Some(true));

        // Subsequent events continue bypassing the faulted stage cleanly.
        assert_eq!(
            run_event(&mut chain, key(KeyCode::CAPS_LOCK, KeyState::Release)),
            vec![key(KeyCode::TAB, KeyState::Release)]
        );
    }

    #[test]
    fn tick_and_deadline_isolate_panics_and_propagate_to_downstream() {
        use std::time::Duration;

        struct TimedStage {
            deadline: Option<Instant>,
            panic_on_tick: bool,
        }
        impl Stage for TimedStage {
            fn on_event(&mut self, ev: Event, cx: &mut StageCx) {
                cx.emit(ev);
            }
            fn next_deadline(&self) -> Option<Instant> {
                self.deadline
            }
            fn on_tick(&mut self, _now: Instant, cx: &mut StageCx) {
                self.deadline = None;
                if self.panic_on_tick {
                    panic!("tick boom");
                }
                cx.emit(key(KeyCode::CAPS_LOCK, KeyState::Press));
            }
        }

        let now = Instant::now();
        let t1 = now + Duration::from_millis(50);
        let t2 = now + Duration::from_millis(100);

        let mut chain = StageChain::new();
        chain.push(Box::new(TimedStage {
            deadline: Some(t1),
            panic_on_tick: true,
        }));
        chain.push(Box::new(TimedStage {
            deadline: Some(t2),
            panic_on_tick: false,
        }));
        chain.push(Box::new(RemapStage::new(KeyCode::CAPS_LOCK, KeyCode::ESC)));

        assert_eq!(chain.next_deadline(), Some(t1));

        let mut cx = StageCx::new();
        chain.on_tick(t2, &mut cx);
        // Stage 0 panicked and faulted; Stage 1 emitted CapsLock Press,
        // which flowed through Stage 2 -> Esc Press.
        assert_eq!(chain.is_faulted(0), Some(true));
        assert_eq!(cx.as_slice(), &[key(KeyCode::ESC, KeyState::Press)]);
        assert_eq!(chain.next_deadline(), None);
    }

    #[test]
    fn pointer_speed_stage_carries_remainders_symmetrically_and_resets_on_focus_change() {
        let handle = PointerFactorHandle::new(1.5);
        let mut chain = StageChain::new();
        chain.push(Box::new(PointerSpeedStage::with_handle(handle.clone())));

        // Factor 1.5 over 100 positive 1-count moves sums to exactly 150 on both axes.
        let mut total_x = 0i32;
        let mut total_y = 0i32;
        for _ in 0..100 {
            for ev in run_event(&mut chain, Event::PointerMotion { dx: 1, dy: 1 }) {
                if let Event::PointerMotion { dx, dy } = ev {
                    total_x += dx;
                    total_y += dy;
                }
            }
        }
        assert_eq!((total_x, total_y), (150, 150));

        // Negative directions mirror positive directions with zero directional bias.
        let mut neg_x = 0i32;
        let mut neg_y = 0i32;
        for _ in 0..100 {
            for ev in run_event(&mut chain, Event::PointerMotion { dx: -1, dy: -1 }) {
                if let Event::PointerMotion { dx, dy } = ev {
                    neg_x += dx;
                    neg_y += dy;
                }
            }
        }
        assert_eq!((neg_x, neg_y), (-150, -150));

        // Slow fractional motion (< 1.0) accumulates sub-count remainders instead of dropping them.
        handle.set(0.5);
        assert!(run_event(&mut chain, Event::PointerMotion { dx: 1, dy: 0 }).is_empty());
        assert_eq!(
            run_event(&mut chain, Event::PointerMotion { dx: 1, dy: 0 }),
            vec![Event::PointerMotion { dx: 1, dy: 0 }]
        );

        // Leave a 0.5 remainder on X and -0.5 on Y, then change focus: remainder must reset.
        assert!(run_event(&mut chain, Event::PointerMotion { dx: 1, dy: -1 }).is_empty());
        let mut cx = StageCx::new();
        chain.on_focus_change(FocusChange::Lost, &mut cx);
        assert!(cx.is_empty());
        // With fresh zero remainder at 0.5x, a single 1-count move does not emit 1.
        assert!(run_event(&mut chain, Event::PointerMotion { dx: 1, dy: -1 }).is_empty());

        // Wheel scroll, keys, and buttons pass through untouched regardless of factor.
        handle.set(3.0);
        let scroll = Event::Scroll {
            vertical: 120,
            horizontal: -60,
        };
        assert_eq!(run_event(&mut chain, scroll), vec![scroll]);
        let k = key(KeyCode::A, KeyState::Press);
        assert_eq!(run_event(&mut chain, k), vec![k]);
    }
}
