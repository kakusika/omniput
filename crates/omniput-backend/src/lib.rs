//! `omniput-backend`: synchronous, allocation-free capture and emit traits.
//!
//! # Threading and Ownership Model
//!
//! Per `tmtroot/architecture.tmt`, input capture and injection run synchronously
//! on **dedicated OS threads** (never inside an async runtime):
//!
//! - **Single-thread ownership (`!Send` allowed):** Neither [`CaptureBackend`]
//!   nor [`EmitBackend`] requires `Send` or `Sync`. Platform backends (e.g.,
//!   Windows `SetWindowsHookEx` message loops or Wayland `EventQueue`s) are
//!   often thread-affine and should be constructed directly inside their
//!   dedicated thread.
//! - **Hot-path rules:** Per-event callbacks inside
//!   [`CaptureSession::dispatch_raw`] and [`EmitBackend::emit`] must never
//!   allocate on the heap, wait on the network, block on locks, or log/persist
//!   which keys the user presses.
//! - **Edge monitoring while ungrabbed:** [`EdgeMonitor`] reports pointer
//!   entries on the border parts that lead to another PC ([`EdgeGate`], [`EdgeHit`]) while input focus is
//!   local, without grabbing input or emitting [`Event`] values. It is a
//!   separate trait from [`CaptureBackend`] because some configurations combine
//!   both roles on one backend (Wayland layer-shell, Windows hooks), whereas
//!   Linux `inputd` pairs an evdev [`CaptureBackend`] with a Wayland
//!   layer-shell [`EdgeMonitor`]. On unified backends, [`CaptureBackend::grab`]
//!   holds `&mut self` inside [`GrabGuard`], statically preventing concurrent
//!   edge monitoring during an active grab. While remotely controlled,
//!   [`EdgeMonitor::set_controlled_mode`] switches the monitor to watch outer
//!   return/hand-off edges (including injected motion on Windows and virtual
//!   pointer motion on Wayland), while [`EmitBackend::place_cursor`] places
//!   the cursor off the entry edge/strip so no time-based cooldown or
//!   latch-until-leave is needed.
//! - **Guaranteed grab release on drop:** [`CaptureBackend::grab`] returns a
//!   [`GrabGuard`] wrapping a [`CaptureSession`] that implements
//!   [`GrabRelease`]. Dropping [`GrabGuard`] unconditionally releases the
//!   exclusive grab — on normal return, on [`GuardVerdict::TriggerHome`], on
//!   I/O error, or during panic unwinding — and applies any return cursor hint
//!   supplied via [`CaptureSession::set_release_cursor_hint`].
//! - **Guard before stages:** [`run_guarded`] (and
//!   [`run_guarded_with_release_hint`]) structurally enforces that every
//!   raw [`Event`] passes through [`RawGuard::inspect_raw`] before any
//!   downstream remap stage or network sender sees it. If the Guard returns
//!   [`GuardVerdict::TriggerHome`], the triggering event is not forwarded, the
//!   loop exits immediately, and the [`GrabGuard`] is dropped.
//! - **Persistent virtual devices & cursor placement:** [`EmitBackend`]
//!   implementations must keep virtual keyboards/pointers alive across events,
//!   provide [`EmitBackend::place_cursor`] for placing the local cursor on
//!   the entry edge when remote control begins, and provide
//!   [`EmitBackend::release_all`] for focus loss, peer timeout, or OS
//!   privilege boundaries (such as Windows UIPI). [`EmitBackend`] strictly
//!   injects input and never performs blocking OS settings or screen-layout
//!   queries on the emit thread.
//! - **Dedicated pointer environment reader:** [`PointerEnvironmentReader`]
//!   separates OS pointer-settings and screen-layout reading onto its own
//!   dedicated thread, preferring platform change notifications (falling back
//!   to reader-local polling only where needed) and publishing
//!   [`PointerEnvironment`] snapshots to the core asynchronously so neither the
//!   emit nor capture hot paths ever block.

use std::convert::Infallible;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use omniput_proto::{Event, KeyCode, KeyState};

pub mod border;
pub use border::{DesktopRect, EdgeGate, arrival_point};
pub mod pointer_measure;
pub use pointer_measure::{
    ACCEL_FLAT_TOLERANCE, AccelVerdict, EmitSample, HyprlandDevicePointer, HyprlandPointerSettings,
    MEASURE_RING_CAPACITY, MIN_BUCKET_SAMPLES, OsPointerSettings, PointerEnvironment,
    PointerMeasureAnalyzer, PointerMeasureReport, PointerMeasureTap, PointerSpeedBucketStats,
    PosSample, SPEED_BUCKETS, ScreenOutput, SpeedBucketSpec, WindowsPointerSettings,
    bucket_index_for_speed, is_move_edge_clamped, is_outer_edge_at,
};

/// Screen edge along which a remote peer screen may be arranged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    /// Returns the opposite screen edge (`Left <-> Right`, `Top <-> Bottom`).
    #[must_use]
    pub const fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
            Self::Top => Self::Bottom,
            Self::Bottom => Self::Top,
        }
    }
}

/// Remote-control mode supplied to [`EdgeMonitor::set_controlled_mode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlledState {
    /// Local user controls this PC; ignore injected motion and monitor only
    /// configured outbound neighbor edges.
    Local,
    /// A remote controller is driving this PC. `entry_edge` identifies the
    /// local edge across which control entered (when entering via a screen
    /// edge); [`EmitBackend::place_cursor`] places the cursor inward off that
    /// edge so return-edge monitoring requires no cooldown or latch.
    Controlled { entry_edge: Option<Edge> },
}

