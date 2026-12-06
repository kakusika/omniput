//! Synchronous Windows capture backend (`EdgeMonitor` + `CaptureBackend`).
//!
//! Spawns:
//! - One dedicated OS thread (`omniput-win-capture`) running a Win32 message loop
//!   that owns `WH_KEYBOARD_LL` and `WH_MOUSE_LL` (suppressing local input when
//!   grabbed, swallowing physical mouse moves to park the cursor without
//!   `ClipCursor`, distinguishing physical from injected events while
//!   controlled, and copying events into a lock-free SPSC ring buffer without
//!   blocking or allocating) plus Raw Input (`RIDEV_INPUTSINK`) for
//!   unaccelerated relative mouse deltas (`WM_INPUT`) and a 1×1 topmost layered
//!   tool window (`SetCursor(NULL)` on `WM_SETCURSOR`) to hide the parked cursor.
//! - One dedicated non-hot-path thread (`omniput-win-fg`) owning a
//!   `SetWinEventHook(EVENT_SYSTEM_FOREGROUND)` hook and checking the foreground
//!   process token's integrity level at control grant and on focus changes.

use std::cell::Cell;
use std::ops::ControlFlow;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use omniput_backend::{
    CannotInjectReason, CaptureBackend, CaptureSession, ControlledState, Edge, EdgeHit,
    EdgeMonitor, GrabGuard, GrabRelease, IdleEvent, PointerMeasureTap, ReleaseCursorHint,
};
use omniput_proto::{ButtonCode, Event, KeyCode, KeyState};

use crate::error::WindowsError;
use crate::geometry::{
    EdgeTracker, MonitorRect, confinement_origin, inward_nudge_for_edge, inward_nudge_point,
    monitor_center_for_point,
};
use crate::ring::{HookEventRing, RawHookEvent};
use crate::scancode::ll_hook_to_evdev;
use crate::state::{
    AbsoluteMotionTracker, CaptureThreadHealth, EvdevBitset, HookLossState, InputDesktopState,
    SessionDesktopEvent, SessionDesktopState, ThreadExitReason, UngrabbedKeyDecision,
    format_panic_payload,
};
use crate::sys::{
    self, CaptureEventSink, ForegroundEventSink, ForegroundThreadHandle, WM_APP_FG_CHECK,
    WM_APP_FG_QUIT, WM_APP_GRAB, WM_APP_QUIT, WM_APP_REINSTALL_HOOKS, WM_APP_RELEASE, WinEvent,
    WindowHandle,
};

/// Optional callback invoked off the hot path when an optional Windows
/// notification hook degrades.
pub type CaptureWarnLogger = Arc<dyn Fn(&str) + Send + Sync>;

const DEFAULT_UNLOCK_NUDGE_PX: i32 = 8;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(2);
const COMMAND_TIMEOUT_MS: u64 = 2_000;
const FG_CHECK_TIMEOUT: Duration = Duration::from_millis(50);
const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

fn join_thread_bounded(handle: JoinHandle<()>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let mut step = Duration::from_micros(50);
    while !handle.is_finished() {
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        std::thread::sleep((deadline - now).min(step));
        step = (step * 2).min(Duration::from_millis(5));
    }
    let _ = handle.join();
}

/// Configuration for [`WindowsCaptureBackend`].
#[derive(Debug, Clone, Copy)]
pub struct WindowsCaptureConfig {
    /// Distance in physical pixels nudged inward on grab release (`SetCursorPos`).
    pub unlock_nudge_px: i32,
    /// When `true`, observe (never suppress, never log) local key transitions
    /// while ungrabbed so [`EdgeMonitor::dispatch_idle`] can drive global hotkeys.
    pub observe_ungrabbed_keys: bool,
}

impl Default for WindowsCaptureConfig {
    fn default() -> Self {
        Self {
            unlock_nudge_px: DEFAULT_UNLOCK_NUDGE_PX,
            observe_ungrabbed_keys: false,
        }
    }
}

struct SharedCaptureState {
    ring: HookEventRing,
    wake_event: WinEvent,
    ack_event: WinEvent,
    fg_ack_event: WinEvent,
    start: Instant,

    hook_state: HookLossState,
    controlled: AtomicBool,
    observe_ungrabbed_keys: AtomicBool,
    thread_health: CaptureThreadHealth,
    fg_thread_exited: AtomicBool,
    local_takeover_reported: AtomicBool,
    higher_il_detected: AtomicBool,
    power_suspend_pending: AtomicBool,
    power_resume_pending: AtomicBool,
    session_state: Mutex<SessionDesktopState>,
    session_locked: AtomicBool,
    desktop_unavailable: AtomicBool,
    session_unavailable_pending: AtomicBool,
    session_cannot_inject_reason: AtomicU8,
    session_restored_pending: AtomicBool,
    reinstall_tracker_reset: AtomicBool,
    end_session_pending: AtomicBool,
    window_handle: OnceLock<WindowHandle>,
    warn_logger: Option<CaptureWarnLogger>,

    cmd_x: AtomicI32,
    cmd_y: AtomicI32,
    cmd_has_nudge: AtomicBool,
    cmd_ok: AtomicBool,
    release_fence_pushed: AtomicBool,
    abs_span_w: AtomicI32,
    abs_span_h: AtomicI32,

    abs_tracker: ThreadUnsafeCellGuard,
    measure_tap: OnceLock<Arc<PointerMeasureTap>>,
}

/// Safe single-thread-accessed wrapper around [`AbsoluteMotionTracker`] used
/// exclusively inside `WM_INPUT` on the hook thread (`Mutex::try_lock` never
/// blocks because only the hook thread touches it).
struct ThreadUnsafeCellGuard(Mutex<AbsoluteMotionTracker>);

impl ThreadUnsafeCellGuard {
    fn new() -> Self {
        Self(Mutex::new(AbsoluteMotionTracker::new()))
    }

