//! Platform hotkey, cursor position, monitor bounds, and overlay window styling.
//!
//! On Windows, registers the configured global hotkey via `RegisterHotKey` on a
//! dedicated message thread, supports dynamic re-registration when `overlay:`
//! config changes, reads cursor coordinates with `GetCursorPos`, queries monitor
//! work area for edge clamping, applies `WS_EX_TOOLWINDOW` to hide from
//! taskbar/Alt+Tab, and polls `GetAsyncKeyState` / `GetForegroundWindow`.
//! Overlay windows route pen pointer messages to `DefWindowProcW` so the pen
//! keeps driving the system cursor over them (see `route_pen_to_default_proc`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::config::HotkeySpec;

#[cfg(target_os = "windows")]
mod platform {
    use std::io;
    use std::ptr::null_mut;
    use std::sync::{OnceLock, mpsc};
    use std::time::{Duration, Instant};

    use omniput_module_sdk::control::{
        DEFAULT_CONTROL_TIMEOUT_MS, send_copydata_command, spawn_copydata_listener,
    };
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    };
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
        UnregisterHotKey, VK_CONTROL, VK_ESCAPE, VK_F1, VK_LBUTTON, VK_LWIN, VK_MENU, VK_RETURN,
        VK_RWIN, VK_SHIFT, VK_SPACE, VK_TAB,
    };
    use windows_sys::Win32::UI::Input::Pointer::{GetPointerInfo, GetPointerType, POINTER_INFO};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, DefWindowProcW, GWL_EXSTYLE, GWLP_WNDPROC, GetCursorPos,
        GetForegroundWindow, GetMessageW, GetPropW, GetWindowLongPtrW, HWND_TOPMOST, MSG,
        PM_NOREMOVE, POINTER_INPUT_TYPE, PT_PEN, PeekMessageW, PostThreadMessageW, RemovePropW,
        SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
        SetForegroundWindow, SetPropW, SetWindowLongPtrW, SetWindowPos, WM_APP, WM_HOTKEY,
        WM_NCDESTROY, WM_NCPOINTERDOWN, WM_NCPOINTERUP, WM_NCPOINTERUPDATE, WM_POINTERACTIVATE,
        WM_POINTERCAPTURECHANGED, WM_POINTERDOWN, WM_POINTERENTER, WM_POINTERHWHEEL,
        WM_POINTERLEAVE, WM_POINTERUP, WM_POINTERUPDATE, WM_POINTERWHEEL, WNDPROC,
        WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    };

    use super::*;
    use crate::config::HotkeyKey;

    const WM_APP_RELOAD_HOTKEY: u32 = WM_APP + 1;
    pub const CONTROL_WINDOW_CLASS_NAME: &str = "OmniputOverlayControlWindow";
    const COPYDATA_CONTROL_CMD: usize = 0x4F50_4F56; // "OPOV"

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn spawn_control_listener<F>(on_command: F)
    where
        F: Fn(String) + Send + Sync + 'static,
    {
        spawn_copydata_listener(
            "overlay-control",
            CONTROL_WINDOW_CLASS_NAME,
            COPYDATA_CONTROL_CMD,
            on_command,
        );
    }

    pub fn send_control_command_to_running_instance(command: &str) -> io::Result<()> {
        send_copydata_command(
            CONTROL_WINDOW_CLASS_NAME,
            COPYDATA_CONTROL_CMD,
            command,
            DEFAULT_CONTROL_TIMEOUT_MS,
        )
    }

    #[derive(Clone)]
    pub struct HotkeyHandle {
        thread_id: u32,
        hotkeys: Arc<Mutex<Vec<(String, HotkeySpec)>>>,
        enabled: Arc<AtomicBool>,
    }

    impl HotkeyHandle {
        pub fn update(&self, enabled: bool, hotkeys: Vec<(String, HotkeySpec)>) {
            self.enabled.store(enabled, Ordering::Release);
            if let Ok(mut guard) = self.hotkeys.lock() {
                *guard = hotkeys;
            }
            if self.thread_id != 0 {
                // SAFETY: `self.thread_id` is the dedicated hotkey message thread ID.
                unsafe {
                    PostThreadMessageW(self.thread_id, WM_APP_RELOAD_HOTKEY, 0, 0);
                }
            }
        }

        pub fn spec_for(&self, overlay_id: &str) -> Option<HotkeySpec> {
            self.hotkeys
                .lock()
                .ok()
                .and_then(|g| g.iter().find(|(id, _)| id == overlay_id).map(|(_, s)| *s))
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

    fn register_spec(hotkey_id: i32, overlay_id: &str, spec: HotkeySpec) -> bool {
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
        let ok = unsafe { RegisterHotKey(null_mut(), hotkey_id, mods, vk) };
        if ok == 0 {
            eprintln!("omniput-overlay: failed to register hotkey for '{overlay_id}' ({spec:?})");
            false
        } else {
            true
        }
    }

    fn register_all(hotkeys: &[(String, HotkeySpec)]) -> Vec<(i32, String)> {
        let mut registered = Vec::with_capacity(hotkeys.len());
        for (idx, (overlay_id, spec)) in hotkeys.iter().enumerate() {
            let hk_id = (idx as i32) + 1;
            if register_spec(hk_id, overlay_id, *spec) {
                registered.push((hk_id, overlay_id.clone()));
            }
        }
        registered
    }

    fn unregister_all(registered: &mut Vec<(i32, String)>) {
        for (hk_id, _) in registered.drain(..) {
            // SAFETY: Unregisters hotkey owned by this thread.
            unsafe {
                UnregisterHotKey(null_mut(), hk_id);
            }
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
        initial_hotkeys: Vec<(String, HotkeySpec)>,
        on_trigger: F,
    ) -> HotkeyHandle
    where
        F: Fn(String) + Send + 'static,
    {
        let hotkeys_arc = Arc::new(Mutex::new(initial_hotkeys));
        let enabled_arc = Arc::new(AtomicBool::new(initial_enabled));
        let hotkeys_thread = Arc::clone(&hotkeys_arc);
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

                let mut registered: Vec<(i32, String)> = Vec::new();
                if enabled_thread.load(Ordering::Acquire)
                    && let Ok(guard) = hotkeys_thread.lock()
                {
                    registered = register_all(&guard);
                }

                let mut msg: MSG = unsafe { std::mem::zeroed() };
                // SAFETY: `GetMessageW` writes into a valid stack `MSG` for this thread's queue.
                while unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } > 0 {
                    if msg.message == WM_HOTKEY {
                        let hk_id = msg.wParam as i32;
                        if enabled_thread.load(Ordering::Acquire)
                            && let Some((_, overlay_id)) =
                                registered.iter().find(|(id, _)| *id == hk_id)
                        {
                            on_trigger(overlay_id.clone());
                        }
                    } else if msg.message == WM_APP_RELOAD_HOTKEY {
                        unregister_all(&mut registered);
                        if enabled_thread.load(Ordering::Acquire)
                            && let Ok(guard) = hotkeys_thread.lock()
                        {
                            registered = register_all(&guard);
                        }
                    }
                }
                unregister_all(&mut registered);
            })
            .expect("failed to spawn hotkey thread");

        let thread_id = tid_rx.recv().unwrap_or(0);
        HotkeyHandle {
            thread_id,
            hotkeys: hotkeys_arc,
            enabled: enabled_arc,
        }
    }

    pub fn cursor_pos() -> Option<(i32, i32)> {
        let mut pt = POINT { x: 0, y: 0 };
        // SAFETY: `pt` is a valid out-pointer.
        let ok = unsafe { GetCursorPos(&mut pt) };
        if ok != 0 { Some((pt.x, pt.y)) } else { None }
    }

    const PEN_POS_TTL: Duration = Duration::from_millis(100);

    static PEN_POINTER_POS: OnceLock<Mutex<Option<(i32, i32, Instant)>>> = OnceLock::new();

    fn pen_pointer_pos_store() -> &'static Mutex<Option<(i32, i32, Instant)>> {
        PEN_POINTER_POS.get_or_init(|| Mutex::new(None))
    }

    fn record_pen_pointer_pos(pointer_id: u32, msg: u32) {
        if msg == WM_POINTERLEAVE || msg == WM_POINTERCAPTURECHANGED {
            if let Ok(mut guard) = pen_pointer_pos_store().lock() {
                *guard = None;
            }
            return;
        }
        // SAFETY: `POINTER_INFO` is a plain Win32 struct zero-initialized before
        // `GetPointerInfo` populates it.
        let mut info: POINTER_INFO = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a valid out-pointer for `GetPointerInfo`.
        let ok = unsafe { GetPointerInfo(pointer_id, &mut info) };
        if ok != 0
            && let Ok(mut guard) = pen_pointer_pos_store().lock()
        {
            *guard = Some((info.ptPixelLocation.x, info.ptPixelLocation.y, Instant::now()));
        }
    }

    /// Returns the most recent pen pointer screen position if a `PT_PEN`
    /// message arrived recently, falling back to `GetCursorPos`.
    pub fn effective_cursor_pos() -> Option<(i32, i32)> {
        if let Ok(guard) = pen_pointer_pos_store().lock()
            && let Some((x, y, at)) = *guard
            && at.elapsed() <= PEN_POS_TTL
        {
            return Some((x, y));
        }
        cursor_pos()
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

    /// Window property that holds the window procedure replaced by
    /// [`route_pen_to_default_proc`].
    const PEN_PREV_WNDPROC_PROP: &str = "OmniputOverlayPenPrevWndProc";

    fn pen_prev_wndproc_prop() -> *const u16 {
        static NAME: OnceLock<Vec<u16>> = OnceLock::new();
        NAME.get_or_init(|| to_wide_null(PEN_PREV_WNDPROC_PROP))
            .as_ptr()
    }

    /// Pointer messages whose `wParam` low word carries the pointer id.
    fn is_pointer_id_message(msg: u32) -> bool {
        matches!(
            msg,
            WM_NCPOINTERUPDATE
                | WM_NCPOINTERDOWN
                | WM_NCPOINTERUP
                | WM_POINTERUPDATE
                | WM_POINTERDOWN
                | WM_POINTERUP
                | WM_POINTERENTER
                | WM_POINTERLEAVE
                | WM_POINTERACTIVATE
                | WM_POINTERCAPTURECHANGED
                | WM_POINTERWHEEL
                | WM_POINTERHWHEEL
        )
    }

    fn is_pen_pointer(wparam: WPARAM) -> bool {
        let pointer_id = (wparam & 0xFFFF) as u32;
        let mut pointer_type: POINTER_INPUT_TYPE = 0;
        // SAFETY: `pointer_type` is a valid out-pointer; an unknown id just fails.
        let ok = unsafe { GetPointerType(pointer_id, &mut pointer_type) };
        ok != 0 && pointer_type == PT_PEN
    }

    unsafe extern "system" fn pen_as_mouse_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // SAFETY: the property was set by `route_pen_to_default_proc` to the
        // window procedure it replaced; a null handle maps to `None`.
        let prev: WNDPROC = unsafe {
            std::mem::transmute::<HANDLE, WNDPROC>(GetPropW(hwnd, pen_prev_wndproc_prop()))
        };
        let Some(prev_fn) = prev else {
            // SAFETY: Standard fallback window procedure.
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        };
        if msg == WM_NCDESTROY {
            // SAFETY: `hwnd` is the live window being destroyed on its own
            // thread; restoring its original procedure undoes the install.
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_WNDPROC, prev_fn as usize as isize);
                RemovePropW(hwnd, pen_prev_wndproc_prop());
            }
        } else if is_pointer_id_message(msg) && is_pen_pointer(wparam) {
            record_pen_pointer_pos((wparam & 0xFFFF) as u32, msg);
            // SAFETY: Default processing promotes the pen to mouse input.
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        }
        // SAFETY: `prev` is the window procedure this window had before.
        unsafe { CallWindowProcW(prev, hwnd, msg, wparam, lparam) }
    }

    /// Sends every pen pointer message of `hwnd` straight to `DefWindowProcW`.
    ///
    /// winit turns pen `WM_POINTER*` messages into touch events and returns
    /// without calling `DefWindowProcW`, so Windows never promotes the pen to
    /// mouse input over its windows: the system cursor stops following the
    /// pen and `GetCursorPos` goes stale. The overlay reads the pointer from
    /// the system cursor, so over its windows the pen must stay a mouse.
    /// Every pen message is routed this way, never a subset, because mixing
    /// handled and unhandled messages of one pointer is undefined. Touch and
    /// everything else still reach winit. Installing twice is a no-op, and the
    /// original procedure is restored on `WM_NCDESTROY`.
    fn route_pen_to_default_proc(hwnd: HWND) {
        let prop = pen_prev_wndproc_prop();
        // SAFETY: `hwnd` is a live window owned by this thread. The property
        // is set before the procedure is swapped, so the new procedure always
        // finds the one it replaced.
        unsafe {
            if !GetPropW(hwnd, prop).is_null() {
                return;
            }
            let prev = GetWindowLongPtrW(hwnd, GWLP_WNDPROC);
            if prev == 0 || SetPropW(hwnd, prop, prev as HANDLE) == 0 {
                return;
            }
            let wnd_proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT =
                pen_as_mouse_wnd_proc;
            if SetWindowLongPtrW(hwnd, GWLP_WNDPROC, wnd_proc as usize as isize) == 0 {
                RemovePropW(hwnd, prop);
            }
        }
    }

    /// Installs pen-to-mouse routing on `window` if its native HWND exists.
    pub fn install_pen_routing(window: &slint::Window) {
        if let Some(hwnd) = hwnd_from_slint(window) {
            route_pen_to_default_proc(hwnd);
        }
    }

    pub fn configure_overlay_window(window: &slint::Window) {
        let Some(hwnd) = hwnd_from_slint(window) else {
            return;
        };
        route_pen_to_default_proc(hwnd);
        // SAFETY: `hwnd` is a valid Win32 window handle owned by this thread.
        unsafe {
            let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let next_style = (ex_style | WS_EX_TOOLWINDOW as isize) & !(WS_EX_APPWINDOW as isize);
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
        route_pen_to_default_proc(hwnd);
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

    /// Moves and resizes a persistent pinned HUD window without stealing
    /// keyboard focus or disturbing its z-order.
    pub fn set_pinned_window_bounds(
        window: &slint::Window,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) {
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
                width.max(1),
                height.max(1),
                SWP_NOACTIVATE | SWP_NOZORDER,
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
        hotkeys: Arc<Mutex<Vec<(String, HotkeySpec)>>>,
        enabled: Arc<AtomicBool>,
    }

    impl HotkeyHandle {
        pub fn update(&self, enabled: bool, hotkeys: Vec<(String, HotkeySpec)>) {
            self.enabled.store(enabled, Ordering::Release);
            if let Ok(mut guard) = self.hotkeys.lock() {
                *guard = hotkeys;
            }
        }

        pub fn spec_for(&self, overlay_id: &str) -> Option<HotkeySpec> {
            self.hotkeys
                .lock()
                .ok()
                .and_then(|g| g.iter().find(|(id, _)| id == overlay_id).map(|(_, s)| *s))
        }
    }

    pub fn spawn_hotkey_listener<F>(
        initial_enabled: bool,
        initial_hotkeys: Vec<(String, HotkeySpec)>,
        _on_trigger: F,
    ) -> HotkeyHandle
    where
        F: Fn(String) + Send + 'static,
    {
        HotkeyHandle {
            hotkeys: Arc::new(Mutex::new(initial_hotkeys)),
            enabled: Arc::new(AtomicBool::new(initial_enabled)),
        }
    }

    pub fn cursor_pos() -> Option<(i32, i32)> {
        None
    }

    pub fn effective_cursor_pos() -> Option<(i32, i32)> {
        None
    }

    pub fn install_pen_routing(_window: &slint::Window) {}

    pub fn monitor_work_area(_pt: (i32, i32)) -> Option<(i32, i32, i32, i32)> {
        None
    }

    pub fn primary_monitor_work_area() -> Option<(i32, i32, i32, i32)> {
        None
    }

    pub fn configure_overlay_window(_window: &slint::Window) {}

    pub fn configure_pinned_overlay_window(_window: &slint::Window, _x: i32, _y: i32) {}

    pub fn move_pinned_overlay_window(_window: &slint::Window, _x: i32, _y: i32) {}

    pub fn set_pinned_window_bounds(
        _window: &slint::Window,
        _x: i32,
        _y: i32,
        _width: i32,
        _height: i32,
    ) {
    }

    pub fn is_left_mouse_button_down() -> bool {
        false
    }

    pub fn is_overlay_foreground(_window: &slint::Window) -> bool {
        true
    }

    pub fn spawn_control_listener<F>(_on_command: F)
    where
        F: Fn(String) + Send + Sync + 'static,
    {
    }

    pub fn send_control_command_to_running_instance(_command: &str) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "control window is only supported on Windows",
        ))
    }

    pub fn is_hotkey_held(_spec: HotkeySpec) -> bool {
        false
    }
}

pub use platform::{
    HotkeyHandle, configure_overlay_window, configure_pinned_overlay_window, cursor_pos,
    effective_cursor_pos, install_pen_routing, is_hotkey_held, is_left_mouse_button_down,
    is_overlay_foreground, monitor_work_area, move_pinned_overlay_window,
    primary_monitor_work_area, send_control_command_to_running_instance, set_pinned_window_bounds,
    spawn_control_listener, spawn_hotkey_listener,
};
