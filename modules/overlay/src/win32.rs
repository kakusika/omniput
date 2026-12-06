//! Platform hotkey, cursor position, monitor bounds, and overlay window styling.
//!
//! On Windows, registers the configured global hotkey via `RegisterHotKey` on a
//! dedicated message thread, supports dynamic re-registration when `overlay:`
//! config changes, reads cursor coordinates with `GetCursorPos`, queries monitor
//! work area for edge clamping, applies `WS_EX_TOOLWINDOW` to hide from
//! taskbar/Alt+Tab, and polls `GetAsyncKeyState` / `GetForegroundWindow`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::config::HotkeySpec;

#[cfg(target_os = "windows")]
mod platform {
    use std::ptr::null_mut;
    use std::sync::mpsc;

    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    };
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
        UnregisterHotKey, VK_CONTROL, VK_ESCAPE, VK_F1, VK_LBUTTON, VK_LWIN, VK_MENU, VK_RETURN,
        VK_RWIN, VK_SHIFT, VK_SPACE, VK_TAB,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetCursorPos, GetForegroundWindow, GetMessageW, GetWindowLongPtrW,
        HWND_TOPMOST, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, SWP_FRAMECHANGED,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetForegroundWindow,
        SetWindowLongPtrW, SetWindowPos, WM_APP, WM_HOTKEY, WS_EX_APPWINDOW, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    };

    use super::*;
    use crate::config::HotkeyKey;

    const HOTKEY_ID: i32 = 1;
    const WM_APP_RELOAD_HOTKEY: u32 = WM_APP + 1;

    #[derive(Clone)]
    pub struct HotkeyHandle {
        thread_id: u32,
        spec: Arc<Mutex<HotkeySpec>>,
        enabled: Arc<AtomicBool>,
    }

    impl HotkeyHandle {
        pub fn update(&self, enabled: bool, spec: HotkeySpec) {
            self.enabled.store(enabled, Ordering::Release);
            if let Ok(mut guard) = self.spec.lock() {
                *guard = spec;
            }
            if self.thread_id != 0 {
                // SAFETY: `self.thread_id` is the dedicated hotkey message thread ID.
                unsafe {
                    PostThreadMessageW(self.thread_id, WM_APP_RELOAD_HOTKEY, 0, 0);
                }
            }
        }

        pub fn current_spec(&self) -> HotkeySpec {
            self.spec.lock().map(|g| *g).unwrap_or_default()
        }
    }

    fn key_to_vk(key: HotkeyKey) -> u32 {
        match key {
            HotkeyKey::Space => VK_SPACE as u32,
            HotkeyKey::Tab => VK_TAB as u32,
            HotkeyKey::Escape => VK_ESCAPE as u32,
            HotkeyKey::Enter => VK_RETURN as u32,
            HotkeyKey::Letter(b) => b as u32,
            HotkeyKey::Digit(b) => b as u32,
            HotkeyKey::Function(n) => (VK_F1 as u32) + u32::from(n.saturating_sub(1)),
        }
    }

    fn register_spec(spec: HotkeySpec) {
        let mut mods = MOD_NOREPEAT;
        if spec.ctrl {
            mods |= MOD_CONTROL;
        }
        if spec.alt {
            mods |= MOD_ALT;
        }
        if spec.shift {
            mods |= MOD_SHIFT;
        }
        if spec.win {
            mods |= MOD_WIN;
        }
        let vk = key_to_vk(spec.key);
        // SAFETY: `RegisterHotKey` with null HWND associates the hotkey with the
        // calling thread's message queue.
        let ok = unsafe { RegisterHotKey(null_mut(), HOTKEY_ID, mods, vk) };
        if ok == 0 {
            eprintln!("omniput-overlay: failed to register hotkey ({spec:?})");
        }
    }

    fn hwnd_from_slint(window: &slint::Window) -> Option<HWND> {
        let handle = window.window_handle();
        let raw = handle.window_handle().ok()?.as_raw();
        match raw {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get() as HWND),
            _ => None,
        }
    }

    pub fn spawn_hotkey_listener<F>(
        initial_enabled: bool,
        initial_spec: HotkeySpec,
        on_trigger: F,
    ) -> HotkeyHandle
    where
        F: Fn() + Send + 'static,
    {
        let spec_arc = Arc::new(Mutex::new(initial_spec));
        let enabled_arc = Arc::new(AtomicBool::new(initial_enabled));
        let spec_thread = Arc::clone(&spec_arc);
        let enabled_thread = Arc::clone(&enabled_arc);
        let (tid_tx, tid_rx) = mpsc::sync_channel(1);

        std::thread::Builder::new()
            .name("overlay-hotkey".into())
            .spawn(move || {
                // SAFETY: `GetCurrentThreadId` returns the OS thread ID; `PeekMessageW`
                // forces creation of the thread message queue before `PostThreadMessageW`.
                let tid = unsafe {
                    let mut msg: MSG = std::mem::zeroed();
                    PeekMessageW(&mut msg, null_mut(), 0, 0, PM_NOREMOVE);
                    GetCurrentThreadId()
                };
                let _ = tid_tx.send(tid);

                if enabled_thread.load(Ordering::Acquire)
                    && let Ok(guard) = spec_thread.lock()
                {
                    register_spec(*guard);
                }

                let mut msg: MSG = unsafe { std::mem::zeroed() };
                // SAFETY: `GetMessageW` writes into a valid stack `MSG` for this thread's queue.
                while unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } > 0 {
                    if msg.message == WM_HOTKEY && msg.wParam as i32 == HOTKEY_ID {
                        if enabled_thread.load(Ordering::Acquire) {
                            on_trigger();
                        }
                    } else if msg.message == WM_APP_RELOAD_HOTKEY {
                        // SAFETY: Unregisters hotkey owned by this thread before re-registering.
                        unsafe {
                            UnregisterHotKey(null_mut(), HOTKEY_ID);
                        }
                        if enabled_thread.load(Ordering::Acquire)
                            && let Ok(guard) = spec_thread.lock()
                        {
                            register_spec(*guard);
                        }
                    }
                }
            })
            .expect("failed to spawn hotkey thread");

        let thread_id = tid_rx.recv().unwrap_or(0);
        HotkeyHandle {
            thread_id,
            spec: spec_arc,
            enabled: enabled_arc,
        }
    }

    pub fn cursor_pos() -> Option<(i32, i32)> {
        let mut pt = POINT { x: 0, y: 0 };
        // SAFETY: `pt` is a valid out-pointer.
        let ok = unsafe { GetCursorPos(&mut pt) };
        if ok != 0 {
            Some((pt.x, pt.y))
        } else {
            None
        }
    }

    pub fn monitor_work_area(pt: (i32, i32)) -> Option<(i32, i32, i32, i32)> {
        let point = POINT { x: pt.0, y: pt.1 };
        // SAFETY: `MonitorFromPoint` takes a value `POINT` and returns an `HMONITOR`.
        let hmon = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
        if hmon.is_null() {
            return None;
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            rcMonitor: RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            rcWork: RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            dwFlags: 0,
        };
        // SAFETY: `cbSize` is initialized and `info` is a valid out-pointer.
        let ok = unsafe { GetMonitorInfoW(hmon, &mut info) };
        if ok != 0 {
            let rc = info.rcWork;
            Some((rc.left, rc.top, rc.right, rc.bottom))
        } else {
            None
        }
    }

    pub fn primary_monitor_work_area() -> Option<(i32, i32, i32, i32)> {
        monitor_work_area((0, 0))
    }

    pub fn configure_overlay_window(window: &slint::Window) {
        let Some(hwnd) = hwnd_from_slint(window) else {
            return;
        };
        // SAFETY: `hwnd` is a valid Win32 window handle owned by this thread.
        unsafe {
            let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let next_style =
                (ex_style | WS_EX_TOOLWINDOW as isize) & !(WS_EX_APPWINDOW as isize);
            if next_style != ex_style {
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next_style);
            }
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_FRAMECHANGED,
            );
            SetForegroundWindow(hwnd);
        }
    }

    /// Configures a persistent pinned HUD window so it stays topmost, hidden
    /// from the taskbar/Alt+Tab, and NEVER steals keyboard focus.
    pub fn configure_pinned_overlay_window(window: &slint::Window, x: i32, y: i32) {
        let Some(hwnd) = hwnd_from_slint(window) else {
            return;
        };
        // SAFETY: `hwnd` is a valid Win32 window handle owned by this thread.
        // Never call `SetForegroundWindow` on the pinned HUD.
        unsafe {
            let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let next_style = (ex_style
                | WS_EX_NOACTIVATE as isize
                | WS_EX_TOOLWINDOW as isize
                | WS_EX_TOPMOST as isize)
                & !(WS_EX_APPWINDOW as isize);
            if next_style != ex_style {
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next_style);
            }
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                x,
                y,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOSIZE | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
            );
        }
    }

    /// Moves a persistent pinned HUD window without stealing keyboard focus or
    /// disturbing its z-order.
    pub fn move_pinned_overlay_window(window: &slint::Window, x: i32, y: i32) {
        let Some(hwnd) = hwnd_from_slint(window) else {
            return;
        };
        // SAFETY: `hwnd` is a valid Win32 window handle owned by this thread.
        unsafe {
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                x,
                y,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER,
            );
        }
    }

    /// Returns whether the primary (left) mouse button is currently held down.
    pub fn is_left_mouse_button_down() -> bool {
        // SAFETY: `GetAsyncKeyState` takes a virtual-key code and has no pointer args.
        (unsafe { GetAsyncKeyState(VK_LBUTTON as i32) } as u16 & 0x8000) != 0
    }

    pub fn is_overlay_foreground(window: &slint::Window) -> bool {
        let Some(hwnd) = hwnd_from_slint(window) else {
            return true;
        };
        // SAFETY: `GetForegroundWindow` returns the current foreground HWND.
        unsafe { GetForegroundWindow() == hwnd }
    }

    pub fn is_hotkey_held(spec: HotkeySpec) -> bool {
        fn down(vk: u32) -> bool {
            // SAFETY: `GetAsyncKeyState` takes a virtual-key code and has no pointer args.
            (unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000) != 0
        }
        if !down(key_to_vk(spec.key)) {
            return false;
        }
        if spec.ctrl && !down(VK_CONTROL as u32) {
            return false;
        }
        if spec.alt && !down(VK_MENU as u32) {
            return false;
        }
        if spec.shift && !down(VK_SHIFT as u32) {
            return false;
        }
        if spec.win && !(down(VK_LWIN as u32) || down(VK_RWIN as u32)) {
            return false;
        }
        true
    }
}