    fn reset(&self) {
        if let Ok(mut g) = self.0.try_lock() {
            g.reset();
        }
    }

    fn push_abs(&self, ax: i32, ay: i32, w: i32, h: i32) -> (i32, i32) {
        match self.0.try_lock() {
            Ok(mut g) => g.push_absolute(ax, ay, w, h),
            Err(_) => (0, 0),
        }
    }
}

impl SharedCaptureState {
    fn elapsed_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    fn push_and_wake(&self, ev: RawHookEvent) {
        if let Ok(became_non_empty) = self.ring.push(ev)
            && became_non_empty
        {
            self.wake_event.signal();
        }
    }

    fn emit_warning(&self, msg: &str) {
        if let Some(logger) = &self.warn_logger {
            logger(msg);
        }
    }

    fn check_thread_health(&self) -> Result<(), WindowsError> {
        self.thread_health.check_health()
    }

    fn sync_session_atomics(&self, st: &SessionDesktopState) {
        self.session_locked
            .store(st.session_locked, Ordering::Release);
        self.desktop_unavailable
            .store(!st.is_desktop_available(), Ordering::Release);
    }

    fn apply_session_event(&self, ev: SessionDesktopEvent) {
        let actions = {
            let mut st = self
                .session_state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let actions = st.on_event(ev);
            self.sync_session_atomics(&st);
            actions
        };
        if actions.clear_held_state {
            self.hook_state.ungrabbed_vks.clear();
            self.hook_state.local_remap.clear_suppressed();
        }
        if actions.trigger_shutdown {
            self.end_session_pending.store(true, Ordering::Release);
            self.wake_event.signal();
        }
        if actions.release_grab_centered {
            self.session_unavailable_pending
                .store(true, Ordering::Release);
            self.wake_event.signal();
        }
        if let Some(reason) = actions.notify_cannot_inject {
            let code = match reason {
                CannotInjectReason::TargetLocked => 2,
                CannotInjectReason::HigherIntegrityForeground | CannotInjectReason::EmitFailed => 1,
            };
            self.session_cannot_inject_reason
                .store(code, Ordering::Release);
            self.wake_event.signal();
        }
        if actions.verify_hooks {
            self.session_restored_pending.store(true, Ordering::Release);
            self.reinstall_tracker_reset.store(true, Ordering::Release);
            self.hook_state.request_reinstall();
            if let Some(win) = self.window_handle.get() {
                let _ = win.post_command(WM_APP_REINSTALL_HOOKS);
            }
            self.wake_event.signal();
        }
    }

    fn set_session_grabbed(&self, grabbed: bool) {
        let mut st = self
            .session_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        st.grabbed = grabbed;
        self.sync_session_atomics(&st);
    }

    fn set_session_controlled(&self, controlled: bool) {
        let mut st = self
            .session_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        st.controlled = controlled;
        self.sync_session_atomics(&st);
    }
}

impl ForegroundEventSink for SharedCaptureState {
    fn is_controlled(&self) -> bool {
        self.controlled.load(Ordering::Acquire)
    }

    fn is_session_locked(&self) -> bool {
        self.session_locked.load(Ordering::Acquire)
    }

    fn on_higher_integrity_foreground(&self) {
        self.higher_il_detected.store(true, Ordering::Release);
        self.wake_event.signal();
    }

    fn on_desktop_state_changed(&self, state: InputDesktopState) {
        self.apply_session_event(SessionDesktopEvent::DesktopSwitched(state));
    }

    fn ack_foreground_check(&self) {
        self.fg_ack_event.signal();
    }

    fn warn(&self, msg: &str) {
        self.emit_warning(msg);
    }
}

impl CaptureEventSink for SharedCaptureState {
    fn on_ll_key(&self, scan: u32, flags: u32, vk: u32, pressed: bool) -> bool {
        self.hook_state.record_kbd_hook(self.elapsed_ms());

        if !self.hook_state.grabbed.load(Ordering::Acquire) {
            match self.hook_state.evaluate_ungrabbed_key(
                false,
                self.controlled.load(Ordering::Acquire),
                self.observe_ungrabbed_keys.load(Ordering::Acquire),
                scan,
                flags,
                vk,
                pressed,
                &self.local_takeover_reported,
            ) {
                UngrabbedKeyDecision::PassThrough => return false,
                UngrabbedKeyDecision::PassThroughLocalTakeover => {
                    self.push_and_wake(RawHookEvent::LocalTakeover);
                    return false;
                }
                UngrabbedKeyDecision::Observe { local_takeover } => {
                    if local_takeover {
                        self.push_and_wake(RawHookEvent::LocalTakeover);
                    }
                    self.push_and_wake(RawHookEvent::Key {
                        scan,
                        flags,
                        vk,
                        pressed,
                    });
                    return false;
                }
                UngrabbedKeyDecision::SuppressLocalRemap { code, state } => {
                    self.push_and_wake(RawHookEvent::LocalRemapKey { code, state });
                    return true;
                }
            }
        }
        if !pressed && self.hook_state.ungrabbed_vks.remove(vk) {
            // Key was pressed locally before the grab began; let its release
            // reach local Windows so modifiers do not stick locally.
            return false;
        }
        self.push_and_wake(RawHookEvent::Key {
            scan,
            flags,
            vk,
            pressed,
        });
        true
    }

    fn on_ll_mouse_move(&self, x: i32, y: i32, injected: bool) -> bool {
        if !injected {
            self.hook_state.record_mouse_hook(self.elapsed_ms());
        }

        if self.hook_state.grabbed.load(Ordering::Acquire) {
            // While grabbed, motion deltas come from Raw Input (WM_INPUT), and
            // WH_MOUSE_LL swallows physical pointer movement so the cursor stays
            // parked on our 1x1 window without global ClipCursor state.
            return !injected;
        }
        if !injected
            && self.controlled.load(Ordering::Acquire)
            && !self.local_takeover_reported.swap(true, Ordering::AcqRel)
        {
            self.push_and_wake(RawHookEvent::LocalTakeover);
        }
        if !injected || self.controlled.load(Ordering::Acquire) {
            if injected
                && let Some(tap) = self.measure_tap.get()
                && tap.is_active()
            {
                tap.push_position(x, y);
            }
            self.push_and_wake(RawHookEvent::MouseMove { x, y });
        }
        false
    }

