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
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use omniput_backend::{
    CannotInjectReason, CaptureBackend, CaptureSession, ControlledState, Edge, EdgeHit,
    EdgeMonitor, GrabGuard, GrabRelease, IdleEvent, PointerMeasureTap, ReleaseCursorHint,
};
use omniput_proto::{ButtonCode, Event, KeyState};

use crate::error::WindowsError;
use crate::geometry::{
    EdgeTracker, MonitorRect, confinement_origin, inward_nudge_for_edge, inward_nudge_point,
    monitor_center_for_point,
};
use crate::ring::{HookEventRing, RawHookEvent};
use crate::scancode::ll_hook_to_evdev;
use crate::state::{
    AbsoluteMotionTracker, EvdevBitset, HookLossState, InputDesktopState, SessionDesktopEvent,
    SessionDesktopState,
};
use crate::sys::{
    self, CaptureEventSink, ForegroundEventSink, ForegroundThreadHandle, WM_APP_FG_CHECK,
    WM_APP_FG_QUIT, WM_APP_GRAB, WM_APP_QUIT, WM_APP_REINSTALL_HOOKS, WM_APP_RELEASE, WinEvent,
    WindowHandle,
};

const DEFAULT_RETRIGGER_COOLDOWN: Duration = Duration::from_millis(250);
const DEFAULT_UNLOCK_NUDGE_PX: i32 = 8;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(2);
const FG_CHECK_TIMEOUT: Duration = Duration::from_millis(50);

/// Configuration for [`WindowsCaptureBackend`].
#[derive(Debug, Clone, Copy)]
pub struct WindowsCaptureConfig {
    /// Minimum post-release cooldown before the same outer edge can re-trigger.
    pub retrigger_cooldown: Duration,
    /// Distance in physical pixels nudged inward on grab release (`SetCursorPos`).
    pub unlock_nudge_px: i32,
    /// When `true`, observe (never suppress, never log) local key transitions
    /// while ungrabbed so [`EdgeMonitor::dispatch_idle`] can drive global hotkeys.
    pub observe_ungrabbed_keys: bool,
}