/// The pointer reached a monitored [`EdgeGate`] while ungrabbed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EdgeHit {
    /// Border that the pointer reached.
    pub edge: Edge,
    /// Border pixel it reached, in this PC's desktop coordinates.
    pub x: i32,
    pub y: i32,
}

/// Reason an actively controlled PC detected that it cannot inject input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CannotInjectReason {
    /// Target foreground window has a higher integrity level than the daemon (e.g. Windows UIPI)
    /// or a secure desktop (e.g. UAC) is active.
    HigherIntegrityForeground,
    /// Target user session is locked or disconnected (e.g. Windows lock screen or RDP/console disconnect).
    TargetLocked,
    /// Target emit backend failed to inject input.
    EmitFailed,
}

/// Severity classification for backend errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorClass {
    /// Transient error (e.g. a single contention or temporary failure); callers
    /// should wait before retrying rather than spinning or terminating.
    Transient,
    /// Fatal backend failure (e.g. compositor connection lost, EOF, broken pipe,
    /// or dedicated OS hook thread exited); the daemon must shut down cleanly
    /// with a non-zero exit code.
    Fatal,
}

/// Classification support for backend error types.
pub trait BackendError: std::error::Error + Send + Sync + 'static {
    /// Classifies whether this error is [`ErrorClass::Fatal`] or [`ErrorClass::Transient`].
    fn classify(&self) -> ErrorClass;

    /// Returns `true` when [`Self::classify`] is [`ErrorClass::Fatal`].
    fn is_fatal(&self) -> bool {
        self.classify() == ErrorClass::Fatal
    }
}

impl BackendError for Infallible {
    fn classify(&self) -> ErrorClass {
        match *self {}
    }
}

/// Event surfaced while ungrabbed by [`EdgeMonitor::dispatch_idle`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum IdleEvent {
    /// Pointer entered a monitored screen edge.
    EdgeHit(EdgeHit),
    /// Non-suppressed local key transition observed while ungrabbed (e.g.
    /// Windows global hotkey detection). Backends that cannot observe
    /// ungrabbed keys (such as unprivileged Wayland layer-shell) never emit
    /// this variant.
    Key(Event),
    /// Physical local key transition suppressed while ungrabbed because its
    /// evdev [`KeyCode`] matched the active local-remap filter configured via
    /// [`EdgeMonitor::set_local_remap_keys`].
    LocalRemapKey { code: KeyCode, state: KeyState },
    /// This controlled PC detected that it cannot inject remote input.
    CannotInject(CannotInjectReason),
    /// The OS is about to suspend (`PBT_APMSUSPEND` on Windows).
    PowerSuspend,
    /// The OS resumed from suspend (`WM_POWERBROADCAST` resume on Windows).
    PowerResume,
    /// The user session is ending (`WM_ENDSESSION` on Windows) and the daemon
    /// should run its normal shutdown sequence before process termination.
    EndSession,
}

/// Synchronous screen-edge monitor used while input focus is local (ungrabbed).
///
/// Implementations watch configured screen edges without grabbing keyboard or
/// pointer input, reporting [`EdgeHit`] notifications so the core can decide
/// when to enter a grabbed [`CaptureBackend::grab`] session.
pub trait EdgeMonitor {
    type Error: BackendError;

    /// Replaces the set of monitored border parts.
    ///
    /// Passing an empty slice disables edge triggers until new gates are set.
    fn set_gates(&mut self, gates: &[EdgeGate]) -> Result<(), Self::Error>;

    /// Switches edge monitoring between [`ControlledState::Local`] and
    /// [`ControlledState::Controlled`].
    fn set_controlled_mode(&mut self, state: ControlledState) -> Result<(), Self::Error>;

    /// Clears any backend-local per-mode held key/button tracking (e.g. across
    /// suspend/resume transitions).
    fn clear_held_state(&mut self) {}

    /// Replaces the set of physical evdev [`KeyCode`]s to intercept and
    /// suppress locally while ungrabbed for local-PC key remapping.
    ///
    /// Passing an empty slice disables local key interception so all local keys
    /// pass straight through to the OS untouched. Backends that do not support
    /// selective local interception (such as unprivileged Wayland layer-shell)
    /// keep the default no-op implementation.
    fn set_local_remap_keys(&mut self, _keys: &[KeyCode]) -> Result<(), Self::Error> {
        Ok(())
    }