    fn on_ll_mouse_button(&self, button: ButtonCode, pressed: bool) -> bool {
        self.hook_state.record_mouse_hook(self.elapsed_ms());

        if !self.hook_state.grabbed.load(Ordering::Acquire) {
            if self.controlled.load(Ordering::Acquire)
                && !self.local_takeover_reported.swap(true, Ordering::AcqRel)
            {
                self.push_and_wake(RawHookEvent::LocalTakeover);
            }
            return false;
        }
        self.push_and_wake(RawHookEvent::MouseButton {
            button,
            state: if pressed {
                KeyState::Press
            } else {
                KeyState::Release
            },
        });
        true
    }

    fn on_ll_mouse_wheel(&self, vertical: i32, horizontal: i32) -> bool {
        self.hook_state.record_mouse_hook(self.elapsed_ms());

        if !self.hook_state.grabbed.load(Ordering::Acquire) {
            if self.controlled.load(Ordering::Acquire)
                && !self.local_takeover_reported.swap(true, Ordering::AcqRel)
            {
                self.push_and_wake(RawHookEvent::LocalTakeover);
            }
            return false;
        }
        if vertical != 0 || horizontal != 0 {
            self.push_and_wake(RawHookEvent::MouseWheel {
                vertical,
                horizontal,
            });
        }
        true
    }

    fn on_raw_mouse(&self, hdevice_nonzero: bool, is_absolute: bool, dx: i32, dy: i32) {
        if self
            .hook_state
            .on_raw_mouse(hdevice_nonzero, self.elapsed_ms())
        {
            self.push_and_wake(RawHookEvent::HookLost);
        }

        if !hdevice_nonzero || !self.hook_state.grabbed.load(Ordering::Acquire) {
            return;
        }

        let (rdx, rdy) = if is_absolute {
            let w = self.abs_span_w.load(Ordering::Relaxed);
            let h = self.abs_span_h.load(Ordering::Relaxed);
            self.abs_tracker.push_abs(dx, dy, w, h)
        } else {
            (dx, dy)
        };

        if rdx != 0 || rdy != 0 {
            self.push_and_wake(RawHookEvent::RawMotion { dx: rdx, dy: rdy });
        }
    }

    fn on_raw_keyboard(&self, hdevice_nonzero: bool) {
        if self
            .hook_state
            .on_raw_keyboard(hdevice_nonzero, self.elapsed_ms())
        {
            self.push_and_wake(RawHookEvent::HookLost);
        }
    }

    fn on_display_changed(&self) {
        self.push_and_wake(RawHookEvent::DisplayChanged);
    }

    fn is_grabbed(&self) -> bool {
        self.hook_state.grabbed.load(Ordering::Acquire)
    }

    fn is_controlled(&self) -> bool {
        self.controlled.load(Ordering::Acquire)
    }

    fn take_grab_request(&self) -> (i32, i32) {
        self.abs_tracker.reset();
        // Mark grabbed before ShowWindow/SetWindowPos so synchronous WM_SETCURSOR sees it.
        self.hook_state.begin_grab(self.elapsed_ms());
        (
            self.cmd_x.load(Ordering::Acquire),
            self.cmd_y.load(Ordering::Acquire),
        )
    }

    fn take_release_request(&self) -> Option<(i32, i32)> {
        self.hook_state.end_grab();
        self.abs_tracker.reset();
        let fence_ok = self.ring.push(RawHookEvent::ReleaseFence).is_ok();
        self.release_fence_pushed.store(fence_ok, Ordering::Release);
        if self.cmd_has_nudge.load(Ordering::Acquire) {
            Some((
                self.cmd_x.load(Ordering::Acquire),
                self.cmd_y.load(Ordering::Acquire),
            ))
        } else {
            None
        }
    }

    fn complete_command(&self, ok: bool) {
        if !ok {
            self.hook_state.end_grab();
        }
        self.cmd_ok.store(ok, Ordering::Release);
        self.ack_event.signal();
    }

    fn take_hook_reinstall_needed(&self) -> bool {
        self.hook_state.take_reinstall_needed()
    }

    fn request_hook_reinstall(&self) {
        self.hook_state.request_reinstall();
    }

    fn on_hooks_reinstalled(&self) {
        self.hook_state.on_hooks_reinstalled(self.elapsed_ms());
    }

    fn on_power_suspend(&self) {
        self.hook_state.ungrabbed_vks.clear();
        self.hook_state.local_remap.clear_suppressed();
        self.power_suspend_pending.store(true, Ordering::Release);
        self.wake_event.signal();
    }

    fn on_power_resume(&self) {
        self.hook_state.ungrabbed_vks.clear();
        self.hook_state.local_remap.clear_suppressed();
        self.power_resume_pending.store(true, Ordering::Release);
        self.wake_event.signal();
    }

    fn on_session_lock_or_disconnect(&self) {
        self.apply_session_event(SessionDesktopEvent::SessionLocked);
    }

    fn on_session_unlock_or_connect(&self) {
        self.apply_session_event(SessionDesktopEvent::SessionUnlocked);
    }

    fn on_end_session(&self) {
        self.apply_session_event(SessionDesktopEvent::EndSession);
    }

    fn is_desktop_unavailable(&self) -> bool {
        self.desktop_unavailable.load(Ordering::Acquire)
    }

    fn take_reinstall_tracker_reset(&self) -> bool {
        self.reinstall_tracker_reset.swap(false, Ordering::AcqRel)
    }