impl Default for WindowsCaptureConfig {
    fn default() -> Self {
        Self {
            retrigger_cooldown: DEFAULT_RETRIGGER_COOLDOWN,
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
    thread_exited: AtomicBool,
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
    fatal_reinstall_error: Mutex<Option<(u32, String)>>,

    cmd_x: AtomicI32,
    cmd_y: AtomicI32,
    cmd_has_nudge: AtomicBool,
    cmd_ok: AtomicBool,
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

    fn check_thread_health(&self) -> Result<(), WindowsError> {
        if let Ok(guard) = self.fatal_reinstall_error.lock()
            && let Some((attempts, ref msg)) = *guard
        {
            return Err(WindowsError::HookReinstallFailed {
                attempts,
                source: std::io::Error::other(msg.clone()),
            });
        }
        if self.thread_exited.load(Ordering::Acquire) {
            return Err(WindowsError::ThreadExited);
        }
        Ok(())
    }

    fn sync_session_atomics(&self, st: &SessionDesktopState) {
        self.session_locked
            .store(st.session_locked, Ordering::Release);
        self.desktop_unavailable
            .store(!st.is_desktop_available(), Ordering::Release);
    }

    fn apply_session_event(&self, ev: SessionDesktopEvent) {
        let actions = {
            let mut st = self.session_state.lock().unwrap();
            let actions = st.on_event(ev);
            self.sync_session_atomics(&st);
            actions
        };
        if actions.clear_held_state {
            self.hook_state.ungrabbed_vks.clear();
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
        let mut st = self.session_state.lock().unwrap();
        st.grabbed = grabbed;
        self.sync_session_atomics(&st);
    }

    fn set_session_controlled(&self, controlled: bool) {
        let mut st = self.session_state.lock().unwrap();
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
}

impl CaptureEventSink for SharedCaptureState {
    fn on_ll_key(&self, scan: u32, flags: u32, vk: u32, pressed: bool) -> bool {
        self.hook_state.record_kbd_hook(self.elapsed_ms());

        if !self.hook_state.grabbed.load(Ordering::Acquire) {
            let was_held = if pressed {
                !self.hook_state.ungrabbed_vks.insert(vk)
            } else {
                self.hook_state.ungrabbed_vks.remove(vk)
            };
            if self.controlled.load(Ordering::Acquire)
                && pressed
                && !was_held
                && !self.local_takeover_reported.swap(true, Ordering::AcqRel)
            {
                self.push_and_wake(RawHookEvent::LocalTakeover);
            }
            let edge_transition = !pressed || !was_held;
            if edge_transition && self.observe_ungrabbed_keys.load(Ordering::Acquire) {
                self.push_and_wake(RawHookEvent::Key {
                    scan,
                    flags,
                    vk,
                    pressed,
                });
            }
            // Never suppress local key events while ungrabbed so local user keeps working.
            return false;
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
        self.power_suspend_pending.store(true, Ordering::Release);
        self.wake_event.signal();
    }

    fn on_power_resume(&self) {
        self.hook_state.ungrabbed_vks.clear();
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
        if let Ok(mut guard) = self.fatal_reinstall_error.lock() {
            *guard = Some((attempts, err.to_string()));
        }
        self.thread_exited.store(true, Ordering::Release);
        self.wake_event.signal();
        self.ack_event.signal();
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
    fg_thread_handle: ForegroundThreadHandle,
    fg_thread: Option<JoinHandle<()>>,
    monitors: Vec<MonitorRect>,
    edge_tracker: EdgeTracker,
    park_origin: (i32, i32),
    release_hint: Option<ReleaseCursorHint>,
    held_captured_keys: EvdevBitset,
    held_ungrabbed_keys: EvdevBitset,
    _not_send: std::marker::PhantomData<Cell<()>>,
}

impl WindowsCaptureBackend {
    /// Spawns the dedicated Win32 hook/Raw-Input thread and the non-hot-path
    /// foreground-integrity monitor thread, registers hooks and Raw Input sinks,
    /// and enumerates current monitors.
    pub fn connect(config: WindowsCaptureConfig) -> Result<Self, WindowsError> {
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
            thread_exited: AtomicBool::new(false),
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
            fatal_reinstall_error: Mutex::new(None),
            cmd_x: AtomicI32::new(0),
            cmd_y: AtomicI32::new(0),
            cmd_has_nudge: AtomicBool::new(false),
            cmd_ok: AtomicBool::new(false),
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
                let sink: Arc<dyn CaptureEventSink> = Arc::clone(&thread_shared) as _;
                let _ = sys::run_capture_message_loop(sink, |res| {
                    if let Ok(mut guard) = thread_startup_res.lock() {
                        *guard = Some(res);
                    }
                    thread_startup_ev.signal();
                });
                thread_shared.thread_exited.store(true, Ordering::Release);
                thread_shared.wake_event.signal();
                thread_shared.ack_event.signal();
            })?;

        let _ = startup_event.wait(None);
        let window = match startup_res.lock().ok().and_then(|mut g| g.take()) {
            Some(Ok(hwnd)) => hwnd,
            Some(Err(err)) => {
                let _ = handle.join();
                return Err(err);
            }
            None => {
                let _ = handle.join();
                return Err(WindowsError::ThreadExited);
            }
        };
        let _ = shared.window_handle.set(window);

        let fg_startup_event = Arc::new(WinEvent::new_auto_reset()?);
        let fg_startup_res = Arc::new(Mutex::new(None));
        let fg_shared = Arc::clone(&shared);
        let fg_ev = Arc::clone(&fg_startup_event);
        let fg_res = Arc::clone(&fg_startup_res);

        let fg_handle = match std::thread::Builder::new()
            .name("omniput-win-fg".to_owned())
            .spawn(move || {
                let sink: Arc<dyn ForegroundEventSink> = Arc::clone(&fg_shared) as _;
                let _ = sys::run_foreground_monitor_loop(sink, |res| {
                    if let Ok(mut guard) = fg_res.lock() {
                        *guard = Some(res);
                    }
                    fg_ev.signal();
                });
                fg_shared.fg_thread_exited.store(true, Ordering::Release);
                fg_shared.fg_ack_event.signal();
            }) {
            Ok(h) => h,
            Err(err) => {
                let _ = window.post_command(WM_APP_QUIT);
                let _ = handle.join();
                return Err(err.into());
            }
        };

        let _ = fg_startup_event.wait(None);
        let fg_thread_handle = match fg_startup_res.lock().ok().and_then(|mut g| g.take()) {
            Some(Ok(h)) => h,
            Some(Err(err)) => {
                let _ = fg_handle.join();
                let _ = window.post_command(WM_APP_QUIT);
                let _ = handle.join();
                return Err(err);
            }
            None => {
                let _ = fg_handle.join();
                let _ = window.post_command(WM_APP_QUIT);
                let _ = handle.join();
                return Err(WindowsError::ThreadExited);
            }
        };

        Ok(Self {
            config,
            shared,
            window,
            thread: Some(handle),
            fg_thread_handle,
            fg_thread: Some(fg_handle),
            monitors,
            edge_tracker: EdgeTracker::new(config.retrigger_cooldown),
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
        let now = Instant::now();
        let last_hit = self.edge_tracker.take_last_hit();
        let mut release_hint = self.release_hint.take();
        if release_hint.is_none()
            && (self.shared.hook_state.hook_lost.load(Ordering::Acquire)
                || self.shared.desktop_unavailable.load(Ordering::Acquire))
        {
            release_hint = Some(ReleaseCursorHint::Center);
        }

        let (nudge, guard_monitor, guard_edge) = match release_hint {
            Some(ReleaseCursorHint::Center) => {
                let res = monitor_center_for_point(
                    &self.monitors,
                    self.park_origin.0,
                    self.park_origin.1,
                );
                match res {
                    Some((_, pt)) => (Some(pt), None, None),
                    None => (None, None, None),
                }
            }
            Some(ReleaseCursorHint::Edge { edge, position }) => {
                let preferred = last_hit.map(|h| h.output_id);
                let res = inward_nudge_for_edge(
                    &self.monitors,
                    edge,
                    position,
                    preferred,
                    self.config.unlock_nudge_px,
                );
                match res {
                    Some((mon_id, pt)) => (Some(pt), Some(mon_id), Some(edge)),
                    None => (None, None, Some(edge)),
                }
            }
            None => {
                let pt = last_hit.and_then(|h| {
                    inward_nudge_point(&self.monitors, h, self.config.unlock_nudge_px)
                });
                (pt, last_hit.map(|h| h.output_id), last_hit.map(|h| h.edge))
            }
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

        if !self.shared.thread_exited.load(Ordering::Acquire)
            && self.window.post_command(WM_APP_RELEASE).is_ok()
        {
            let _ = self.shared.ack_event.wait(Some(COMMAND_TIMEOUT));
        } else {
            self.shared.hook_state.end_grab();
        }

        // Always clear pre-grab and per-mode held key sets when a grab ends.
        self.shared.hook_state.ungrabbed_vks.clear();
        self.held_captured_keys.clear();
        self.held_ungrabbed_keys.clear();
        self.release_hint = None;
        self.shared.ring.clear();
        if let Some(edge) = guard_edge {
            self.edge_tracker
                .arm_retrigger_guard_for_edge(guard_monitor, edge, now);
        } else {
            self.edge_tracker.arm_retrigger_guard(None, now);
        }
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
                            && let Some(hit) = self.edge_tracker.on_pointer_move(
                                &self.monitors,
                                x,
                                y,
                                Instant::now(),
                            )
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
        if self.shared.hook_state.grabbed.load(Ordering::Acquire) {
            self.release_grab_internal();
        }
        if !self.shared.fg_thread_exited.load(Ordering::Acquire) {
            let _ = self.fg_thread_handle.post_command(WM_APP_FG_QUIT);
        }
        if let Some(handle) = self.fg_thread.take() {
            let _ = handle.join();
        }
        if !self.shared.thread_exited.load(Ordering::Acquire) {
            let _ = self.window.post_command(WM_APP_QUIT);
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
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
        let now = Instant::now();
        self.clear_held_state();
        match state {
            ControlledState::Controlled { entry_edge } => {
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
                self.edge_tracker.enter_controlled(entry_edge, now);
                if !self.shared.fg_thread_exited.load(Ordering::Acquire)
                    && self.fg_thread_handle.post_command(WM_APP_FG_CHECK).is_ok()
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
                self.edge_tracker.exit_controlled(now);
            }
        }
        Ok(())
    }

    fn clear_held_state(&mut self) {
        self.shared.hook_state.ungrabbed_vks.clear();
        self.held_captured_keys.clear();
        self.held_ungrabbed_keys.clear();
    }

    fn dispatch_edges(
        &mut self,
        timeout: Option<Duration>,
        on_hit: &mut dyn FnMut(EdgeHit) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, Self::Error> {
        self.dispatch_ring_idle(timeout, |ev| match ev {
            IdleEvent::EdgeHit(hit) => on_hit(hit),
            IdleEvent::Key(_)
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
                return Err(WindowsError::ThreadExited);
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
                    RawHookEvent::MouseMove { .. } | RawHookEvent::LocalTakeover => {}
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