#[cfg(not(target_os = "windows"))]
mod platform {
    use super::*;

    #[derive(Clone)]
    pub struct HotkeyHandle {
        spec: Arc<Mutex<HotkeySpec>>,
        enabled: Arc<AtomicBool>,
    }

    impl HotkeyHandle {
        pub fn update(&self, enabled: bool, spec: HotkeySpec) {
            self.enabled.store(enabled, Ordering::Release);
            if let Ok(mut guard) = self.spec.lock() {
                *guard = spec;
            }
        }

        pub fn current_spec(&self) -> HotkeySpec {
            self.spec.lock().map(|g| *g).unwrap_or_default()
        }
    }

    pub fn spawn_hotkey_listener<F>(
        initial_enabled: bool,
        initial_spec: HotkeySpec,
        _on_trigger: F,
    ) -> HotkeyHandle
    where
        F: Fn() + Send + 'static,
    {
        HotkeyHandle {
            spec: Arc::new(Mutex::new(initial_spec)),
            enabled: Arc::new(AtomicBool::new(initial_enabled)),
        }
    }

    pub fn cursor_pos() -> Option<(i32, i32)> {
        None
    }

    pub fn monitor_work_area(_pt: (i32, i32)) -> Option<(i32, i32, i32, i32)> {
        None
    }

    pub fn primary_monitor_work_area() -> Option<(i32, i32, i32, i32)> {
        None
    }

    pub fn configure_overlay_window(_window: &slint::Window) {}

    pub fn configure_pinned_overlay_window(_window: &slint::Window, _x: i32, _y: i32) {}

    pub fn move_pinned_overlay_window(_window: &slint::Window, _x: i32, _y: i32) {}

    pub fn is_left_mouse_button_down() -> bool {
        false
    }

    pub fn is_overlay_foreground(_window: &slint::Window) -> bool {
        true
    }

    pub fn is_hotkey_held(_spec: HotkeySpec) -> bool {
        false
    }
}

pub use platform::{
    configure_overlay_window, configure_pinned_overlay_window, cursor_pos, is_hotkey_held,
    is_left_mouse_button_down, is_overlay_foreground, monitor_work_area,
    move_pinned_overlay_window, primary_monitor_work_area, spawn_hotkey_listener,
};