    fn set_fatal_reinstall_error(&self, attempts: u32, err: std::io::Error) {
        self.thread_health
            .record_exit(ThreadExitReason::HookReinstall {
                attempts,
                raw_os_error: err.raw_os_error(),
                message: err.to_string(),
            });
        self.wake_event.signal();
        self.ack_event.signal();
    }

    fn warn(&self, msg: &str) {
        self.emit_warning(msg);
    }
}

/// Synchronous Windows capture backend implementing [`EdgeMonitor`] and
/// [`CaptureBackend`].
///
/// `!Send` / `!Sync` by design (per `omniput-backend`'s single-thread
/// ownership model) while internally owning a dedicated Win32 message-loop
/// thread so low-level hooks never stall on downstream callbacks.
pub struct WindowsCaptureBackend {
    config: WindowsCaptureConfig,
    shared: Arc<SharedCaptureState>,
    window: WindowHandle,
    thread: Option<JoinHandle<()>>,
    fg_thread_handle: Option<ForegroundThreadHandle>,
    fg_thread: Option<JoinHandle<()>>,
    monitors: Vec<MonitorRect>,
    edge_tracker: EdgeTracker,
    park_origin: (i32, i32),
    release_hint: Option<ReleaseCursorHint>,
    held_captured_keys: EvdevBitset,
    held_ungrabbed_keys: EvdevBitset,
    _not_send: std::marker::PhantomData<Cell<()>>,
}

struct StartupSignalGuard<T> {
    res_slot: Arc<Mutex<Option<Result<T, WindowsError>>>>,
    ev: Arc<WinEvent>,
    signaled: bool,
}

impl<T> StartupSignalGuard<T> {
    fn signal_with(&mut self, res: Result<T, WindowsError>) {
        if !self.signaled {
            self.signaled = true;
            if let Ok(mut guard) = self.res_slot.lock() {
                *guard = Some(res);
            }
            self.ev.signal();
        }
    }
}

impl<T> Drop for StartupSignalGuard<T> {
    fn drop(&mut self) {
        if !self.signaled {
            if let Ok(mut guard) = self.res_slot.lock()
                && guard.is_none()
            {
                *guard = Some(Err(WindowsError::UnexpectedMessageLoopExit {
                    reason: "thread exited before signaling startup readiness".to_owned(),
                }));
            }
            self.ev.signal();
        }
    }
}

impl WindowsCaptureBackend {
    /// Spawns the dedicated Win32 hook/Raw-Input thread and the non-hot-path
    /// foreground-integrity monitor thread, registers hooks and Raw Input sinks,
    /// and enumerates current monitors.
    pub fn connect(config: WindowsCaptureConfig) -> Result<Self, WindowsError> {
        Self::connect_with_logger(config, None)
    }