    /// Waits up to `timeout` for pointer entry on any monitored edge and
    /// synchronously invokes `on_hit` without per-event heap allocation.
    ///
    /// Returns `Ok(ControlFlow::Break(()))` if `on_hit` stopped early, or
    /// `Ok(ControlFlow::Continue(()))` when `timeout` elapsed or pending events
    /// finished without a break.
    fn dispatch_edges(
        &mut self,
        timeout: Option<Duration>,
        on_hit: &mut dyn FnMut(EdgeHit) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, Self::Error>;

    /// Waits up to `timeout` for monitored screen-edge hits and (on backends
    /// that support it) non-suppressed local key transitions while ungrabbed.
    ///
    /// Default implementation delegates to [`EdgeMonitor::dispatch_edges`].
    fn dispatch_idle(
        &mut self,
        timeout: Option<Duration>,
        on_event: &mut dyn FnMut(IdleEvent) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, Self::Error> {
        self.dispatch_edges(timeout, &mut |hit| on_event(IdleEvent::EdgeHit(hit)))
    }
}

/// Verdict returned by [`RawGuard::inspect_raw`] on each unremapped event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardVerdict {
    /// Event is not the emergency escape; forward it downstream.
    Pass,
    /// Emergency way-home gesture detected; abort capture and release grab immediately.
    TriggerHome,
}

/// Emergency escape detector evaluated on raw input before any remap stage.
pub trait RawGuard {
    /// Inspects a raw [`Event`] prior to any remapping.
    /// Must never block, allocate, or log key presses.
    fn inspect_raw(&mut self, event: Event) -> GuardVerdict;

    /// Periodic timer evaluation for time-based emergency gestures (such as a
    /// mouse two-button hold). Must never block, allocate, or log key presses.
    fn on_tick(&mut self, _now: Instant) -> GuardVerdict {
        GuardVerdict::Pass
    }

    /// Next deadline at which [`Self::on_tick`] should be evaluated, if any.
    fn next_deadline(&self) -> Option<Instant> {
        None
    }
}

/// Release hook for an active exclusive input grab.
pub trait GrabRelease {
    /// Releases the exclusive input grab.
    ///
    /// Called automatically by [`GrabGuard::drop`]. Implementations must be
    /// idempotent and must not panic.
    fn release(&mut self);
}

/// RAII guard owning an active input grab.
///
/// Dropping this guard always calls [`GrabRelease::release`].
#[must_use = "dropping a GrabGuard immediately releases the exclusive input grab"]
pub struct GrabGuard<R: GrabRelease> {
    inner: R,
}

impl<R: GrabRelease> GrabGuard<R> {
    /// Wraps an acquired grab session in an RAII release guard.
    pub fn new(inner: R) -> Self {
        Self { inner }
    }

    /// Provides mutable access to the underlying session while keeping the
    /// drop guard active.
    pub fn session_mut(&mut self) -> &mut R {
        &mut self.inner
    }
}

impl<R: GrabRelease> Drop for GrabGuard<R> {
    fn drop(&mut self) {
        self.inner.release();
    }
}

/// Cursor placement requested when releasing an active input grab.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ReleaseCursorHint {
    /// Place at the [`arrival_point`] for coming in through `edge` at `(x, y)`
    /// (normal screen-edge crossing return).
    Edge { edge: Edge, x: i32, y: i32 },
    /// Place at the center of the local monitor/output the cursor is on
    /// (emergency or automatic return).
    Center,
}

/// Active grabbed capture session owned by a dedicated capture thread.
pub trait CaptureSession: GrabRelease {
    type Error: BackendError;

    /// Waits up to `timeout` for OS input and synchronously passes each raw
    /// [`Event`] to `on_raw` without per-event heap allocation.
    fn dispatch_raw(
        &mut self,
        timeout: Option<Duration>,
        on_raw: &mut dyn FnMut(Event) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, Self::Error>;

    /// Overrides the local cursor placement hint used when this grab session
    /// releases.
    fn set_release_cursor_hint(&mut self, hint: ReleaseCursorHint);
}

/// Synchronous input capture backend.
pub trait CaptureBackend {
    type Error: BackendError;
    type Session<'a>: CaptureSession<Error = Self::Error>
    where
        Self: 'a;

    /// Acquires an exclusive input grab and returns a [`GrabGuard`] that
    /// guarantees release when dropped.
    fn grab(&mut self) -> Result<GrabGuard<Self::Session<'_>>, Self::Error>;

    /// Clears any pending edge-hit context before acquiring a non-edge-initiated
    /// grab (such as `omniput go` or a keyboard focus hotkey).
    fn clear_pending_edge_hit(&mut self) {}

    /// Attaches a cursor-position tap used only while a pointer-speed
    /// measurement is active (e.g. injected `WH_MOUSE_LL` coordinates on
    /// Windows). Backends that obtain cursor positions elsewhere keep the
    /// default no-op implementation.
    fn set_pointer_measure_tap(&mut self, _tap: Option<Arc<PointerMeasureTap>>) {}

    /// Attaches the sink that receives one [`GrabReport`] per released grab.
    /// Backends that cannot observe how the OS routes input during a grab
    /// keep the default no-op implementation.
    fn set_grab_report_sink(&mut self, _sink: Option<GrabReportSink>) {}
}

/// Where the seat's pointer or keyboard focus sits during a grab, as far as
/// the capture backend can observe it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrabFocus {
    /// The backend's own grab surface: input is routed to the grab.
    GrabSurface,
    /// One of the backend's edge-detection surfaces.
    EdgeStrip,
    /// No surface of this backend: another client receives the input.
    Elsewhere,
}

/// A change in how the OS routes input to an active grab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrabTransition {
    /// Pointer focus moved.
    PointerFocus(GrabFocus),
    /// Keyboard focus moved.
    KeyboardFocus(GrabFocus),
    /// The grab's pointer lock became active or inactive.
    PointerLock { active: bool },
}

/// Maximum number of transitions a [`GrabReport`] keeps; later ones are
/// counted in [`GrabReport::dropped_transitions`].
pub const MAX_GRAB_TRANSITIONS: usize = 16;

