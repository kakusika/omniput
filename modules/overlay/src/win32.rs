//! Platform hotkey, cursor position, monitor bounds, and overlay window styling.
//!
//! On Windows, registers `Ctrl+Alt+Space` globally via `RegisterHotKey` on a
//! dedicated message thread, reads cursor coordinates with `GetCursorPos`,
//! queries monitor work area for edge clamping, applies `WS_EX_TOOLWINDOW` to
//! hide from taskbar/Alt+Tab, and polls `GetAsyncKeyState` / `GetForegroundWindow`.

#[cfg(target_os = "windows")]
mod platform {
    use std::ptr::null_mut;

    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, RegisterHotKey, VK_CONTROL,
        VK_MENU, VK_SPACE,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetCursorPos, GetForegroundWindow, GetMessageW, GetWindowLongPtrW,
        HWND_TOPMOST, MSG, SWP_FRAMECHANGED, SWP_NOMOVE, SWP_NOSIZE, SetForegroundWindow,
        SetWindowLongPtrW, SetWindowPos, WM_HOTKEY, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
    };

    const HOTKEY_ID: i32 = 1;

    fn hwnd_from_slint(window: &slint::Window) -> Option<HWND> {
        let handle = window.window_handle();
        let raw = handle.window_handle().ok()?.as_raw();
        match raw {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get() as HWND),
            _ => None,
        }
    }

    pub fn spawn_hotkey_listener<F>(on_trigger: F)
    where
        F: Fn() + Send + 'static,
    {
        std::thread::Builder::new()
            .name("overlay-hotkey".into())
            .spawn(move || {
                // SAFETY: `RegisterHotKey` with null HWND associates the hotkey
                // with the current thread's message queue, which we pump below.
                let ok = unsafe {
                    RegisterHotKey(
                        null_mut(),
                        HOTKEY_ID,
                        MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
                        VK_SPACE as u32,
                    )
                };
                if ok == 0 {
                    eprintln!("omniput-overlay: failed to register Ctrl+Alt+Space hotkey");
                    return;
                }
                let mut msg: MSG = unsafe { std::mem::zeroed() };
                // SAFETY: `GetMessageW` writes into a valid stack `MSG` for this thread's queue.
                while unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } > 0 {
                    if msg.message == WM_HOTKEY && msg.wParam as i32 == HOTKEY_ID {
                        on_trigger();
                    }
                }
            })
            .expect("failed to spawn hotkey thread");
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

    pub fn is_overlay_foreground(window: &slint::Window) -> bool {
        let Some(hwnd) = hwnd_from_slint(window) else {
            return true;
        };
        // SAFETY: `GetForegroundWindow` returns the current foreground HWND.
        unsafe { GetForegroundWindow() == hwnd }
    }

    pub fn is_hotkey_held() -> bool {
        fn down(vk: u16) -> bool {
            // SAFETY: `GetAsyncKeyState` takes a virtual-key code and has no pointer args.
            (unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000) != 0
        }
        down(VK_SPACE) && down(VK_CONTROL) && down(VK_MENU)
    }
}

#[cfg(not(target_os = "windows"))]
mod platform {
    pub fn spawn_hotkey_listener<F>(_on_trigger: F)
    where
        F: Fn() + Send + 'static,
    {
    }

    pub fn cursor_pos() -> Option<(i32, i32)> {
        None
    }

    pub fn monitor_work_area(_pt: (i32, i32)) -> Option<(i32, i32, i32, i32)> {
        None
    }

    pub fn configure_overlay_window(_window: &slint::Window) {}

    pub fn is_overlay_foreground(_window: &slint::Window) -> bool {
        true
    }

    pub fn is_hotkey_held() -> bool {
        false
    }
}

pub use platform::{
    configure_overlay_window, cursor_pos, is_hotkey_held, is_overlay_foreground,
    monitor_work_area, spawn_hotkey_listener,
};