    /// Same as [`Self::connect`], with an optional diagnostic warning callback
    /// used when optional notifications (session/desktop/power hooks) degrade.
    pub fn connect_with_logger(
        config: WindowsCaptureConfig,
        warn_logger: Option<CaptureWarnLogger>,
    ) -> Result<Self, WindowsError> {
        sys::enable_per_monitor_dpi();

        let shared = Arc::new(SharedCaptureState {
            ring: HookEventRing::new(),
            wake_event: WinEvent::new_auto_reset()?,
            ack_event: WinEvent::new_auto_reset()?,
            fg_ack_event: WinEvent::new_auto_reset()?,
            start: Instant::now(),
            hook_state: HookLossState::new(0),
            controlled: AtomicBool::new(false),
            observe_ungrabbed_keys: AtomicBool::new(config.observe_ungrabbed_keys),
            thread_health: CaptureThreadHealth::new(),
            fg_thread_exited: AtomicBool::new(false),
            local_takeover_reported: AtomicBool::new(false),
            higher_il_detected: AtomicBool::new(false),
            power_suspend_pending: AtomicBool::new(false),
            power_resume_pending: AtomicBool::new(false),
            session_state: Mutex::new(SessionDesktopState::new()),
            session_locked: AtomicBool::new(false),
            desktop_unavailable: AtomicBool::new(false),
            session_unavailable_pending: AtomicBool::new(false),
            session_cannot_inject_reason: AtomicU8::new(0),
            session_restored_pending: AtomicBool::new(false),
            reinstall_tracker_reset: AtomicBool::new(false),
            end_session_pending: AtomicBool::new(false),
            window_handle: OnceLock::new(),
            warn_logger,
            cmd_x: AtomicI32::new(0),
            cmd_y: AtomicI32::new(0),
            cmd_has_nudge: AtomicBool::new(false),
            cmd_ok: AtomicBool::new(false),
            release_fence_pushed: AtomicBool::new(false),
            abs_span_w: AtomicI32::new(1920),
            abs_span_h: AtomicI32::new(1080),
            abs_tracker: ThreadUnsafeCellGuard::new(),
            measure_tap: OnceLock::new(),
        });

        let mut monitors = Vec::with_capacity(8);
        sys::enumerate_monitors(&mut monitors)?;
        Self::update_abs_span(&shared, &monitors);

        let startup_event = Arc::new(WinEvent::new_auto_reset()?);
        let startup_res = Arc::new(Mutex::new(None));

        let thread_shared = Arc::clone(&shared);
        let thread_startup_ev = Arc::clone(&startup_event);
        let thread_startup_res = Arc::clone(&startup_res);

        let handle = std::thread::Builder::new()
            .name("omniput-win-capture".to_owned())
            .spawn(move || {
                let mut startup_guard = StartupSignalGuard {
                    res_slot: Arc::clone(&thread_startup_res),
                    ev: Arc::clone(&thread_startup_ev),
                    signaled: false,
                };
                let sink: Arc<dyn CaptureEventSink> = Arc::clone(&thread_shared) as _;
                let run_res = catch_unwind(AssertUnwindSafe(|| {
                    sys::run_capture_message_loop(sink, |res| {
                        startup_guard.signal_with(res);
                    })
                }));
                match run_res {
                    Ok(loop_res) => {
                        thread_shared.thread_health.record_loop_result(loop_res);
                    }
                    Err(payload) => {
                        let detail = format_panic_payload(payload.as_ref());
                        thread_shared.emit_warning(&format!(
                            "omniput-backend-windows: capture thread `omniput-win-capture` panicked: {detail}"
                        ));
                        startup_guard.signal_with(Err(WindowsError::ThreadPanicked {
                            thread: "omniput-win-capture",
                            detail: detail.clone(),
                        }));
                        thread_shared.thread_health.record_exit(
                            ThreadExitReason::Panicked {
                                thread: "omniput-win-capture",
                                detail,
                            },
                        );
                    }
                }
                thread_shared.wake_event.signal();
                thread_shared.ack_event.signal();
            })?;

        let _ = startup_event.wait(None);
        let window = match startup_res.lock().ok().and_then(|mut g| g.take()) {
            Some(Ok(hwnd)) => hwnd,
            Some(Err(err)) => {
                join_thread_bounded(handle, SHUTDOWN_JOIN_TIMEOUT);
                return Err(err);
            }
            None => {
                join_thread_bounded(handle, SHUTDOWN_JOIN_TIMEOUT);
                shared.check_thread_health()?;
                return Err(WindowsError::UnexpectedMessageLoopExit {
                    reason: "capture startup completed without window handle".to_owned(),
                });
            }
        };
        let _ = shared.window_handle.set(window);

        let fg_startup_event = Arc::new(WinEvent::new_auto_reset()?);
        let fg_startup_res = Arc::new(Mutex::new(None));
        let fg_shared = Arc::clone(&shared);
        let fg_ev = Arc::clone(&fg_startup_event);
        let fg_res = Arc::clone(&fg_startup_res);

        let (fg_thread_handle, fg_thread) = match std::thread::Builder::new()
            .name("omniput-win-fg".to_owned())
            .spawn(move || {
                let mut startup_guard = StartupSignalGuard {
                    res_slot: Arc::clone(&fg_res),
                    ev: Arc::clone(&fg_ev),
                    signaled: false,
                };
                let sink: Arc<dyn ForegroundEventSink> = Arc::clone(&fg_shared) as _;
                let run_res = catch_unwind(AssertUnwindSafe(|| {
                    sys::run_foreground_monitor_loop(sink, |res| {
                        startup_guard.signal_with(res);
                    })
                }));
                match run_res {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        fg_shared.emit_warning(&format!(
                            "omniput-backend-windows: warning: foreground monitor thread exited ({err}); foreground/desktop notifications degraded"
                        ));
                    }
                    Err(payload) => {
                        let detail = format_panic_payload(payload.as_ref());
                        fg_shared.emit_warning(&format!(
                            "omniput-backend-windows: warning: foreground monitor thread panicked ({detail}); foreground/desktop notifications degraded"
                        ));
                        startup_guard.signal_with(Err(WindowsError::ThreadPanicked {
                            thread: "omniput-win-fg",
                            detail,
                        }));
                    }
                }
                fg_shared.fg_thread_exited.store(true, Ordering::Release);
                fg_shared.fg_ack_event.signal();
            }) {
            Ok(fg_handle) => {
                let _ = fg_startup_event.wait(Some(COMMAND_TIMEOUT));
                match fg_startup_res.lock().ok().and_then(|mut g| g.take()) {
                    Some(Ok(h)) => (Some(h), Some(fg_handle)),
                    Some(Err(err)) => {
                        shared.emit_warning(&format!(
                            "omniput-backend-windows: warning: foreground monitor startup failed ({err}); foreground/desktop notifications degraded"
                        ));
                        join_thread_bounded(fg_handle, FG_CHECK_TIMEOUT);
                        (None, None)
                    }
                    None => {
                        shared.emit_warning(
                            "omniput-backend-windows: warning: foreground monitor startup timed out; foreground/desktop notifications degraded",
                        );
                        (None, Some(fg_handle))
                    }
                }
            }
            Err(err) => {
                shared.emit_warning(&format!(
                    "omniput-backend-windows: warning: failed to spawn foreground monitor thread ({err}); foreground/desktop notifications degraded"
                ));
                shared.fg_thread_exited.store(true, Ordering::Release);
                (None, None)
            }
        };