/// How the OS routed input over one grab, from acquisition to release.
///
/// Gathered without allocating, and delivered once, after the grab is
/// released, so it never touches the per-event path. It carries counts only,
/// never which key or button was pressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GrabReport {
    /// Time from acquisition to release.
    pub duration: Duration,
    /// Transitions in arrival order, each with its offset from acquisition.
    transitions: [(Duration, GrabTransition); MAX_GRAB_TRANSITIONS],
    transition_count: usize,
    /// Transitions that did not fit in the fixed-size log.
    pub dropped_transitions: u32,
    /// Button events received.
    pub buttons: u32,
    /// Button events received while pointer focus was not on the grab surface.
    pub buttons_off_grab_focus: u32,
    /// Relative motion events received.
    pub relative_motions: u32,
}

impl Default for GrabReport {
    fn default() -> Self {
        Self {
            duration: Duration::ZERO,
            transitions: [(
                Duration::ZERO,
                GrabTransition::PointerLock { active: false },
            ); MAX_GRAB_TRANSITIONS],
            transition_count: 0,
            dropped_transitions: 0,
            buttons: 0,
            buttons_off_grab_focus: 0,
            relative_motions: 0,
        }
    }
}

impl GrabReport {
    /// Appends a transition observed `at` after acquisition.
    pub fn record(&mut self, at: Duration, transition: GrabTransition) {
        if let Some(slot) = self.transitions.get_mut(self.transition_count) {
            *slot = (at, transition);
            self.transition_count += 1;
        } else {
            self.dropped_transitions = self.dropped_transitions.saturating_add(1);
        }
    }

    /// Transitions in arrival order, each with its offset from acquisition.
    #[must_use]
    pub fn transitions(&self) -> &[(Duration, GrabTransition)] {
        &self.transitions[..self.transition_count]
    }
}

/// Thread-safe callback that receives a [`GrabReport`] after each grab.
pub type GrabReportSink = Arc<dyn Fn(GrabReport) + Send + Sync>;

/// Non-hot-path alert emitted by an [`EmitBackend`] while remotely controlled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmitAlert {
    /// Input injection failed or was blocked by OS privilege boundaries.
    CannotInject {
        reason: CannotInjectReason,
        detail: String,
    },
}

/// Typematic key auto-repeat timing parameters for [`EmitBackend`]
/// implementations that require synthesized repeat (for example Windows
/// `SendInput`, which bypasses the kernel keyboard class driver's typematic
/// repeat).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyRepeat {
    /// Initial delay after a key press before the first repeat fires.
    pub delay: Duration,
    /// Interval between subsequent repeats after the initial delay.
    pub interval: Duration,
}

/// Thread-safe callback invoked by background non-hot-path emit monitors.
pub type EmitAlertSink = Arc<dyn Fn(EmitAlert) + Send + Sync>;

/// Synchronous input injection backend owned by a dedicated emit thread.
pub trait EmitBackend {
    type Error: BackendError;

    /// Places the local cursor at the [`arrival_point`] for coming in through
    /// `edge` at `(x, y)`, when remote control begins via a screen-edge crossing.
    fn place_cursor(&mut self, edge: Edge, x: i32, y: i32) -> Result<(), Self::Error>;

    /// Places the local cursor at the center of the current or primary monitor
    /// when remote control begins without a screen-edge crossing (for example
    /// via `omniput go`, the radial overlay, or a focus-switch hotkey).
    fn center_cursor(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }

    /// Injects a single [`Event`] synchronously without per-event allocation.
    fn emit(&mut self, event: Event) -> Result<(), Self::Error>;

    /// Releases all currently held keys and pointer buttons.
    fn release_all(&mut self) -> Result<(), Self::Error>;

    /// Attaches the pointer-measurement tap (used by backends that drive
    /// dedicated cursor-position sampling or observe resulting positions).
    fn set_pointer_measure_tap(&mut self, _tap: Option<Arc<PointerMeasureTap>>) {}

    /// Starts or stops backend-managed cursor-position sampling for an active
    /// pointer-speed measurement window.
    fn set_pointer_measuring(&mut self, _active: bool) {}

    /// Registers a callback for non-hot-path emit alerts (such as injection
    /// failures detected asynchronously).
    fn set_alert_sink(&mut self, _sink: Option<EmitAlertSink>) {}

    /// Notifies the emit backend whether this PC is currently remotely controlled.
    fn set_controlled_mode(&mut self, _controlled: bool) {}

    /// Returns typematic key auto-repeat parameters when the emit thread should
    /// synthesize repeats for held keys, or `None` when the OS/compositor
    /// handles repeat natively (the default).
    fn key_repeat(&self) -> Option<KeyRepeat> {
        None
    }

    /// Reports whether `code` is currently held by this backend.
    ///
    /// Used by the emit thread to stop synthesized repeat if the backend did
    /// not accept or no longer holds the key. Backends that do not track held
    /// keys keep the default (`true`).
    fn is_key_held(&self, _code: KeyCode) -> bool {
        true
    }
}

/// Thread-safe handle used to wake a blocked [`PointerEnvironmentReader`]
/// (for example on daemon shutdown).
pub trait EnvironmentReaderWaker: Send + Sync {
    /// Wakes the reader from [`PointerEnvironmentReader::wait_for_change`] so
    /// it can observe shutdown or re-check state.
    fn wake(&self);
}

