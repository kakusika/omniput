//! `omniput-backend-windows`: synchronous Windows capture and emit backend for
//! `omniput-backend`.
//!
//! # Architecture & Design Decisions
//!
//! - **Dedicated hook & Raw Input thread (`WindowsCaptureBackend`):**
//!   Per `tmtroot/architecture.tmt`, Windows allows no ordering guarantee when two
//!   processes install low-level hooks, so one thread owns `WH_KEYBOARD_LL`,
//!   `WH_MOUSE_LL`, and Raw Input (`RegisterRawInputDevices` with
//!   `RIDEV_INPUTSINK` for mouse and keyboard) inside a continuous `GetMessageW`
//!   loop. Hook callbacks never block, log, or allocate: they ignore injected
//!   events (`LLKHF_INJECTED` / `LLMHF_INJECTED` / `*_LOWER_IL_INJECTED`),
//!   encode events into a lock-free preallocated SPSC [`ring::HookEventRing`],
//!   and return immediately so Windows never drops them for exceeding
//!   `LowLevelHooksTimeout`.
//!
//! - **Hook-timeout detection and recovery:**
//!   `WH_MOUSE_LL` / `WH_KEYBOARD_LL` reset per-device counters on every real
//!   hook invocation; `WM_INPUT` (`RIM_TYPEMOUSE` / `RIM_TYPEKEYBOARD` with
//!   non-null `hDevice`) increments them. If Raw Input keeps arriving after a
//!   silence gap (>100 ms and >=16 mouse or >=4 keyboard packets) with zero hook
//!   callbacks, the backend infers Windows silently removed the hook: while
//!   ungrabbed (`EdgeMonitor`) it transparently re-installs the hooks on the
//!   message-loop thread; while grabbed (`CaptureSession`) it returns
//!   [`WindowsError::HookLost`] so [`omniput_backend::GrabGuard`] immediately
//!   drops and releases the grab.
//!
//! - **Cursor parking and hiding (nothing outlives the process):**
//!   `ClipCursor` and `SetSystemCursor` are never used because both mutate
//!   global OS state that survives a force-kill (`TerminateProcess`). Instead,
//!   while grabbed, a 1×1 topmost layered tool window (`WS_EX_TOPMOST |
//!   WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_NOACTIVATE`, alpha `1/255`
//!   without `WS_EX_TRANSPARENT`) is shown under the parked cursor,
//!   `WH_MOUSE_LL` swallows physical `WM_MOUSEMOVE` events so the OS cursor
//!   remains parked over that 1×1 window while relative motion comes from Raw
//!   Input, and `WM_SETCURSOR` calls `SetCursor(NULL)`. Dropping `GrabGuard`
//!   (or any error / unwind) hides the 1×1 window, synchronously moves the
//!   cursor inward (`8 px` off every outer edge) or to the monitor center via
//!   `SetCursorPos`, and resets [`geometry::EdgeTracker`] with the exact placed
//!   coordinate so any synthetic hook move at that position is ignored once
//!   while subsequent edge hits trigger immediately with no cooldown or latch.
//!   If the daemon is force-killed, Windows automatically removes all hooks, Raw
//!   Input sinks, and windows, leaving the cursor completely free.
//!
//! - **Local takeover & foreground integrity monitoring:**
//!   While remotely controlled (`Controlled`), `WH_KEYBOARD_LL` and
//!   `WH_MOUSE_LL` distinguish physical local input from injected events using
//!   `LLKHF_INJECTED` / `LLMHF_INJECTED` (and `*_LOWER_IL_INJECTED`), reporting
//!   [`omniput_backend::IdleEvent::LocalTakeover`] without suppressing the
//!   local user's input. A separate non-hot-path thread (`omniput-win-fg`)
//!   installs an out-of-context `SetWinEventHook(EVENT_SYSTEM_FOREGROUND)`
//!   hook and checks the foreground process's token integrity level both at
//!   the moment control is granted and on every foreground change, reporting
//!   [`omniput_backend::IdleEvent::CannotInject`] immediately if a higher
//!   integrity window (UIPI) blocks `SendInput`.
//!
//! - **Edge detection (`EdgeMonitor`), controlled return-edge watching & DPI awareness:**
//!   The capture thread sets `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2` so
//!   `EnumDisplayMonitors`, `SetWindowPos`, and `SetCursorPos`
//!   match `MSLLHOOKSTRUCT::pt` in physical coordinates, follows
//!   `WM_DISPLAYCHANGE`, and triggers only on outer desktop perimeter edges.
//!   While remotely controlled (`EdgeMonitor::set_controlled_mode` = `Controlled`)
//!   and ungrabbed, `WH_MOUSE_LL` forwards injected `WM_MOUSEMOVE` hook
//!   coordinates (`LLMHF_INJECTED`) to [`geometry::EdgeTracker`] without
//!   touching hardware hook-loss counters, while keeping all injected events
//!   ignored during active capture (`grabbed`) and for keys/buttons/wheel. Hook
//!   coordinates of injected moves are chosen over polling `GetCursorPos` after
//!   `SendInput` because `SetCursorPos`/`SendInput` apply OS acceleration and
//!   queue asynchronously on the emitter thread, whereas `WH_MOUSE_LL` delivers
//!   the exact post-acceleration physical coordinates directly into the existing
//!   multi-monitor [`geometry::EdgeTracker`] without duplicating monitor state
//!   or `WM_DISPLAYCHANGE` tracking on the emit thread.
//!
//! - **Emit (`WindowsEmitBackend`):**
//!   Uses `SendInput` with `KEYEVENTF_SCANCODE` (+ `KEYEVENTF_EXTENDEDKEY`),
//!   `VK_PAUSE` without `KEYEVENTF_SCANCODE` for `KeyCode::PAUSE`, relative
//!   `MOUSEEVENTF_MOVE`, buttons, and `MOUSEEVENTF_WHEEL`/`HWHEEL` in 120 units
//!   (matching `omniput_proto::SCROLL_DETENT` signs), and `SetCursorPos` in
//!   physical virtual-screen coordinates (placed `8 px` inward off every outer
//!   edge) for [`omniput_backend::EmitBackend::place_cursor`]
//!   (which does not synthesize `WH_MOUSE_LL` moves). Tracks held keys/buttons
//!   in stack [`state::EvdevBitset`]s and returns
//!   [`WindowsError::SendInputBlocked`] on UIPI / secure desktop rejection so
//!   the caller releases everything without attempting elevation. During an
//!   active pointer measurement, `set_pointer_measuring(true)` and
//!   `place_cursor` push the local `GetCursorPos` anchor directly into
//!   [`omniput_backend::PointerMeasureTap`] (because `GetCursorPos` is a cheap,
//!   non-blocking Win32 kernel call and `SetCursorPos` does not synthesize a
//!   `WH_MOUSE_LL` move). `WindowsEmitBackend` never reads OS pointer settings.
//!
//! - **Pointer environment reader (`WindowsPointerEnvironmentReader`):**
//!   Implements [`omniput_backend::PointerEnvironmentReader`] on its own
//!   dedicated thread, owning a hidden top-level `WS_POPUP` window (not
//!   `HWND_MESSAGE`, which does not receive `HWND_BROADCAST` notifications)
//!   with per-monitor DPI v2 awareness so `WM_SETTINGCHANGE` and
//!   `WM_DISPLAYCHANGE` trigger immediate snapshot refreshes via
//!   `SystemParametersInfoW` and `EnumDisplayMonitors`, backed by a 30 s
//!   reader-local `SetTimer` fallback in case a setting is modified without
//!   `SPIF_SENDCHANGE`.
//!
//! - **Strict `unsafe` isolation:**
//!   The crate sets `unsafe_code = "deny"` and `unsafe_op_in_unsafe_fn = "deny"`
//!   in `Cargo.toml`, allowing `unsafe_code` solely on the private `sys` module.

#[cfg(target_os = "windows")]
pub mod capture;
#[cfg(target_os = "windows")]
pub mod emit;
#[cfg(target_os = "windows")]
pub mod env;
pub mod error;
pub mod geometry;
pub mod ring;
pub mod scancode;
pub mod state;
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod sys;
#[cfg(target_os = "windows")]
pub mod watcher;

#[cfg(target_os = "windows")]
pub use capture::{WindowsCaptureBackend, WindowsCaptureConfig, WindowsCaptureSession};
#[cfg(target_os = "windows")]
pub use emit::WindowsEmitBackend;
#[cfg(target_os = "windows")]
pub use env::{WindowsEnvWaker, WindowsPointerEnvironmentReader};
pub use error::WindowsError;
#[cfg(target_os = "windows")]
pub use sys::{
    WindowsNetWatcher, WindowsNetWatcherWaker, disable_udp_connreset, interrupt_time,
    query_input_desktop_state, tick_count_ms, unbiased_interrupt_time,
};
#[cfg(target_os = "windows")]
pub use watcher::{WindowsConfigWatcher, WindowsConfigWatcherWaker};