        Ok(Self {
            config,
            shared,
            window,
            thread: Some(handle),
            fg_thread_handle,
            fg_thread,
            monitors,
            edge_tracker: EdgeTracker::new(),
            park_origin: (0, 0),
            release_hint: None,
            held_captured_keys: EvdevBitset::new(),
            held_ungrabbed_keys: EvdevBitset::new(),
            _not_send: std::marker::PhantomData,
        })
    }

    /// Enables or disables ungrabbed local key observation for global hotkeys.
    pub fn set_observe_ungrabbed_keys(&self, enabled: bool) {
        self.shared
            .observe_ungrabbed_keys
            .store(enabled, Ordering::Release);
    }

    /// Returns a snapshot of currently detected physical monitor rectangles.
    #[must_use]
    pub fn monitors(&self) -> &[MonitorRect] {
        &self.monitors
    }

    fn update_abs_span(shared: &SharedCaptureState, monitors: &[MonitorRect]) {
        if monitors.is_empty() {
            return;
        }
        let min_x = monitors.iter().map(|m| m.left).min().unwrap_or(0);
        let max_x = monitors.iter().map(|m| m.right).max().unwrap_or(1920);
        let min_y = monitors.iter().map(|m| m.top).min().unwrap_or(0);
        let max_y = monitors.iter().map(|m| m.bottom).max().unwrap_or(1080);
        shared
            .abs_span_w
            .store((max_x - min_x).max(1), Ordering::Release);
        shared
            .abs_span_h
            .store((max_y - min_y).max(1), Ordering::Release);
    }

    fn refresh_monitors(&mut self) -> Result<(), WindowsError> {
        sys::enumerate_monitors(&mut self.monitors)?;
        Self::update_abs_span(&self.shared, &self.monitors);
        Ok(())
    }

    fn release_grab_internal(&mut self) {
        self.shared.set_session_grabbed(false);
        let _ = self.refresh_monitors();
        let last_hit = self.edge_tracker.take_last_hit();
        let mut release_hint = self.release_hint.take();
        if release_hint.is_none()
            && (self.shared.hook_state.hook_lost.load(Ordering::Acquire)
                || self.shared.desktop_unavailable.load(Ordering::Acquire))
        {
            release_hint = Some(ReleaseCursorHint::Center);
        }

        let center_fallback = || {
            monitor_center_for_point(&self.monitors, self.park_origin.0, self.park_origin.1)
                .map(|(_, pt)| pt)
        };

        let nudge = match release_hint {
            Some(ReleaseCursorHint::Center) => center_fallback(),
            Some(ReleaseCursorHint::Edge { edge, position }) => {
                let preferred = last_hit.map(|h| h.output_id);
                inward_nudge_for_edge(
                    &self.monitors,
                    edge,
                    position,
                    preferred,
                    self.config.unlock_nudge_px,
                )
                .map(|(_, pt)| pt)
                .or_else(center_fallback)
            }
            None => last_hit
                .and_then(|h| inward_nudge_point(&self.monitors, h, self.config.unlock_nudge_px))
                .or_else(center_fallback),
        };

        match nudge {
            Some((nx, ny)) => {
                self.shared.cmd_x.store(nx, Ordering::Release);
                self.shared.cmd_y.store(ny, Ordering::Release);
                self.shared.cmd_has_nudge.store(true, Ordering::Release);
            }
            None => {
                self.shared.cmd_has_nudge.store(false, Ordering::Release);
            }
        }

        if !self.shared.thread_health.is_exited()
            && self.window.post_command(WM_APP_RELEASE).is_ok()
        {
            let _ = self.shared.ack_event.wait(Some(COMMAND_TIMEOUT));
        } else {
            self.shared.hook_state.end_grab();
        }

        // Always clear pre-grab and per-mode held key sets when a grab ends.
        self.shared.hook_state.ungrabbed_vks.clear();
        self.shared.hook_state.local_remap.clear_suppressed();
        self.held_captured_keys.clear();
        self.held_ungrabbed_keys.clear();
        self.release_hint = None;

        if self
            .shared
            .release_fence_pushed
            .swap(false, Ordering::AcqRel)
        {
            while let Some(raw) = self.shared.ring.pop() {
                match raw {
                    RawHookEvent::ReleaseFence => break,
                    RawHookEvent::DisplayChanged => {
                        let _ = self.refresh_monitors();
                    }
                    _ => {}
                }
            }
        } else {
            self.shared.ring.clear();
        }

        self.edge_tracker.reset_for_release(nudge);
    }
    fn dispatch_ring_idle(
        &mut self,
        timeout: Option<Duration>,
        mut on_event: impl FnMut(IdleEvent) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, WindowsError> {
        let deadline = timeout.map(|d| Instant::now() + d);

        loop {
            self.shared.check_thread_health()?;
            if self
                .shared
                .end_session_pending
                .swap(false, Ordering::AcqRel)
                && on_event(IdleEvent::EndSession).is_break()
            {
                return Ok(ControlFlow::Break(()));
            }
            if self
                .shared
                .session_restored_pending
                .swap(false, Ordering::AcqRel)
            {
                self.clear_held_state();
                self.shared
                    .local_takeover_reported
                    .store(false, Ordering::Release);
                self.shared
                    .higher_il_detected
                    .store(false, Ordering::Release);
            }
            if self
                .shared
                .power_suspend_pending
                .swap(false, Ordering::AcqRel)
                && on_event(IdleEvent::PowerSuspend).is_break()
            {
                return Ok(ControlFlow::Break(()));
            }
            if self
                .shared
                .power_resume_pending
                .swap(false, Ordering::AcqRel)
                && on_event(IdleEvent::PowerResume).is_break()
            {
                return Ok(ControlFlow::Break(()));
            }
            let reason_code = self
                .shared
                .session_cannot_inject_reason
                .swap(0, Ordering::AcqRel);
            if reason_code != 0 {
                self.clear_held_state();
                if self.shared.controlled.load(Ordering::Acquire) {
                    let reason = if reason_code == 2 {
                        CannotInjectReason::TargetLocked
                    } else {
                        CannotInjectReason::HigherIntegrityForeground
                    };
                    if on_event(IdleEvent::CannotInject(reason)).is_break() {
                        return Ok(ControlFlow::Break(()));
                    }
                }
            }
            if self.shared.higher_il_detected.swap(false, Ordering::AcqRel)
                && self.shared.controlled.load(Ordering::Acquire)
                && on_event(IdleEvent::CannotInject(
                    CannotInjectReason::HigherIntegrityForeground,
                ))
                .is_break()
            {
                return Ok(ControlFlow::Break(()));
            }

            let desktop_unavailable = self.shared.desktop_unavailable.load(Ordering::Acquire);
            while let Some(raw) = self.shared.ring.pop() {
                match raw {
                    RawHookEvent::LocalTakeover => {
                        if !desktop_unavailable
                            && self.shared.controlled.load(Ordering::Acquire)
                            && on_event(IdleEvent::LocalTakeover).is_break()
                        {
                            return Ok(ControlFlow::Break(()));
                        }
                    }
                    RawHookEvent::MouseMove { x, y } => {
                        if !desktop_unavailable
                            && let Some(hit) =
                                self.edge_tracker.on_pointer_move(&self.monitors, x, y)
                            && on_event(IdleEvent::EdgeHit(hit)).is_break()
                        {
                            return Ok(ControlFlow::Break(()));
                        }
                    }
                    RawHookEvent::Key {
                        scan,
                        flags,
                        vk,
                        pressed,
                    } if !desktop_unavailable
                        && self.shared.observe_ungrabbed_keys.load(Ordering::Acquire) =>
                    {
                        if let Some(code) = ll_hook_to_evdev(scan, flags, vk) {
                            let should_emit = if pressed {
                                self.held_ungrabbed_keys.insert(code.raw())
                            } else {
                                self.held_ungrabbed_keys.remove(code.raw());
                                true
                            };
                            if should_emit {
                                let state = if pressed {
                                    KeyState::Press
                                } else {
                                    KeyState::Release
                                };
                                if on_event(IdleEvent::Key(Event::Key { code, state })).is_break() {
                                    return Ok(ControlFlow::Break(()));
                                }
                            }
                        }
                    }
                    RawHookEvent::LocalRemapKey { code, state } if !desktop_unavailable => {
                        if on_event(IdleEvent::LocalRemapKey { code, state }).is_break() {
                            return Ok(ControlFlow::Break(()));
                        }
                    }
                    RawHookEvent::DisplayChanged => {
                        self.refresh_monitors()?;
                    }
                    _ => {}
                }
            }

            let wait_dur = match deadline {
                None => None,
                Some(dl) => {
                    let rem = dl.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Ok(ControlFlow::Continue(()));
                    }
                    Some(rem)
                }
            };

            if !self.shared.wake_event.wait(wait_dur)? {
                return Ok(ControlFlow::Continue(()));
            }
        }
    }
}