/// Synchronous OS pointer-settings and screen-layout reader driven from a
/// dedicated background thread outside the input hot path.
///
/// Implementations may be `!Send` (such as a Win32 `HWND` message loop or a
/// Wayland `EventQueue`) and are constructed directly inside the reader thread.
pub trait PointerEnvironmentReader {
    type Error: BackendError;
    type Waker: EnvironmentReaderWaker + 'static;

    /// Returns a thread-safe waker capable of unblocking
    /// [`Self::wait_for_change`] on shutdown.
    fn waker(&self) -> Self::Waker;

    /// Synchronously reads the current OS pointer settings and screen outputs.
    fn read_environment(&mut self) -> PointerEnvironment;

    /// Blocks on platform change notifications (or a reader-local fallback
    /// timer) until the environment may have changed or shutdown is requested.
    ///
    /// Returns `Ok(ControlFlow::Continue(()))` to trigger another
    /// [`Self::read_environment`] snapshot, `Ok(ControlFlow::Break(()))` on
    /// clean shutdown, or `Err(err)` if the notification source failed.
    fn wait_for_change(&mut self) -> Result<ControlFlow<()>, Self::Error>;
}

#[derive(Default)]
struct StaticEnvWakeState {
    stopped: AtomicBool,
    lock: Mutex<bool>,
    cv: Condvar,
}

/// Waker for [`StaticPointerEnvironmentReader`].
#[derive(Clone)]
pub struct StaticEnvWaker(Arc<StaticEnvWakeState>);

impl EnvironmentReaderWaker for StaticEnvWaker {
    fn wake(&self) {
        self.0.stopped.store(true, Ordering::Release);
        let mut g = self.0.lock.lock().unwrap();
        *g = true;
        self.0.cv.notify_all();
    }
}

/// Static [`PointerEnvironmentReader`] that publishes a fixed
/// [`PointerEnvironment`] once and parks until woken on shutdown.
///
/// Useful for tests that do not exercise live OS pointer-settings changes.
pub struct StaticPointerEnvironmentReader {
    env: PointerEnvironment,
    wake: Arc<StaticEnvWakeState>,
}

impl Default for StaticPointerEnvironmentReader {
    fn default() -> Self {
        Self::new(PointerEnvironment::default())
    }
}

impl StaticPointerEnvironmentReader {
    /// Creates a static reader returning `env`.
    #[must_use]
    pub fn new(env: PointerEnvironment) -> Self {
        Self {
            env,
            wake: Arc::new(StaticEnvWakeState::default()),
        }
    }
}

impl PointerEnvironmentReader for StaticPointerEnvironmentReader {
    type Error = Infallible;
    type Waker = StaticEnvWaker;

    fn waker(&self) -> Self::Waker {
        StaticEnvWaker(Arc::clone(&self.wake))
    }

    fn read_environment(&mut self) -> PointerEnvironment {
        self.env.clone()
    }

    fn wait_for_change(&mut self) -> Result<ControlFlow<()>, Self::Error> {
        let mut g = self.wake.lock.lock().unwrap();
        while !*g && !self.wake.stopped.load(Ordering::Acquire) {
            g = self.wake.cv.wait(g).unwrap();
        }
        Ok(ControlFlow::Break(()))
    }
}

/// Control decision returned by `on_tick` / `on_event` inside
/// [`run_guarded_with_release_hint`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GrabControl {
    /// Keep the exclusive grab active.
    Continue,
    /// Release the grab using the backend's existing unlock hint (if any).
    Release,
    /// Release the grab and place the local cursor where it comes in through
    /// `edge` at `(x, y)`.
    ReleaseAt { edge: Edge, x: i32, y: i32 },
    /// Release the grab and place the local cursor at the center of the local
    /// monitor/output the cursor is on.
    ReleaseCenter,
}

/// Reason [`run_guarded`] exited and released the grab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    /// [`RawGuard`] detected the emergency way-home gesture.
    EmergencyHome,
    /// Downstream event handler or tick callback requested stop.
    Stopped,
}

/// Runs a synchronous capture loop with the [`RawGuard`] positioned strictly
/// before `on_event`, guaranteeing the [`GrabGuard`] is released on exit or panic.
pub fn run_guarded<B, G, F>(
    backend: &mut B,
    guard: &mut G,
    next_timeout: impl FnMut(Instant) -> Option<Duration>,
    mut on_tick: impl FnMut(Instant) -> ControlFlow<()>,
    mut on_event: F,
) -> Result<ExitReason, B::Error>
where
    B: CaptureBackend,
    G: RawGuard,
    F: FnMut(Event) -> ControlFlow<()>,
{
    run_guarded_with_release_hint(
        backend,
        guard,
        next_timeout,
        |now| match on_tick(now) {
            ControlFlow::Continue(()) => GrabControl::Continue,
            ControlFlow::Break(()) => GrabControl::Release,
        },
        |ev| match on_event(ev) {
            ControlFlow::Continue(()) => GrabControl::Continue,
            ControlFlow::Break(()) => GrabControl::Release,
        },
    )
}