impl Drop for WindowsCaptureBackend {
    fn drop(&mut self) {
        let _ = WM_APP_REINSTALL_HOOKS;
        self.shared.thread_health.mark_shutdown_requested();
        if self.shared.hook_state.grabbed.load(Ordering::Acquire) {
            self.release_grab_internal();
        }
        if let Some(fg_handle) = self.fg_thread_handle
            && !self.shared.fg_thread_exited.load(Ordering::Acquire)
        {
            let _ = fg_handle.post_command(WM_APP_FG_QUIT);
        }
        if let Some(handle) = self.fg_thread.take() {
            join_thread_bounded(handle, SHUTDOWN_JOIN_TIMEOUT);
        }
        if !self.shared.thread_health.is_exited() {
            let _ = self.window.post_command(WM_APP_QUIT);
        }
        if let Some(handle) = self.thread.take() {
            join_thread_bounded(handle, SHUTDOWN_JOIN_TIMEOUT);
        }
    }
}

impl EdgeMonitor for WindowsCaptureBackend {
    type Error = WindowsError;

    fn set_monitored_edges(&mut self, edges: &[Edge]) -> Result<(), Self::Error> {
        self.edge_tracker.set_monitored_edges(edges);
        Ok(())
    }

    fn set_controlled_mode(&mut self, state: ControlledState) -> Result<(), Self::Error> {
        self.clear_held_state();
        match state {
            ControlledState::Controlled { entry_edge: _ } => {
                self.shared
                    .local_takeover_reported
                    .store(false, Ordering::Release);
                self.shared
                    .higher_il_detected
                    .store(false, Ordering::Release);
                self.shared
                    .session_cannot_inject_reason
                    .store(0, Ordering::Release);
                self.shared.controlled.store(true, Ordering::Release);
                self.shared.set_session_controlled(true);
                self.edge_tracker.enter_controlled();
                if let Some(fg_handle) = self.fg_thread_handle
                    && !self.shared.fg_thread_exited.load(Ordering::Acquire)
                    && fg_handle.post_command(WM_APP_FG_CHECK).is_ok()
                {
                    let _ = self.shared.fg_ack_event.wait(Some(FG_CHECK_TIMEOUT));
                }
                if self.shared.desktop_unavailable.load(Ordering::Acquire) {
                    let code = if self.shared.session_locked.load(Ordering::Acquire) {
                        2
                    } else {
                        1
                    };
                    self.shared
                        .session_cannot_inject_reason
                        .store(code, Ordering::Release);
                    self.shared.wake_event.signal();
                }
            }
            ControlledState::Local => {
                self.shared.controlled.store(false, Ordering::Release);
                self.shared.set_session_controlled(false);
                self.shared
                    .local_takeover_reported
                    .store(false, Ordering::Release);
                self.shared
                    .higher_il_detected
                    .store(false, Ordering::Release);
                self.shared
                    .session_cannot_inject_reason
                    .store(0, Ordering::Release);
                self.edge_tracker.exit_controlled();
            }
        }
        Ok(())
    }

    fn clear_held_state(&mut self) {
        self.shared.hook_state.ungrabbed_vks.clear();
        self.shared.hook_state.local_remap.clear_suppressed();
        self.held_captured_keys.clear();
        self.held_ungrabbed_keys.clear();
    }

    fn set_local_remap_keys(&mut self, keys: &[KeyCode]) -> Result<(), Self::Error> {
        self.shared.hook_state.local_remap.set_active_keys(keys);
        Ok(())
    }

    fn dispatch_edges(
        &mut self,
        timeout: Option<Duration>,
        on_hit: &mut dyn FnMut(EdgeHit) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, Self::Error> {
        self.dispatch_ring_idle(timeout, |ev| match ev {
            IdleEvent::EdgeHit(hit) => on_hit(hit),
            IdleEvent::Key(_)
            | IdleEvent::LocalRemapKey { .. }
            | IdleEvent::LocalTakeover
            | IdleEvent::CannotInject(_)
            | IdleEvent::PowerSuspend
            | IdleEvent::PowerResume
            | IdleEvent::EndSession => ControlFlow::Continue(()),
        })
    }

    fn dispatch_idle(
        &mut self,
        timeout: Option<Duration>,
        on_event: &mut dyn FnMut(IdleEvent) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, Self::Error> {
        self.set_observe_ungrabbed_keys(true);
        self.dispatch_ring_idle(timeout, on_event)
    }
}

impl CaptureBackend for WindowsCaptureBackend {
    type Error = WindowsError;
    type Session<'a>
        = WindowsCaptureSession<'a>
    where
        Self: 'a;

    fn grab(&mut self) -> Result<GrabGuard<Self::Session<'_>>, Self::Error> {
        self.shared.check_thread_health()?;
        if self.shared.desktop_unavailable.load(Ordering::Acquire) {
            return Err(WindowsError::DesktopUnavailable);
        }

        let (px, py) = sys::cursor_pos().unwrap_or((0, 0));
        self.refresh_monitors()?;
        let (cx, cy) = confinement_origin(&self.monitors, px, py);

        self.park_origin = (cx, cy);
        self.held_captured_keys.clear();
        self.held_ungrabbed_keys.clear();
        self.release_hint = None;
        self.shared.ring.clear();
        self.shared.cmd_x.store(cx, Ordering::Release);
        self.shared.cmd_y.store(cy, Ordering::Release);
        self.shared.set_session_grabbed(true);

        let mut guard = GrabGuard::new(WindowsCaptureSession {
            backend: self,
            released: false,
        });

        {
            let backend = &*guard.session_mut().backend;
            backend.window.post_command(WM_APP_GRAB)?;
            let acked = backend.shared.ack_event.wait(Some(COMMAND_TIMEOUT))?;
            if !acked {
                backend.shared.check_thread_health()?;
                return Err(WindowsError::CommandTimeout {
                    command: "WM_APP_GRAB",
                    timeout_ms: COMMAND_TIMEOUT_MS,
                });
            }
            if !backend.shared.cmd_ok.load(Ordering::Acquire) {
                return Err(WindowsError::Win32 {
                    api: "SetWindowPos",
                    source: std::io::Error::last_os_error(),
                });
            }
        }

        Ok(guard)
    }

    fn set_pointer_measure_tap(&mut self, tap: Option<Arc<PointerMeasureTap>>) {
        if let Some(t) = tap {
            let _ = self.shared.measure_tap.set(t);
        }
    }

    fn clear_pending_edge_hit(&mut self) {
        self.edge_tracker.clear_last_hit();
    }
}

/// Active grabbed Windows capture session owned by [`GrabGuard`].
pub struct WindowsCaptureSession<'a> {
    backend: &'a mut WindowsCaptureBackend,
    released: bool,
}

impl GrabRelease for WindowsCaptureSession<'_> {
    fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        self.backend.release_grab_internal();
    }
}

impl CaptureSession for WindowsCaptureSession<'_> {
    type Error = WindowsError;

    fn dispatch_raw(
        &mut self,
        timeout: Option<Duration>,
        on_raw: &mut dyn FnMut(Event) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, Self::Error> {
        let deadline = timeout.map(|d| Instant::now() + d);

        loop {
            self.backend.shared.check_thread_health()?;
            if self
                .backend
                .shared
                .hook_state
                .hook_lost
                .load(Ordering::Acquire)
            {
                return Err(WindowsError::HookLost);
            }
            if self
                .backend
                .shared
                .power_suspend_pending
                .load(Ordering::Acquire)
                || self
                    .backend
                    .shared
                    .power_resume_pending
                    .load(Ordering::Acquire)
                || self
                    .backend
                    .shared
                    .desktop_unavailable
                    .load(Ordering::Acquire)
                || self
                    .backend
                    .shared
                    .session_unavailable_pending
                    .swap(false, Ordering::AcqRel)
                || self
                    .backend
                    .shared
                    .end_session_pending
                    .load(Ordering::Acquire)
            {
                self.backend.release_hint = Some(ReleaseCursorHint::Center);
                return Ok(ControlFlow::Break(()));
            }

            while let Some(raw) = self.backend.shared.ring.pop() {
                match raw {
                    RawHookEvent::HookLost => {
                        return Err(WindowsError::HookLost);
                    }
                    RawHookEvent::DisplayChanged => {
                        self.backend.refresh_monitors()?;
                    }
                    RawHookEvent::RawMotion { dx, dy } => {
                        if on_raw(Event::PointerMotion { dx, dy }).is_break() {
                            return Ok(ControlFlow::Break(()));
                        }
                    }
                    RawHookEvent::MouseButton { button, state } => {
                        if on_raw(Event::Button {
                            code: button,
                            state,
                        })
                        .is_break()
                        {
                            return Ok(ControlFlow::Break(()));
                        }
                    }
                    RawHookEvent::MouseWheel {
                        vertical,
                        horizontal,
                    } => {
                        if on_raw(Event::Scroll {
                            vertical,
                            horizontal,
                        })
                        .is_break()
                        {
                            return Ok(ControlFlow::Break(()));
                        }
                    }
                    RawHookEvent::Key {
                        scan,
                        flags,
                        vk,
                        pressed,
                    } => {
                        if let Some(code) = ll_hook_to_evdev(scan, flags, vk) {
                            let should_emit = if pressed {
                                // Suppress Windows typematic repeat while key is already held.
                                self.backend.held_captured_keys.insert(code.raw())
                            } else {
                                self.backend.held_captured_keys.remove(code.raw());
                                true
                            };
                            if should_emit {
                                let state = if pressed {
                                    KeyState::Press
                                } else {
                                    KeyState::Release
                                };
                                if on_raw(Event::Key { code, state }).is_break() {
                                    return Ok(ControlFlow::Break(()));
                                }
                            }
                        }
                    }
                    RawHookEvent::MouseMove { .. }
                    | RawHookEvent::LocalTakeover
                    | RawHookEvent::ReleaseFence
                    | RawHookEvent::LocalRemapKey { .. } => {}
                }
            }

            let wait_dur = match deadline {
                None => None,
                Some(dl) => {
                    let rem = dl.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Ok(ControlFlow::Continue(()));
                    }
                    Some(rem)
                }
            };

            if !self.backend.shared.wake_event.wait(wait_dur)? {
                return Ok(ControlFlow::Continue(()));
            }
        }
    }

    fn set_release_cursor_hint(&mut self, hint: ReleaseCursorHint) {
        self.backend.release_hint = Some(hint);
    }
}