/// Runs a synchronous capture loop with [`RawGuard`] strictly before `on_event`,
/// allowing `on_tick` and `on_event` to supply a [`GrabControl::ReleaseAt`]
/// cursor hint on the active [`CaptureSession`] immediately before [`GrabGuard`] drops.
pub fn run_guarded_with_release_hint<B, G, F>(
    backend: &mut B,
    guard: &mut G,
    mut next_timeout: impl FnMut(Instant) -> Option<Duration>,
    mut on_tick: impl FnMut(Instant) -> GrabControl,
    mut on_event: F,
) -> Result<ExitReason, B::Error>
where
    B: CaptureBackend,
    G: RawGuard,
    F: FnMut(Event) -> GrabControl,
{
    let mut grab = backend.grab()?;

    loop {
        let now = Instant::now();
        if matches!(guard.on_tick(now), GuardVerdict::TriggerHome) {
            grab.session_mut()
                .set_release_cursor_hint(ReleaseCursorHint::Center);
            return Ok(ExitReason::EmergencyHome);
        }

        let timeout = match (next_timeout(now), guard.next_deadline()) {
            (Some(a), Some(dl)) => Some(a.min(dl.saturating_duration_since(now))),
            (Some(a), None) => Some(a),
            (None, Some(dl)) => Some(dl.saturating_duration_since(now)),
            (None, None) => None,
        };
        let mut exit = None;
        let mut release_hint: Option<ReleaseCursorHint> = None;

        let flow = match grab
            .session_mut()
            .dispatch_raw(timeout, &mut |raw| match guard.inspect_raw(raw) {
                GuardVerdict::TriggerHome => {
                    release_hint = Some(ReleaseCursorHint::Center);
                    exit = Some(ExitReason::EmergencyHome);
                    ControlFlow::Break(())
                }
                GuardVerdict::Pass => match on_event(raw) {
                    GrabControl::Continue => ControlFlow::Continue(()),
                    GrabControl::Release => {
                        exit = Some(ExitReason::Stopped);
                        ControlFlow::Break(())
                    }
                    GrabControl::ReleaseAt { edge, x, y } => {
                        release_hint = Some(ReleaseCursorHint::Edge { edge, x, y });
                        exit = Some(ExitReason::Stopped);
                        ControlFlow::Break(())
                    }
                    GrabControl::ReleaseCenter => {
                        release_hint = Some(ReleaseCursorHint::Center);
                        exit = Some(ExitReason::Stopped);
                        ControlFlow::Break(())
                    }
                },
            }) {
            Ok(flow) => flow,
            Err(err) => {
                grab.session_mut()
                    .set_release_cursor_hint(ReleaseCursorHint::Center);
                return Err(err);
            }
        };

        if let Some(hint) = release_hint {
            grab.session_mut().set_release_cursor_hint(hint);
        }
        if let Some(reason) = exit {
            return Ok(reason);
        }
        if flow.is_break() {
            return Ok(ExitReason::Stopped);
        }
        let tick_now = Instant::now();
        if matches!(guard.on_tick(tick_now), GuardVerdict::TriggerHome) {
            grab.session_mut()
                .set_release_cursor_hint(ReleaseCursorHint::Center);
            return Ok(ExitReason::EmergencyHome);
        }
        match on_tick(tick_now) {
            GrabControl::Continue => {}
            GrabControl::Release => return Ok(ExitReason::Stopped),
            GrabControl::ReleaseAt { edge, x, y } => {
                grab.session_mut()
                    .set_release_cursor_hint(ReleaseCursorHint::Edge { edge, x, y });
                return Ok(ExitReason::Stopped);
            }
            GrabControl::ReleaseCenter => {
                grab.session_mut()
                    .set_release_cursor_hint(ReleaseCursorHint::Center);
                return Ok(ExitReason::Stopped);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omniput_proto::{KeyCode, KeyState};
    use std::cell::Cell;
    use std::convert::Infallible;
    use std::rc::Rc;

    #[test]
    fn grab_report_keeps_transitions_in_order_and_counts_overflow() {
        let mut report = GrabReport::default();
        let lock = GrabTransition::PointerLock { active: true };
        report.record(
            Duration::from_millis(1),
            GrabTransition::PointerFocus(GrabFocus::GrabSurface),
        );
        for i in 1..MAX_GRAB_TRANSITIONS + 2 {
            report.record(Duration::from_millis(i as u64 + 1), lock);
        }
        assert_eq!(report.transitions().len(), MAX_GRAB_TRANSITIONS);
        assert_eq!(
            report.transitions()[0],
            (
                Duration::from_millis(1),
                GrabTransition::PointerFocus(GrabFocus::GrabSurface)
            )
        );
        assert_eq!(report.dropped_transitions, 2);
    }

    struct MockBackend {
        events: Vec<Event>,
        grabbed: Rc<Cell<bool>>,
        release_count: Rc<Cell<usize>>,
        release_hint: Rc<Cell<Option<ReleaseCursorHint>>>,
    }

    struct MockSession<'a> {
        events: &'a [Event],
        cursor: usize,
        grabbed: Rc<Cell<bool>>,
        release_count: Rc<Cell<usize>>,
        release_hint: Rc<Cell<Option<ReleaseCursorHint>>>,
    }

    impl GrabRelease for MockSession<'_> {
        fn release(&mut self) {
            self.grabbed.set(false);
            self.release_count.set(self.release_count.get() + 1);
        }
    }

    impl CaptureSession for MockSession<'_> {
        type Error = Infallible;

        fn dispatch_raw(
            &mut self,
            _timeout: Option<Duration>,
            on_raw: &mut dyn FnMut(Event) -> ControlFlow<()>,
        ) -> Result<ControlFlow<()>, Self::Error> {
            while self.cursor < self.events.len() {
                let ev = self.events[self.cursor];
                self.cursor += 1;
                if on_raw(ev).is_break() {
                    return Ok(ControlFlow::Break(()));
                }
            }
            Ok(ControlFlow::Break(()))
        }

        fn set_release_cursor_hint(&mut self, hint: ReleaseCursorHint) {
            self.release_hint.set(Some(hint));
        }
    }

    impl CaptureBackend for MockBackend {
        type Error = Infallible;
        type Session<'a>
            = MockSession<'a>
        where
            Self: 'a;

        fn grab(&mut self) -> Result<GrabGuard<Self::Session<'_>>, Self::Error> {
            self.grabbed.set(true);
            Ok(GrabGuard::new(MockSession {
                events: &self.events,
                cursor: 0,
                grabbed: Rc::clone(&self.grabbed),
                release_count: Rc::clone(&self.release_count),
                release_hint: Rc::clone(&self.release_hint),
            }))
        }
    }

    struct HomeOnEscGuard;
    impl RawGuard for HomeOnEscGuard {
        fn inspect_raw(&mut self, event: Event) -> GuardVerdict {
            if matches!(
                event,
                Event::Key {
                    code: KeyCode::ESC,
                    state: KeyState::Press,
                }
            ) {
                GuardVerdict::TriggerHome
            } else {
                GuardVerdict::Pass
            }
        }
    }

    #[test]
    fn raw_guard_triggers_before_downstream_and_releases_grab_on_drop() {
        let grabbed = Rc::new(Cell::new(false));
        let release_count = Rc::new(Cell::new(0));
        let release_hint = Rc::new(Cell::new(None));

        let mut backend = MockBackend {
            events: vec![
                Event::Key {
                    code: KeyCode::A,
                    state: KeyState::Press,
                },
                Event::Key {
                    code: KeyCode::ESC,
                    state: KeyState::Press,
                },
                Event::Key {
                    code: KeyCode::B,
                    state: KeyState::Press,
                },
            ],
            grabbed: Rc::clone(&grabbed),
            release_count: Rc::clone(&release_count),
            release_hint: Rc::clone(&release_hint),
        };

        let mut forwarded = Vec::new();
        let mut guard = HomeOnEscGuard;
        let reason = run_guarded(
            &mut backend,
            &mut guard,
            |_| None,
            |_| ControlFlow::Continue(()),
            |ev| {
                assert!(grabbed.get(), "grab must remain active during dispatch");
                forwarded.push(ev);
                ControlFlow::Continue(())
            },
        )
        .unwrap();

        assert_eq!(reason, ExitReason::EmergencyHome);
        assert!(!grabbed.get());
        assert_eq!(release_count.get(), 1);
        assert_eq!(release_hint.get(), Some(ReleaseCursorHint::Center));
        // Only `A` passed through; `ESC` (trigger) and `B` (after trigger) were never forwarded.
        assert_eq!(
            forwarded,
            vec![Event::Key {
                code: KeyCode::A,
                state: KeyState::Press,
            }]
        );
    }

    #[test]
    fn grab_is_released_even_if_downstream_panics() {
        let grabbed = Rc::new(Cell::new(false));
        let release_count = Rc::new(Cell::new(0));

        let mut backend = MockBackend {
            events: vec![Event::Key {
                code: KeyCode::A,
                state: KeyState::Press,
            }],
            grabbed: Rc::clone(&grabbed),
            release_count: Rc::clone(&release_count),
            release_hint: Rc::new(Cell::new(None)),
        };

        let mut guard = HomeOnEscGuard;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = run_guarded(
                &mut backend,
                &mut guard,
                |_| None,
                |_| ControlFlow::Continue(()),
                |_| panic!("downstream panic"),
            );
        }));

        assert!(result.is_err());
        assert!(!grabbed.get());
        assert_eq!(release_count.get(), 1);
    }

    #[test]
    fn edge_monitor_triggers_grab_and_releases_before_monitoring_resumes() {
        struct UnifiedMock {
            gates: Vec<EdgeGate>,
            pending_hits: Vec<EdgeHit>,
            events: Vec<Event>,
            grabbed: Rc<Cell<bool>>,
            release_count: Rc<Cell<usize>>,
            release_hint: Rc<Cell<Option<ReleaseCursorHint>>>,
        }

        impl EdgeMonitor for UnifiedMock {
            type Error = Infallible;

            fn set_gates(&mut self, gates: &[EdgeGate]) -> Result<(), Self::Error> {
                self.gates = gates.to_vec();
                Ok(())
            }

            fn set_controlled_mode(&mut self, _state: ControlledState) -> Result<(), Self::Error> {
                Ok(())
            }

            fn dispatch_edges(
                &mut self,
                _timeout: Option<Duration>,
                on_hit: &mut dyn FnMut(EdgeHit) -> ControlFlow<()>,
            ) -> Result<ControlFlow<()>, Self::Error> {
                assert!(!self.grabbed.get(), "cannot monitor edges while grabbed");
                while let Some(hit) = self.pending_hits.pop() {
                    if self.gates.iter().any(|g| g.contains(hit.x, hit.y)) && on_hit(hit).is_break()
                    {
                        return Ok(ControlFlow::Break(()));
                    }
                }
                Ok(ControlFlow::Continue(()))
            }
        }

        impl CaptureBackend for UnifiedMock {
            type Error = Infallible;
            type Session<'a>
                = MockSession<'a>
            where
                Self: 'a;

            fn grab(&mut self) -> Result<GrabGuard<Self::Session<'_>>, Self::Error> {
                self.grabbed.set(true);
                Ok(GrabGuard::new(MockSession {
                    events: &self.events,
                    cursor: 0,
                    grabbed: Rc::clone(&self.grabbed),
                    release_count: Rc::clone(&self.release_count),
                    release_hint: Rc::clone(&self.release_hint),
                }))
            }
        }

        let grabbed = Rc::new(Cell::new(false));
        let release_count = Rc::new(Cell::new(0));
        let release_hint = Rc::new(Cell::new(None));
        let mut backend = UnifiedMock {
            gates: Vec::new(),
            pending_hits: vec![EdgeHit {
                edge: Edge::Right,
                x: 1919,
                y: 540,
            }],
            events: vec![Event::Key {
                code: KeyCode::ESC,
                state: KeyState::Press,
            }],
            grabbed: Rc::clone(&grabbed),
            release_count: Rc::clone(&release_count),
            release_hint: Rc::clone(&release_hint),
        };

        backend
            .set_gates(&[EdgeGate {
                edge: Edge::Right,
                x: 1919,
                y: 0,
                length: 1080,
            }])
            .unwrap();
        let mut hit = None;
        let flow = backend
            .dispatch_edges(Some(Duration::from_millis(10)), &mut |h| {
                hit = Some(h);
                ControlFlow::Break(())
            })
            .unwrap();
        assert!(flow.is_break());
        assert_eq!(hit.unwrap().edge, Edge::Right);

        let mut guard = HomeOnEscGuard;
        let reason = run_guarded(
            &mut backend,
            &mut guard,
            |_| None,
            |_| ControlFlow::Continue(()),
            |_| ControlFlow::Continue(()),
        )
        .unwrap();
        assert_eq!(reason, ExitReason::EmergencyHome);
        assert!(!grabbed.get());
        assert_eq!(release_count.get(), 1);
        assert_eq!(release_hint.get(), Some(ReleaseCursorHint::Center));

        // Resuming edge monitoring after GrabGuard drops succeeds cleanly.
        let flow = backend
            .dispatch_edges(Some(Duration::ZERO), &mut |_| ControlFlow::Continue(()))
            .unwrap();
        assert!(flow.is_continue());

        // ReleaseAt supplies the return cursor hint before GrabGuard drops.
        let mut tick_backend = MockBackend {
            events: Vec::new(),
            grabbed: Rc::clone(&grabbed),
            release_count: Rc::clone(&release_count),
            release_hint: Rc::new(Cell::new(None)),
        };
        let reason = run_guarded_with_release_hint(
            &mut tick_backend,
            &mut guard,
            |_| None,
            |_| GrabControl::ReleaseAt {
                edge: Edge::Left,
                x: 0,
                y: 270,
            },
            |_| GrabControl::Continue,
        )
        .unwrap();
        assert_eq!(reason, ExitReason::Stopped);
        assert!(!grabbed.get());
        assert_eq!(Edge::Left.opposite(), Edge::Right);
        assert_eq!(Edge::Top.opposite(), Edge::Bottom);
    }

    #[test]
    fn raw_guard_on_tick_triggers_emergency_home_with_center_hint() {
        struct TickGuard;
        impl RawGuard for TickGuard {
            fn inspect_raw(&mut self, _event: Event) -> GuardVerdict {
                GuardVerdict::Pass
            }

            fn on_tick(&mut self, _now: Instant) -> GuardVerdict {
                GuardVerdict::TriggerHome
            }

            fn next_deadline(&self) -> Option<Instant> {
                Some(Instant::now())
            }
        }

        let grabbed = Rc::new(Cell::new(false));
        let release_count = Rc::new(Cell::new(0));
        let release_hint = Rc::new(Cell::new(None));
        let mut backend = MockBackend {
            events: Vec::new(),
            grabbed: Rc::clone(&grabbed),
            release_count: Rc::clone(&release_count),
            release_hint: Rc::clone(&release_hint),
        };
        let mut guard = TickGuard;
        let reason = run_guarded_with_release_hint(
            &mut backend,
            &mut guard,
            |_| None,
            |_| GrabControl::Continue,
            |_| GrabControl::Continue,
        )
        .unwrap();
        assert_eq!(reason, ExitReason::EmergencyHome);
        assert!(!grabbed.get());
        assert_eq!(release_count.get(), 1);
        assert_eq!(release_hint.get(), Some(ReleaseCursorHint::Center));
    }

    #[test]
    fn emit_backend_defaults_disable_synthesized_repeat() {
        struct DefaultEmit;
        impl EmitBackend for DefaultEmit {
            type Error = Infallible;
            fn place_cursor(&mut self, _edge: Edge, _x: i32, _y: i32) -> Result<(), Self::Error> {
                Ok(())
            }
            fn emit(&mut self, _event: Event) -> Result<(), Self::Error> {
                Ok(())
            }
            fn release_all(&mut self) -> Result<(), Self::Error> {
                Ok(())
            }
        }
        let emit = DefaultEmit;
        assert_eq!(emit.key_repeat(), None);
        assert!(emit.is_key_held(KeyCode::A));
    }
}
