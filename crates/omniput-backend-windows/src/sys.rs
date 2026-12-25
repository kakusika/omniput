//! Isolated Win32 FFI boundary for `omniput-backend-windows`.
//!
//! This is the **only** module in the crate where `unsafe_code` is allowed
//! (`unsafe_op_in_unsafe_fn` remains `deny`). Every Win32 API call is wrapped
//! in a small safe function or RAII guard, and every `unsafe` block carries a
//! `// SAFETY:` justification.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::marker::PhantomData;
use std::mem::{size_of, size_of_val};
use std::net::UdpSocket;
use std::os::windows::io::AsRawSocket;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use omniput_backend::{KeyRepeat, ScreenOutput, WindowsPointerSettings};
use omniput_proto::ButtonCode;
use windows_sys::Win32::Devices::HumanInterfaceDevice::{
    HID_USAGE_GENERIC_KEYBOARD, HID_USAGE_GENERIC_MOUSE, HID_USAGE_PAGE_GENERIC,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_HOOK_HANDLE, ERROR_IO_PENDING,
    ERROR_OPERATION_ABORTED, GetLastError, HANDLE, HMODULE, HWND, INVALID_HANDLE_VALUE, LPARAM,
    LRESULT, NO_ERROR, POINT, RECT, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    CancelMibChangeNotify2, MIB_IPINTERFACE_ROW, MIB_NOTIFICATION_TYPE, MIB_UNICASTIPADDRESS_ROW,
    NotifyIpInterfaceChange, NotifyUnicastIpAddressChange,
};
use windows_sys::Win32::Networking::WinSock::{
    AF_UNSPEC, SIO_UDP_CONNRESET, SOCKET, SOCKET_ERROR, WSAGetLastError, WSAIoctl,
};
use windows_sys::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL,
    TOKEN_QUERY, TokenIntegrityLevel, TokenUIAccess,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
    FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
    FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_INFORMATION, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING, ReadDirectoryChangesW,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_READOBJECTS, GetUserObjectInformationW, HDESK, OpenInputDesktop, UOI_NAME,
};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, GetCurrentThreadId, INFINITE, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION, ResetEvent, SetEvent, WaitForMultipleObjects,
    WaitForSingleObject,
};
use windows_sys::Win32::System::WindowsProgramming::{
    QueryInterruptTime, QueryUnbiasedInterruptTime,
};
use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    GetDpiForMonitor, MDT_EFFECTIVE_DPI, SetThreadDpiAwarenessContext,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL,
    MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
};
use windows_sys::Win32::UI::Input::{
    GetRawInputData, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RAWMOUSE,
    RID_INPUT, RIDEV_INPUTSINK, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    EVENT_SYSTEM_DESKTOPSWITCH, EVENT_SYSTEM_FOREGROUND, GetCursorPos, GetForegroundWindow,
    GetMessageW, GetWindowThreadProcessId, HHOOK, HWND_TOPMOST, KBDLLHOOKSTRUCT, KillTimer,
    LLKHF_INJECTED, LLKHF_LOWER_IL_INJECTED, LLKHF_UP, LLMHF_INJECTED, LLMHF_LOWER_IL_INJECTED,
    LWA_ALPHA, MA_NOACTIVATE, MONITORINFOF_PRIMARY, MSG, MSLLHOOKSTRUCT, PBT_APMRESUMEAUTOMATIC,
    PBT_APMRESUMESTANDBY, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, PM_NOREMOVE, PM_REMOVE,
    PeekMessageW, PostMessageW, PostQuitMessage, PostThreadMessageW, RegisterClassExW,
    SPI_GETKEYBOARDDELAY, SPI_GETKEYBOARDSPEED, SPI_GETMOUSE, SPI_GETMOUSESPEED, SPI_SETMOUSE,
    SPI_SETMOUSESPEED, SW_HIDE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetCursor, SetCursorPos,
    SetLayeredWindowAttributes, SetTimer, SetWindowPos, SetWindowsHookExW, ShowWindow,
    SystemParametersInfoW, TranslateMessage, UnhookWindowsHookEx, UnregisterClassW, WH_KEYBOARD_LL,
    WH_MOUSE_LL, WINEVENT_OUTOFCONTEXT, WM_APP, WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE,
    WM_ENDSESSION, WM_INPUT, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN,
    WM_MBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_POWERBROADCAST,
    WM_QUERYENDSESSION, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SETTINGCHANGE,
    WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WM_WTSSESSION_CHANGE, WM_XBUTTONDOWN, WM_XBUTTONUP,
    WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    WTS_CONSOLE_CONNECT, WTS_CONSOLE_DISCONNECT, WTS_REMOTE_CONNECT, WTS_REMOTE_DISCONNECT,
    WTS_SESSION_LOCK, WTS_SESSION_LOGOFF, WTS_SESSION_UNLOCK,
};

use crate::error::WindowsError;
use crate::geometry::MonitorRect;
use crate::scancode::{WinMouseButton, xbutton_to_evdev};
use crate::state::{
    ForegroundIntegrityVerdict, HookReinstallTracker, InputDesktopState, IntegrityReadError,
    ProcessPrivilege, classify_desktop_query, evaluate_foreground_integrity,
    windows_key_repeat_from_spi,
};

const HC_ACTION_I32: i32 = 0;

/// Custom window messages posted to the dedicated capture thread's window.
pub const WM_APP_GRAB: u32 = WM_APP + 1;
pub const WM_APP_RELEASE: u32 = WM_APP + 2;
pub const WM_APP_QUIT: u32 = WM_APP + 3;
pub const WM_APP_REINSTALL_HOOKS: u32 = WM_APP + 4;

/// Custom window message posted to wake/stop the environment-reader window.
pub const WM_APP_ENV_QUIT: u32 = WM_APP + 10;

/// Custom thread messages posted to the foreground-integrity monitor thread.
pub const WM_APP_FG_CHECK: u32 = WM_APP + 20;
pub const WM_APP_FG_QUIT: u32 = WM_APP + 21;

const ENV_FALLBACK_TIMER_ID: usize = 1;
const REINSTALL_TIMER_ID: usize = 2;
const ENV_FALLBACK_POLL_MS: u32 = 30_000;

/// Safe handle wrapper for a Win32 auto-reset synchronization event.
pub struct WinEvent {
    handle: usize,
}

impl WinEvent {
    /// Creates an unnamed, auto-reset, initially non-signaled Win32 event.
    pub fn new_auto_reset() -> Result<Self, WindowsError> {
        // SAFETY: Passing null security attributes and name creates a private unnamed event.
        let handle = unsafe { CreateEventW(null(), 0, 0, null()) };
        if handle.is_null() {
            return Err(win32_err("CreateEventW"));
        }
        Ok(Self {
            handle: handle as usize,
        })
    }

    /// Signals the event.
    pub fn signal(&self) {
        // SAFETY: `self.handle` is a valid event handle owned by `Self` until drop.
        unsafe {
            SetEvent(self.handle as HANDLE);
        }
    }

    /// Waits up to `timeout` (or indefinitely if `None`) for the event to be
    /// signaled. Returns `Ok(true)` if signaled, `Ok(false)` on timeout.
    pub fn wait(&self, timeout: Option<Duration>) -> Result<bool, WindowsError> {
        let ms = match timeout {
            Some(d) => d.as_millis().min(u128::from(INFINITE - 1)) as u32,
            None => INFINITE,
        };
        // SAFETY: `self.handle` is a valid event handle owned by `Self`.
        let res = unsafe { WaitForSingleObject(self.handle as HANDLE, ms) };
        if res == WAIT_OBJECT_0 {
            Ok(true)
        } else if res == WAIT_TIMEOUT {
            Ok(false)
        } else {
            Err(win32_err("WaitForSingleObject"))
        }
    }
}

impl Drop for WinEvent {
    fn drop(&mut self) {
        if self.handle != 0 {
            // SAFETY: `self.handle` was returned by `CreateEventW` and is closed once on drop.
            unsafe {
                CloseHandle(self.handle as HANDLE);
            }
            self.handle = 0;
        }
    }
}

/// Safe `Copy + Send + Sync` token representing the capture thread's `HWND`.
#[derive(Debug, Clone, Copy)]
pub struct WindowHandle(usize);

impl WindowHandle {
    /// Posts a `WM_APP_*` command to the capture window.
    pub fn post_command(self, msg: u32) -> Result<(), WindowsError> {
        if self.0 == 0 {
            return Err(WindowsError::ThreadExited);
        }
        // SAFETY: `self.0` holds a live `HWND` created on the capture thread; `PostMessageW` is thread-safe.
        let ok = unsafe { PostMessageW(self.0 as HWND, msg, 0, 0) };
        if ok == 0 {
            Err(win32_err("PostMessageW"))
        } else {
            Ok(())
        }
    }
}

/// Callbacks invoked synchronously on the dedicated Win32 capture thread.
pub trait CaptureEventSink: Send + Sync {
    /// Handles a non-injected `WH_KEYBOARD_LL` event; returns `true` to suppress.
    fn on_ll_key(&self, scan: u32, flags: u32, vk: u32, pressed: bool) -> bool;
    /// Handles a `WH_MOUSE_LL` `WM_MOUSEMOVE`; returns `true` to suppress.
    fn on_ll_mouse_move(&self, x: i32, y: i32, injected: bool) -> bool;
    /// Handles a `WH_MOUSE_LL` button event; returns `true` to suppress.
    fn on_ll_mouse_button(&self, button: ButtonCode, pressed: bool) -> bool;
    /// Handles a `WH_MOUSE_LL` wheel event; returns `true` to suppress.
    fn on_ll_mouse_wheel(&self, vertical: i32, horizontal: i32) -> bool;
    /// Handles Raw Input `RIM_TYPEMOUSE`.
    fn on_raw_mouse(&self, hdevice_nonzero: bool, is_absolute: bool, dx: i32, dy: i32);
    /// Handles Raw Input `RIM_TYPEKEYBOARD`.
    fn on_raw_keyboard(&self, hdevice_nonzero: bool);
    /// Handles `WM_DISPLAYCHANGE`.
    fn on_display_changed(&self);
    /// Returns `true` when an exclusive grab is active.
    fn is_grabbed(&self) -> bool;
    /// Returns `true` when this PC is remotely controlled (injected moves should
    /// feed return-edge detection while ungrabbed).
    fn is_controlled(&self) -> bool;
    /// Reads grab confinement coordinates `(cx, cy)` and updates grab state.
    fn take_grab_request(&self) -> (i32, i32);
    /// Reads release nudge coordinates, clears grab state, and returns optional `(nx, ny)`.
    fn take_release_request(&self) -> Option<(i32, i32)>;
    /// Marks grab/release command completion with `ok`.
    fn complete_command(&self, ok: bool);
    /// Returns `true` if `WM_INPUT` detected silent hook removal (regardless of grab state).
    fn take_hook_reinstall_needed(&self) -> bool;
    /// Requests a hook reinstallation (e.g. from a retry backoff timer).
    fn request_hook_reinstall(&self);
    /// Resets hook timestamps/state after a successful hook reinstall.
    fn on_hooks_reinstalled(&self);
    /// Handles `WM_POWERBROADCAST(PBT_APMSUSPEND)`.
    fn on_power_suspend(&self);
    /// Handles `WM_POWERBROADCAST(PBT_APMRESUME*)`.
    fn on_power_resume(&self);
    /// Handles `WM_WTSSESSION_CHANGE` lock/disconnect/logoff.
    fn on_session_lock_or_disconnect(&self);
    /// Handles `WM_WTSSESSION_CHANGE` unlock/connect.
    fn on_session_unlock_or_connect(&self);
    /// Handles `WM_ENDSESSION` (`wParam != 0`).
    fn on_end_session(&self);
    /// Returns `true` when the interactive user desktop is locked or switched
    /// away to a secure desktop, so background hook-reinstall backoff should wait.
    fn is_desktop_unavailable(&self) -> bool;
    /// Atomically consumes a request to reset the hook-reinstall retry counter
    /// (e.g. upon session unlock or returning from the secure desktop).
    fn take_reinstall_tracker_reset(&self) -> bool;
    /// Records a fatal hook-reinstall failure once retries are exhausted.
    fn set_fatal_reinstall_error(&self, attempts: u32, err: std::io::Error);
    /// Emits a non-fatal diagnostic warning (for example when an optional
    /// notification hook degrades).
    fn warn(&self, msg: &str);
}

thread_local! {
    static SINK: RefCell<Option<Arc<dyn CaptureEventSink>>> = const { RefCell::new(None) };
    static CUR_HWND: Cell<HWND> = const { Cell::new(null_mut()) };
    static CUR_KBD_HOOK: Cell<HHOOK> = const { Cell::new(null_mut()) };
    static CUR_MOUSE_HOOK: Cell<HHOOK> = const { Cell::new(null_mut()) };
    static WTS_REGISTERED: Cell<bool> = const { Cell::new(false) };
    static CAPTURE_SHUTDOWN_REQUESTED: Cell<bool> = const { Cell::new(false) };
    static CAPTURE_UNEXPECTED_DESTROY: Cell<bool> = const { Cell::new(false) };
}

/// Disables `SIO_UDP_CONNRESET` on a bound Windows UDP socket so ICMP Port
/// Unreachable replies from dead/unreachable peers do not cause `recv_from`
/// to return spurious `WSAECONNRESET` errors.
pub fn disable_udp_connreset(socket: &UdpSocket) -> Result<(), WindowsError> {
    let new_behavior: i32 = 0; // FALSE
    let mut bytes_returned: u32 = 0;
    // SAFETY: `socket` owns a valid WinSock UDP handle for the duration of this
    // call; `new_behavior` (`BOOL`) and `bytes_returned` (`DWORD`) are valid
    // stack storage matching `SIO_UDP_CONNRESET`.
    let rc = unsafe {
        WSAIoctl(
            socket.as_raw_socket() as SOCKET,
            SIO_UDP_CONNRESET,
            (&raw const new_behavior).cast::<c_void>(),
            size_of::<i32>() as u32,
            null_mut(),
            0,
            &raw mut bytes_returned,
            null_mut(),
            None,
        )
    };
    if rc == SOCKET_ERROR {
        // SAFETY: `WSAGetLastError` reads the calling thread's Winsock error code.
        let code = unsafe { WSAGetLastError() };
        return Err(WindowsError::Win32 {
            api: "WSAIoctl(SIO_UDP_CONNRESET)",
            source: std::io::Error::from_raw_os_error(code),
        });
    }
    Ok(())
}

/// Enables per-monitor DPI v2 awareness for the calling thread so
/// `EnumDisplayMonitors`, `SetWindowPos`, and `SetCursorPos`
/// share the same physical coordinate space as `MSLLHOOKSTRUCT::pt`.
pub fn enable_per_monitor_dpi() {
    // SAFETY: `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2` and `_AWARE` are valid Win32 pseudo-handles.
    unsafe {
        if SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_null() {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE);
        }
    }
}

/// Whether any of the main mouse buttons is down right now.
pub fn mouse_button_down() -> bool {
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON].iter().any(|&button| {
        // SAFETY: no preconditions. The top bit tells the current state.
        unsafe { GetAsyncKeyState(i32::from(button)) < 0 }
    })
}

/// Returns the current cursor coordinates via `GetCursorPos`.
pub fn cursor_pos() -> Result<(i32, i32), WindowsError> {
    let mut pt = POINT { x: 0, y: 0 };
    // SAFETY: `pt` is a valid writable `POINT` on the stack.
    if unsafe { GetCursorPos(&mut pt) } == 0 {
        return Err(win32_err("GetCursorPos"));
    }
    Ok((pt.x, pt.y))
}

/// Moves the cursor to `(x, y)` in physical virtual-screen coordinates via `SetCursorPos`.
pub fn set_cursor_pos(x: i32, y: i32) -> Result<(), WindowsError> {
    // SAFETY: `SetCursorPos` takes integer virtual-screen coordinates with no pointer parameters.
    if unsafe { SetCursorPos(x, y) } == 0 {
        return Err(win32_err("SetCursorPos"));
    }
    Ok(())
}

/// Enumerates all active display monitors into `out`.
pub fn enumerate_monitors(out: &mut Vec<MonitorRect>) -> Result<(), WindowsError> {
    struct EnumCtx<'a> {
        monitors: &'a mut Vec<MonitorRect>,
        next_id: u32,
    }

    unsafe extern "system" fn enum_proc(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> i32 {
        let ctx_ptr = lparam as *mut EnumCtx<'_>;
        if ctx_ptr.is_null() {
            return 0;
        }
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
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
        // SAFETY: `hmonitor` is supplied by `EnumDisplayMonitors` and `mi.cbSize` is initialized.
        if unsafe { GetMonitorInfoW(hmonitor, &mut mi) } != 0 {
            // SAFETY: `ctx_ptr` points to the live stack `EnumCtx` inside `enumerate_monitors`.
            let ctx = unsafe { &mut *ctx_ptr };
            ctx.next_id = ctx.next_id.wrapping_add(1);
            let raw_id = (hmonitor as usize) as u32;
            let id = if raw_id != 0 { raw_id } else { ctx.next_id };
            ctx.monitors.push(MonitorRect {
                id,
                left: mi.rcMonitor.left,
                top: mi.rcMonitor.top,
                right: mi.rcMonitor.right,
                bottom: mi.rcMonitor.bottom,
                is_primary: (mi.dwFlags & MONITORINFOF_PRIMARY) != 0,
            });
        }
        1
    }

    out.clear();
    let mut ctx = EnumCtx {
        monitors: out,
        next_id: 0,
    };
    let ctx_ptr: *mut EnumCtx<'_> = &mut ctx;
    // SAFETY: `enum_proc` reads `ctx_ptr` synchronously before `EnumDisplayMonitors` returns.
    let ok = unsafe { EnumDisplayMonitors(null_mut(), null(), Some(enum_proc), ctx_ptr as LPARAM) };
    if ok == 0 {
        return Err(win32_err("EnumDisplayMonitors"));
    }
    Ok(())
}

/// Reads the Windows OS pointer speed (`1..=20`, `SPI_GETMOUSESPEED`) and
/// "Enhance pointer precision" acceleration settings (`SPI_GETMOUSE`) read-only.
pub fn read_pointer_settings() -> Result<WindowsPointerSettings, WindowsError> {
    let mut speed: u32 = 10;
    // SAFETY: `speed` is a valid writable `u32` on the stack as required by `SPI_GETMOUSESPEED`.
    let ok_speed = unsafe {
        SystemParametersInfoW(
            SPI_GETMOUSESPEED,
            0,
            (&mut speed as *mut u32).cast::<c_void>(),
            0,
        )
    };
    if ok_speed == 0 {
        return Err(win32_err("SystemParametersInfoW(SPI_GETMOUSESPEED)"));
    }

    let mut mouse_params = [0i32; 3];
    // SAFETY: `mouse_params` is a 3-element `i32` array as required by `SPI_GETMOUSE`.
    let ok_mouse = unsafe {
        SystemParametersInfoW(
            SPI_GETMOUSE,
            0,
            mouse_params.as_mut_ptr().cast::<c_void>(),
            0,
        )
    };
    if ok_mouse == 0 {
        return Err(win32_err("SystemParametersInfoW(SPI_GETMOUSE)"));
    }

    Ok(WindowsPointerSettings {
        speed,
        enhance_pointer_precision: mouse_params[2] != 0,
        threshold1: mouse_params[0],
        threshold2: mouse_params[1],
    })
}

/// Reads the Windows OS keyboard auto-repeat delay (`SPI_GETKEYBOARDDELAY`, `0..=3`)
/// and speed (`SPI_GETKEYBOARDSPEED`, `0..=31`) read-only.
pub fn read_keyboard_repeat() -> Result<KeyRepeat, WindowsError> {
    let mut delay: i32 = 1;
    // SAFETY: `delay` is a valid writable `i32` on the stack as required by
    // `SPI_GETKEYBOARDDELAY`.
    let ok_delay = unsafe {
        SystemParametersInfoW(
            SPI_GETKEYBOARDDELAY,
            0,
            (&mut delay as *mut i32).cast::<c_void>(),
            0,
        )
    };
    if ok_delay == 0 {
        return Err(win32_err("SystemParametersInfoW(SPI_GETKEYBOARDDELAY)"));
    }

    let mut speed: u32 = 31;
    // SAFETY: `speed` is a valid writable `u32` on the stack as required by
    // `SPI_GETKEYBOARDSPEED`.
    let ok_speed = unsafe {
        SystemParametersInfoW(
            SPI_GETKEYBOARDSPEED,
            0,
            (&mut speed as *mut u32).cast::<c_void>(),
            0,
        )
    };
    if ok_speed == 0 {
        return Err(win32_err("SystemParametersInfoW(SPI_GETKEYBOARDSPEED)"));
    }

    Ok(windows_key_repeat_from_spi(delay.max(0) as u32, speed))
}

/// Enumerates active Windows display monitors with physical bounds and effective DPI.
pub fn enumerate_monitor_outputs(out: &mut Vec<ScreenOutput>) -> Result<(), WindowsError> {
    struct EnumCtx<'a> {
        outputs: &'a mut Vec<ScreenOutput>,
        next_idx: u32,
    }

    unsafe extern "system" fn enum_proc(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> i32 {
        let ctx_ptr = lparam as *mut EnumCtx<'_>;
        if ctx_ptr.is_null() {
            return 0;
        }
        let mut mi = MONITORINFOEXW {
            monitorInfo: MONITORINFO {
                cbSize: size_of::<MONITORINFOEXW>() as u32,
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
            },
            szDevice: [0u16; 32],
        };
        // SAFETY: `hmonitor` is supplied by `EnumDisplayMonitors` and `mi.monitorInfo.cbSize` is initialized for `MONITORINFOEXW`.
        if unsafe { GetMonitorInfoW(hmonitor, (&mut mi as *mut MONITORINFOEXW).cast()) } != 0 {
            // SAFETY: `ctx_ptr` points to the live stack `EnumCtx` inside `enumerate_monitor_outputs`.
            let ctx = unsafe { &mut *ctx_ptr };
            ctx.next_idx = ctx.next_idx.wrapping_add(1);

            let nul_pos = mi
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(mi.szDevice.len());
            let raw_name = String::from_utf16_lossy(&mi.szDevice[..nul_pos]);
            let name = raw_name
                .strip_prefix(r"\\.\")
                .unwrap_or(&raw_name)
                .to_string();
            let name = if name.is_empty() {
                format!("DISPLAY{}", ctx.next_idx)
            } else {
                name
            };

            let mut dpi_x: u32 = 96;
            let mut dpi_y: u32 = 96;
            // SAFETY: `hmonitor` is a valid monitor handle and `dpi_x`/`dpi_y` are writable stack `u32`s.
            let hr =
                unsafe { GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
            let dpi = if hr == 0 && dpi_x > 0 { dpi_x } else { 96 };

            let rc = mi.monitorInfo.rcMonitor;
            ctx.outputs.push(ScreenOutput {
                name,
                x: rc.left,
                y: rc.top,
                width: (rc.right - rc.left).max(0),
                height: (rc.bottom - rc.top).max(0),
                scale: f64::from(dpi) / 96.0,
                dpi,
                primary: (mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
            });
        }
        1
    }

    out.clear();
    let mut ctx = EnumCtx {
        outputs: out,
        next_idx: 0,
    };
    let ctx_ptr: *mut EnumCtx<'_> = &mut ctx;
    // SAFETY: `enum_proc` reads `ctx_ptr` synchronously before `EnumDisplayMonitors` returns.
    let ok = unsafe { EnumDisplayMonitors(null_mut(), null(), Some(enum_proc), ctx_ptr as LPARAM) };
    if ok == 0 {
        return Err(win32_err("EnumDisplayMonitors"));
    }
    Ok(())
}

/// Initializes the capture window, Raw Input sinks, and low-level hooks on the
/// current thread, invokes `on_ready(Ok(WindowHandle))` (or `Err`), and runs
/// the Win32 `GetMessageW` loop until `WM_QUIT`.
pub fn run_capture_message_loop(
    sink: Arc<dyn CaptureEventSink>,
    on_ready: impl FnOnce(Result<WindowHandle, WindowsError>),
) -> Result<(), WindowsError> {
    CAPTURE_SHUTDOWN_REQUESTED.set(false);
    CAPTURE_UNEXPECTED_DESTROY.set(false);
    enable_per_monitor_dpi();

    let hinstance = match current_hinstance() {
        Ok(h) => h,
        Err(err) => {
            on_ready(Err(err));
            return Ok(());
        }
    };
    let tid = current_thread_id();
    let class_name_wide: Vec<u16> = format!("omniput_win_capture_{tid}\0")
        .encode_utf16()
        .collect();

    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfnWndProc: Some(capture_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: null_mut(),
        hCursor: null_mut(),
        hbrBackground: null_mut(),
        lpszMenuName: null(),
        lpszClassName: class_name_wide.as_ptr(),
        hIconSm: null_mut(),
    };

    // SAFETY: `wc` is fully initialized and `class_name_wide` is NUL-terminated.
    let atom = unsafe { RegisterClassExW(&wc) };
    if atom == 0 {
        let err = win32_err("RegisterClassExW");
        on_ready(Err(err));
        return Ok(());
    }

    let class_guard = ClassGuard {
        class_ptr: class_name_wide.as_ptr(),
        hinstance,
    };

    // Topmost 1x1 layered tool window without WS_EX_TRANSPARENT so Windows
    // hit-tests it during grab and sends WM_SETCURSOR here (hiding the cursor
    // via SetCursor(NULL)) instead of letting underlying windows set a cursor.
    let ex_style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_NOACTIVATE;
    let empty_title: [u16; 1] = [0];
    // SAFETY: Valid registered class name, zero-sized/1x1 popup window owned by this thread.
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            class_name_wide.as_ptr(),
            empty_title.as_ptr(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            null_mut(),
            null_mut(),
            hinstance,
            null(),
        )
    };
    if hwnd.is_null() {
        let err = win32_err("CreateWindowExW");
        drop(class_guard);
        on_ready(Err(err));
        return Ok(());
    }
    CUR_HWND.set(hwnd);

    // Alpha = 1/255: visually invisible yet non-zero so Windows performs
    // cursor hit-testing on the 1x1 window when shown.
    // SAFETY: `hwnd` is a newly created WS_EX_LAYERED window.
    if unsafe { SetLayeredWindowAttributes(hwnd, 0, 1, LWA_ALPHA) } == 0 {
        let err = win32_err("SetLayeredWindowAttributes");
        cleanup_thread_resources();
        drop(class_guard);
        on_ready(Err(err));
        return Ok(());
    }

    if let Err(err) = register_raw_input(hwnd) {
        cleanup_thread_resources();
        drop(class_guard);
        on_ready(Err(err));
        return Ok(());
    }

    SINK.with_borrow_mut(|slot| {
        *slot = Some(Arc::clone(&sink));
    });

    if let Err(err) = install_hooks(hinstance) {
        cleanup_thread_resources();
        SINK.with_borrow_mut(|slot| {
            *slot = None;
        });
        drop(class_guard);
        on_ready(Err(err));
        return Ok(());
    }

    // SAFETY: `hwnd` is an owned window in this user session; unregister happens
    // in `cleanup_thread_resources` before `DestroyWindow`.
    if unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) } != 0 {
        WTS_REGISTERED.set(true);
    } else {
        let err = std::io::Error::last_os_error();
        sink.warn(&format!(
            "omniput-backend-windows: warning: WTSRegisterSessionNotification failed ({err}); session lock/unlock notifications degraded"
        ));
    }

    on_ready(Ok(WindowHandle(hwnd as usize)));

    let mut msg = MSG {
        hwnd: null_mut(),
        message: 0,
        wParam: 0,
        lParam: 0,
        time: 0,
        pt: POINT { x: 0, y: 0 },
    };

    let mut reinstall_tracker = HookReinstallTracker::new();
    let loop_res = loop {
        // SAFETY: `msg` is a valid stack `MSG`; `0, 0` receives all thread/window messages.
        let ret = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
        if ret == 0 {
            if CAPTURE_SHUTDOWN_REQUESTED.get() {
                break Ok(());
            }
            let reason = if CAPTURE_UNEXPECTED_DESTROY.get() {
                format!(
                    "capture window destroyed unexpectedly without WM_APP_QUIT (WM_QUIT wParam={})",
                    msg.wParam
                )
            } else {
                format!(
                    "unexpected WM_QUIT received without shutdown request (wParam={})",
                    msg.wParam
                )
            };
            break Err(WindowsError::UnexpectedMessageLoopExit { reason });
        }
        if ret == -1 {
            break Err(WindowsError::MessageLoopFailed {
                api: "GetMessageW",
                source: std::io::Error::last_os_error(),
            });
        }
        // SAFETY: `msg` was just populated by `GetMessageW`.
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if sink.take_reinstall_tracker_reset() {
            reinstall_tracker.on_success();
            // SAFETY: `hwnd` is owned by this thread; cancels any pending backoff timer.
            unsafe {
                let _ = KillTimer(hwnd, REINSTALL_TIMER_ID);
            }
        }

        if sink.take_hook_reinstall_needed() {
            if sink.is_desktop_unavailable() {
                // Defer hook reinstallation until session unlock / return to Default desktop.
                continue;
            }
            match reinstall_hooks(hinstance) {
                Ok(()) => {
                    reinstall_tracker.on_success();
                    // SAFETY: `hwnd` is owned by this thread; cancels any retry timer.
                    unsafe {
                        let _ = KillTimer(hwnd, REINSTALL_TIMER_ID);
                    }
                    sink.on_hooks_reinstalled();
                }
                Err(err) => {
                    let detail = err.to_string();
                    match reinstall_tracker.on_failure() {
                        Some(delay_ms) => {
                            // SAFETY: Schedules bounded backoff retry timer on our owned capture window.
                            let timer_ok =
                                unsafe { SetTimer(hwnd, REINSTALL_TIMER_ID, delay_ms, None) };
                            if timer_ok == 0 {
                                let timer_err = std::io::Error::last_os_error();
                                let attempts = reinstall_tracker.attempts();
                                let combined = format!(
                                    "SetTimer(REINSTALL_TIMER_ID, {delay_ms}ms) failed ({timer_err}) after {detail}"
                                );
                                sink.set_fatal_reinstall_error(
                                    attempts,
                                    std::io::Error::other(combined.clone()),
                                );
                                break Err(WindowsError::HookReinstallFailed {
                                    attempts,
                                    source: std::io::Error::other(combined),
                                });
                            }
                        }
                        None => {
                            let attempts = reinstall_tracker.attempts();
                            sink.set_fatal_reinstall_error(
                                attempts,
                                std::io::Error::other(detail.clone()),
                            );
                            break Err(WindowsError::HookReinstallFailed {
                                attempts,
                                source: std::io::Error::other(detail),
                            });
                        }
                    }
                }
            }
        }
    };

    cleanup_thread_resources();
    SINK.with_borrow_mut(|slot| {
        *slot = None;
    });
    drop(class_guard);
    loop_res
}

struct ClassGuard {
    class_ptr: *const u16,
    hinstance: HMODULE,
}

impl Drop for ClassGuard {
    fn drop(&mut self) {
        // SAFETY: Window was destroyed before `ClassGuard` drops; `class_ptr` remains valid.
        unsafe {
            UnregisterClassW(self.class_ptr, self.hinstance);
        }
    }
}

fn current_hinstance() -> Result<HMODULE, WindowsError> {
    // SAFETY: Passing null returns the current module's HINSTANCE.
    let h = unsafe { GetModuleHandleW(null()) };
    if h.is_null() {
        Err(win32_err("GetModuleHandleW"))
    } else {
        Ok(h)
    }
}

fn current_thread_id() -> u32 {
    // SAFETY: Always safe to query current thread ID.
    unsafe { GetCurrentThreadId() }
}

fn register_raw_input(hwnd: HWND) -> Result<(), WindowsError> {
    let devices = [
        RAWINPUTDEVICE {
            usUsagePage: HID_USAGE_PAGE_GENERIC,
            usUsage: HID_USAGE_GENERIC_MOUSE,
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: hwnd,
        },
        RAWINPUTDEVICE {
            usUsagePage: HID_USAGE_PAGE_GENERIC,
            usUsage: HID_USAGE_GENERIC_KEYBOARD,
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: hwnd,
        },
    ];
    // SAFETY: `devices` is a valid contiguous slice of `RAWINPUTDEVICE` with matching `cbSize`.
    let ok = unsafe {
        RegisterRawInputDevices(
            devices.as_ptr(),
            devices.len() as u32,
            size_of::<RAWINPUTDEVICE>() as u32,
        )
    };
    if ok == 0 {
        Err(win32_err("RegisterRawInputDevices"))
    } else {
        Ok(())
    }
}

fn install_hooks(hinstance: HMODULE) -> Result<(), WindowsError> {
    // SAFETY: Global low-level hooks (`dwThreadId = 0`) use `hinstance` and static `extern "system"` procs.
    let kbd = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), hinstance, 0) };
    if kbd.is_null() {
        return Err(win32_err("SetWindowsHookExW(WH_KEYBOARD_LL)"));
    }
    CUR_KBD_HOOK.set(kbd);

    // SAFETY: Global low-level mouse hook (`dwThreadId = 0`) uses `hinstance` and static proc.
    let mouse = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(ll_mouse_proc), hinstance, 0) };
    if mouse.is_null() {
        let err = win32_err("SetWindowsHookExW(WH_MOUSE_LL)");
        unhook_all();
        return Err(err);
    }
    CUR_MOUSE_HOOK.set(mouse);
    Ok(())
}

fn reinstall_hooks(hinstance: HMODULE) -> Result<(), WindowsError> {
    unhook_all();
    install_hooks(hinstance)
}

fn unhook_all() {
    let kbd = CUR_KBD_HOOK.replace(null_mut());
    if !kbd.is_null() {
        // SAFETY: `kbd` was returned by `SetWindowsHookExW` and is cleared in `CUR_KBD_HOOK`.
        let ok = unsafe { UnhookWindowsHookEx(kbd) };
        if ok == 0 {
            let _ = ERROR_INVALID_HOOK_HANDLE;
        }
    }
    let mouse = CUR_MOUSE_HOOK.replace(null_mut());
    if !mouse.is_null() {
        // SAFETY: `mouse` was returned by `SetWindowsHookExW` and is cleared in `CUR_MOUSE_HOOK`.
        unsafe {
            UnhookWindowsHookEx(mouse);
        }
    }
}

fn cleanup_thread_resources() {
    unhook_all();
    let hwnd = CUR_HWND.replace(null_mut());
    if !hwnd.is_null() {
        if WTS_REGISTERED.replace(false) {
            // SAFETY: `hwnd` was registered via `WTSRegisterSessionNotification` on this thread.
            unsafe {
                let _ = WTSUnRegisterSessionNotification(hwnd);
            }
        }
        // SAFETY: `hwnd` is owned by the current thread and has not been destroyed yet.
        unsafe {
            DestroyWindow(hwnd);
        }
    }
}

fn activate_confinement(hwnd: HWND, cx: i32, cy: i32) -> bool {
    // SAFETY: Positions our 1x1 topmost layered tool window under the parked cursor
    // without stealing focus. Cursor stays parked via WH_MOUSE_LL move swallowing
    // (no ClipCursor global OS state is ever installed).
    let pos_ok = unsafe {
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            cx,
            cy,
            1,
            1,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        )
    };
    if pos_ok == 0 {
        return false;
    }

    // SAFETY: Park cursor over the 1x1 window and clear cursor image for this thread.
    unsafe {
        SetCursorPos(cx, cy);
        SetCursor(null_mut());
    }
    true
}

fn release_confinement(hwnd: HWND, nudge: Option<(i32, i32)>) {
    // SAFETY: Hides our 1x1 cursor-hiding window.
    unsafe {
        ShowWindow(hwnd, SW_HIDE);
    }
    if let Some((nx, ny)) = nudge {
        // SAFETY: Places cursor at the target release coordinate (inward nudge or monitor center).
        unsafe {
            SetCursorPos(nx, ny);
        }
    }
}

unsafe extern "system" fn ll_keyboard_proc(
    n_code: i32,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    if n_code == HC_ACTION_I32 && l_param != 0 {
        // SAFETY: When `n_code == HC_ACTION`, Windows guarantees `l_param` points to a valid `KBDLLHOOKSTRUCT`.
        let kb = unsafe { *(l_param as *const KBDLLHOOKSTRUCT) };
        let injected = (kb.flags & (LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED)) != 0;
        if !injected {
            let msg = w_param as u32;
            let pressed = match msg {
                WM_KEYDOWN | WM_SYSKEYDOWN => true,
                WM_KEYUP | WM_SYSKEYUP => false,
                _ => (kb.flags & LLKHF_UP) == 0,
            };
            let suppress = SINK.with_borrow(|slot| {
                slot.as_ref()
                    .is_some_and(|s| s.on_ll_key(kb.scanCode, kb.flags, kb.vkCode, pressed))
            });
            if suppress {
                return 1;
            }
        }
    }
    // SAFETY: Forward unhandled or unsuppressed hook events down the chain.
    unsafe { CallNextHookEx(null_mut(), n_code, w_param, l_param) }
}

unsafe extern "system" fn ll_mouse_proc(n_code: i32, w_param: WPARAM, l_param: LPARAM) -> LRESULT {
    if n_code == HC_ACTION_I32 && l_param != 0 {
        // SAFETY: When `n_code == HC_ACTION`, Windows guarantees `l_param` points to a valid `MSLLHOOKSTRUCT`.
        let ms = unsafe { *(l_param as *const MSLLHOOKSTRUCT) };
        let injected = (ms.flags & (LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED)) != 0;
        let msg = w_param as u32;
        let suppress = SINK.with_borrow(|slot| {
            let Some(sink) = slot.as_ref() else {
                return false;
            };
            if injected {
                // Keep injected events ignored for capture (when grabbed) and for
                // non-motion events; observe injected WM_MOUSEMOVE only while
                // controlled and ungrabbed so return-edge detection sees SendInput moves.
                if msg == WM_MOUSEMOVE && !sink.is_grabbed() && sink.is_controlled() {
                    return sink.on_ll_mouse_move(ms.pt.x, ms.pt.y, true);
                }
                return false;
            }
            match msg {
                WM_MOUSEMOVE => sink.on_ll_mouse_move(ms.pt.x, ms.pt.y, false),
                WM_LBUTTONDOWN => sink.on_ll_mouse_button(ButtonCode::LEFT, true),
                WM_LBUTTONUP => sink.on_ll_mouse_button(ButtonCode::LEFT, false),
                WM_RBUTTONDOWN => sink.on_ll_mouse_button(ButtonCode::RIGHT, true),
                WM_RBUTTONUP => sink.on_ll_mouse_button(ButtonCode::RIGHT, false),
                WM_MBUTTONDOWN => sink.on_ll_mouse_button(ButtonCode::MIDDLE, true),
                WM_MBUTTONUP => sink.on_ll_mouse_button(ButtonCode::MIDDLE, false),
                WM_XBUTTONDOWN | WM_XBUTTONUP => {
                    let xbtn = ((ms.mouseData >> 16) & 0xFFFF) as u16;
                    if let Some(btn) = xbutton_to_evdev(xbtn) {
                        sink.on_ll_mouse_button(btn, msg == WM_XBUTTONDOWN)
                    } else {
                        sink.is_grabbed()
                    }
                }
                WM_MOUSEWHEEL => {
                    let delta = i32::from(((ms.mouseData >> 16) & 0xFFFF) as i16);
                    sink.on_ll_mouse_wheel(delta, 0)
                }
                WM_MOUSEHWHEEL => {
                    let delta = i32::from(((ms.mouseData >> 16) & 0xFFFF) as i16);
                    sink.on_ll_mouse_wheel(0, delta)
                }
                _ => sink.is_grabbed(),
            }
        });
        if suppress {
            return 1;
        }
    }
    // SAFETY: Forward unhandled or unsuppressed hook events down the chain.
    unsafe { CallNextHookEx(null_mut(), n_code, w_param, l_param) }
}

unsafe extern "system" fn capture_wnd_proc(
    hwnd: HWND,
    msg: u32,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    match msg {
        WM_SETCURSOR => {
            let grabbed = SINK.with_borrow(|slot| slot.as_ref().is_some_and(|s| s.is_grabbed()));
            if grabbed {
                // SAFETY: Hides the cursor while over our 1x1 topmost confinement window.
                unsafe { SetCursor(null_mut()) };
                return 1;
            }
        }
        WM_MOUSEACTIVATE => {
            let grabbed = SINK.with_borrow(|slot| slot.as_ref().is_some_and(|s| s.is_grabbed()));
            if grabbed {
                return MA_NOACTIVATE as LRESULT;
            }
        }
        WM_INPUT => {
            let mut buf = [0u64; 16];
            let mut size = size_of_val(&buf) as u32;
            // SAFETY: `buf` is 8-byte aligned and 128 bytes long, sufficient for `RAWINPUT` mouse/keyboard.
            let bytes = unsafe {
                GetRawInputData(
                    l_param as _,
                    RID_INPUT,
                    buf.as_mut_ptr().cast::<c_void>(),
                    &mut size,
                    size_of::<RAWINPUTHEADER>() as u32,
                )
            };
            if bytes != u32::MAX && (bytes as usize) >= size_of::<RAWINPUTHEADER>() {
                // SAFETY: `buf` holds a valid `RAWINPUTHEADER` and payload returned by `GetRawInputData`.
                let raw = unsafe { &*buf.as_ptr().cast::<RAWINPUT>() };
                let hdevice_nonzero = !raw.header.hDevice.is_null();
                if raw.header.dwType == RIM_TYPEMOUSE
                    && (bytes as usize) >= size_of::<RAWINPUTHEADER>() + size_of::<RAWMOUSE>()
                {
                    // SAFETY: `dwType == RIM_TYPEMOUSE` makes `raw.data.mouse` the active union variant.
                    let mouse = unsafe { raw.data.mouse };
                    let is_abs = (mouse.usFlags & MOUSE_MOVE_ABSOLUTE) != 0;
                    SINK.with_borrow(|slot| {
                        if let Some(sink) = slot.as_ref() {
                            sink.on_raw_mouse(hdevice_nonzero, is_abs, mouse.lLastX, mouse.lLastY);
                        }
                    });
                } else if raw.header.dwType == RIM_TYPEKEYBOARD {
                    SINK.with_borrow(|slot| {
                        if let Some(sink) = slot.as_ref() {
                            sink.on_raw_keyboard(hdevice_nonzero);
                        }
                    });
                }
            }
        }
        WM_DISPLAYCHANGE => {
            SINK.with_borrow(|slot| {
                if let Some(sink) = slot.as_ref() {
                    sink.on_display_changed();
                }
            });
        }
        WM_TIMER => {
            if w_param == REINSTALL_TIMER_ID {
                // SAFETY: `hwnd` is our owned capture window; stop the one-shot backoff timer.
                unsafe {
                    let _ = KillTimer(hwnd, REINSTALL_TIMER_ID);
                }
                SINK.with_borrow(|slot| {
                    if let Some(sink) = slot.as_ref() {
                        sink.request_hook_reinstall();
                    }
                });
                return 0;
            }
        }
        WM_APP_REINSTALL_HOOKS => {
            SINK.with_borrow(|slot| {
                if let Some(sink) = slot.as_ref() {
                    sink.request_hook_reinstall();
                }
            });
            return 0;
        }
        WM_POWERBROADCAST => {
            let event = w_param as u32;
            if event == PBT_APMSUSPEND {
                release_confinement(hwnd, None);
                SINK.with_borrow(|slot| {
                    if let Some(sink) = slot.as_ref() {
                        sink.on_power_suspend();
                    }
                });
                return 1;
            } else if matches!(
                event,
                PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND | PBT_APMRESUMESTANDBY
            ) {
                SINK.with_borrow(|slot| {
                    if let Some(sink) = slot.as_ref() {
                        sink.on_power_resume();
                    }
                });
                return 1;
            }
        }
        WM_WTSSESSION_CHANGE => {
            let event = w_param as u32;
            match event {
                WTS_SESSION_LOCK
                | WTS_CONSOLE_DISCONNECT
                | WTS_REMOTE_DISCONNECT
                | WTS_SESSION_LOGOFF => {
                    release_confinement(hwnd, None);
                    SINK.with_borrow(|slot| {
                        if let Some(sink) = slot.as_ref() {
                            sink.on_session_lock_or_disconnect();
                        }
                    });
                    return 0;
                }
                WTS_SESSION_UNLOCK | WTS_CONSOLE_CONNECT | WTS_REMOTE_CONNECT => {
                    SINK.with_borrow(|slot| {
                        if let Some(sink) = slot.as_ref() {
                            sink.on_session_unlock_or_connect();
                        }
                    });
                    return 0;
                }
                _ => {}
            }
        }
        WM_QUERYENDSESSION => {
            return 1;
        }
        WM_ENDSESSION => {
            if w_param != 0 {
                release_confinement(hwnd, None);
                SINK.with_borrow(|slot| {
                    if let Some(sink) = slot.as_ref() {
                        sink.on_end_session();
                    }
                });
            }
            return 0;
        }
        WM_APP_GRAB => {
            let coords = SINK.with_borrow(|slot| slot.as_ref().map(|s| s.take_grab_request()));
            if let Some((cx, cy)) = coords {
                let ok = activate_confinement(hwnd, cx, cy);
                SINK.with_borrow(|slot| {
                    if let Some(sink) = slot.as_ref() {
                        sink.complete_command(ok);
                    }
                });
            }
            return 0;
        }
        WM_APP_RELEASE => {
            let nudge =
                SINK.with_borrow(|slot| slot.as_ref().and_then(|s| s.take_release_request()));
            release_confinement(hwnd, nudge);
            SINK.with_borrow(|slot| {
                if let Some(sink) = slot.as_ref() {
                    sink.complete_command(true);
                }
            });
            return 0;
        }
        WM_APP_QUIT => {
            CAPTURE_SHUTDOWN_REQUESTED.set(true);
            release_confinement(hwnd, None);
            CUR_HWND.set(null_mut());
            // SAFETY: Destroying our owned window triggers `WM_DESTROY` and exits the loop.
            unsafe {
                DestroyWindow(hwnd);
            }
            return 0;
        }
        WM_CLOSE => {
            if CAPTURE_SHUTDOWN_REQUESTED.get() {
                release_confinement(hwnd, None);
                CUR_HWND.set(null_mut());
                // SAFETY: Shutdown was requested; destroy our owned window cleanly.
                unsafe {
                    DestroyWindow(hwnd);
                }
            } else {
                SINK.with_borrow(|slot| {
                    if let Some(sink) = slot.as_ref() {
                        sink.warn(
                            "omniput-backend-windows: warning: ignoring unexpected WM_CLOSE on capture window",
                        );
                    }
                });
            }
            return 0;
        }
        WM_DESTROY => {
            if !CAPTURE_SHUTDOWN_REQUESTED.get() {
                CAPTURE_UNEXPECTED_DESTROY.set(true);
            }
            // SAFETY: Ends the capture thread's message loop cleanly.
            unsafe {
                PostQuitMessage(if CAPTURE_SHUTDOWN_REQUESTED.get() {
                    0
                } else {
                    1
                });
            }
            return 0;
        }
        _ => {}
    }
    // SAFETY: Standard fallback window procedure for unhandled messages.
    unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) }
}

/// Safe command descriptor translated into Win32 `INPUT` structs inside [`send_inputs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputCmd {
    KeyScan { scan: u8, extended: bool, up: bool },
    KeyVk { vk: u16, up: bool },
    MouseMove { dx: i32, dy: i32 },
    MouseButton { button: WinMouseButton, up: bool },
    MouseWheel { vertical: i32, horizontal: i32 },
}

/// Maximum number of `INPUT` structs sent in one stack-allocated `SendInput` batch.
pub const MAX_SEND_INPUT_BATCH: usize = 32;

/// Injects up to [`MAX_SEND_INPUT_BATCH`] commands synchronously via `SendInput`
/// without heap allocation.
///
/// Returns [`WindowsError::SendInputBlocked`] if `SendInput` injects fewer
/// events than requested (for example due to UIPI or the secure desktop).
pub fn send_inputs(cmds: &[InputCmd]) -> Result<(), WindowsError> {
    if cmds.is_empty() {
        return Ok(());
    }

    for chunk in cmds.chunks(MAX_SEND_INPUT_BATCH) {
        let mut buf = [INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: 0,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }; MAX_SEND_INPUT_BATCH];
        let mut count = 0usize;

        for &cmd in chunk {
            match cmd {
                InputCmd::KeyScan { scan, extended, up } => {
                    let mut flags = KEYEVENTF_SCANCODE;
                    if extended {
                        flags |= KEYEVENTF_EXTENDEDKEY;
                    }
                    if up {
                        flags |= KEYEVENTF_KEYUP;
                    }
                    buf[count] = INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: 0,
                                wScan: u16::from(scan),
                                dwFlags: flags,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    };
                    count += 1;
                }
                InputCmd::KeyVk { vk, up } => {
                    let flags = if up { KEYEVENTF_KEYUP } else { 0 };
                    buf[count] = INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: vk,
                                wScan: 0,
                                dwFlags: flags,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    };
                    count += 1;
                }
                InputCmd::MouseMove { dx, dy } => {
                    buf[count] = INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dx,
                                dy,
                                mouseData: 0,
                                dwFlags: MOUSEEVENTF_MOVE,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    };
                    count += 1;
                }
                InputCmd::MouseButton { button, up } => {
                    let (dw_flags, mouse_data) = match (button, up) {
                        (WinMouseButton::Left, false) => (MOUSEEVENTF_LEFTDOWN, 0),
                        (WinMouseButton::Left, true) => (MOUSEEVENTF_LEFTUP, 0),
                        (WinMouseButton::Right, false) => (MOUSEEVENTF_RIGHTDOWN, 0),
                        (WinMouseButton::Right, true) => (MOUSEEVENTF_RIGHTUP, 0),
                        (WinMouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                        (WinMouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEUP, 0),
                        (WinMouseButton::X(xbtn), false) => (MOUSEEVENTF_XDOWN, u32::from(xbtn)),
                        (WinMouseButton::X(xbtn), true) => (MOUSEEVENTF_XUP, u32::from(xbtn)),
                    };
                    buf[count] = INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dx: 0,
                                dy: 0,
                                mouseData: mouse_data,
                                dwFlags: dw_flags,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    };
                    count += 1;
                }
                InputCmd::MouseWheel {
                    vertical,
                    horizontal,
                } => {
                    if vertical != 0 {
                        buf[count] = INPUT {
                            r#type: INPUT_MOUSE,
                            Anonymous: INPUT_0 {
                                mi: MOUSEINPUT {
                                    dx: 0,
                                    dy: 0,
                                    mouseData: vertical as u32,
                                    dwFlags: MOUSEEVENTF_WHEEL,
                                    time: 0,
                                    dwExtraInfo: 0,
                                },
                            },
                        };
                        count += 1;
                    }
                    if horizontal != 0 {
                        // Ensure space even if chunk was near MAX_SEND_INPUT_BATCH.
                        if count >= MAX_SEND_INPUT_BATCH {
                            send_slice(&buf[..count])?;
                            count = 0;
                        }
                        buf[count] = INPUT {
                            r#type: INPUT_MOUSE,
                            Anonymous: INPUT_0 {
                                mi: MOUSEINPUT {
                                    dx: 0,
                                    dy: 0,
                                    mouseData: horizontal as u32,
                                    dwFlags: MOUSEEVENTF_HWHEEL,
                                    time: 0,
                                    dwExtraInfo: 0,
                                },
                            },
                        };
                        count += 1;
                    }
                }
            }
        }

        if count > 0 {
            send_slice(&buf[..count])?;
        }
    }

    Ok(())
}

fn send_slice(slice: &[INPUT]) -> Result<(), WindowsError> {
    let expected = slice.len() as u32;
    // SAFETY: `slice` points to `expected` initialized `INPUT` structs with exact `size_of::<INPUT>()`.
    let sent = unsafe { SendInput(expected, slice.as_ptr(), size_of::<INPUT>() as i32) };
    if sent != expected {
        return Err(WindowsError::SendInputBlocked {
            sent,
            expected,
            source: std::io::Error::last_os_error(),
        });
    }
    Ok(())
}

fn win32_err(api: &'static str) -> WindowsError {
    WindowsError::Win32 {
        api,
        source: std::io::Error::last_os_error(),
    }
}

/// Thread-affine hidden top-level Win32 window listening for
/// `WM_SETTINGCHANGE`, `WM_DISPLAYCHANGE`, and a fallback `WM_TIMER` on the
/// dedicated pointer-environment reader thread.
pub struct EnvWindow {
    hwnd: HWND,
    class_name_wide: Vec<u16>,
    hinstance: HMODULE,
    _not_send: PhantomData<Cell<()>>,
}

impl EnvWindow {
    /// Initializes per-monitor DPI v2 awareness and creates the hidden top-level
    /// notification window on the calling thread (`HWND_MESSAGE` cannot receive
    /// broadcast `WM_SETTINGCHANGE`/`WM_DISPLAYCHANGE`, so a top-level `WS_POPUP`
    /// window without `WS_VISIBLE` is used).
    pub fn create() -> Result<Self, WindowsError> {
        enable_per_monitor_dpi();

        let hinstance = current_hinstance()?;
        let tid = current_thread_id();
        let class_name_wide: Vec<u16> = format!("omniput_win_env_{tid}\0").encode_utf16().collect();

        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(env_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: null_mut(),
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class_name_wide.as_ptr(),
            hIconSm: null_mut(),
        };

        // SAFETY: `wc` is fully initialized and `class_name_wide` is NUL-terminated.
        if unsafe { RegisterClassExW(&wc) } == 0 {
            return Err(win32_err("RegisterClassExW(env)"));
        }

        let empty_title: [u16; 1] = [0];
        // SAFETY: Valid registered class name; invisible unactivated top-level popup owned by this thread.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class_name_wide.as_ptr(),
                empty_title.as_ptr(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                hinstance,
                null(),
            )
        };
        if hwnd.is_null() {
            let err = win32_err("CreateWindowExW(env)");
            // SAFETY: Window creation failed; unregister the class we just registered.
            unsafe {
                UnregisterClassW(class_name_wide.as_ptr(), hinstance);
            }
            return Err(err);
        }

        // SAFETY: `hwnd` is a valid window owned by the calling thread; installs a 30s fallback timer.
        unsafe {
            SetTimer(hwnd, ENV_FALLBACK_TIMER_ID, ENV_FALLBACK_POLL_MS, None);
        }

        Ok(Self {
            hwnd,
            class_name_wide,
            hinstance,
            _not_send: PhantomData,
        })
    }

    /// Returns a thread-safe [`WindowHandle`] for posting `WM_APP_ENV_QUIT`.
    #[must_use]
    pub fn handle(&self) -> WindowHandle {
        WindowHandle(self.hwnd as usize)
    }

    /// Blocks in `GetMessageW` until a setting/display change, fallback timer,
    /// or `WM_APP_ENV_QUIT` arrives. Returns `Ok(true)` to trigger a re-read,
    /// or `Ok(false)` to exit.
    pub fn wait_for_change(&self, stopped: &AtomicBool) -> Result<bool, WindowsError> {
        if stopped.load(Ordering::Acquire) {
            return Ok(false);
        }

        let mut msg = MSG {
            hwnd: null_mut(),
            message: 0,
            wParam: 0,
            lParam: 0,
            time: 0,
            pt: POINT { x: 0, y: 0 },
        };

        loop {
            // SAFETY: `msg` is a valid stack `MSG`; receives all messages queued for this thread.
            let ret = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
            if ret == 0 {
                return Ok(false);
            }
            if ret == -1 {
                return Err(win32_err("GetMessageW(env)"));
            }
            if msg.message == WM_APP_ENV_QUIT || stopped.load(Ordering::Acquire) {
                return Ok(false);
            }

            let changed = is_env_change_msg(msg.message, msg.wParam);
            // SAFETY: `msg` was populated by `GetMessageW`.
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            if changed {
                // Coalesce bursts of WM_SETTINGCHANGE / WM_DISPLAYCHANGE.
                loop {
                    // SAFETY: `msg` is a valid stack `MSG`; `PM_REMOVE` pops any queued burst message.
                    let has_more = unsafe { PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) };
                    if has_more == 0 {
                        break;
                    }
                    if msg.message == WM_QUIT
                        || msg.message == WM_APP_ENV_QUIT
                        || stopped.load(Ordering::Acquire)
                    {
                        return Ok(false);
                    }
                    // SAFETY: `msg` was populated by `PeekMessageW`.
                    unsafe {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                return Ok(true);
            }
        }
    }
}

impl Drop for EnvWindow {
    fn drop(&mut self) {
        if !self.hwnd.is_null() {
            // SAFETY: `self.hwnd` is owned by the current thread and destroyed once on drop.
            unsafe {
                KillTimer(self.hwnd, ENV_FALLBACK_TIMER_ID);
                DestroyWindow(self.hwnd);
                UnregisterClassW(self.class_name_wide.as_ptr(), self.hinstance);
            }
            self.hwnd = null_mut();
        }
    }
}

fn is_env_change_msg(message: u32, w_param: WPARAM) -> bool {
    match message {
        WM_DISPLAYCHANGE | WM_TIMER => true,
        WM_SETTINGCHANGE => {
            w_param == 0
                || w_param == SPI_SETMOUSE as usize
                || w_param == SPI_SETMOUSESPEED as usize
        }
        _ => false,
    }
}

unsafe extern "system" fn env_wnd_proc(
    hwnd: HWND,
    msg: u32,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    match msg {
        WM_QUERYENDSESSION => {
            return 1;
        }
        WM_ENDSESSION => {
            return 0;
        }
        WM_CLOSE => {
            return 0;
        }
        WM_DESTROY => {
            // SAFETY: Signals the reader's `GetMessageW` loop to exit cleanly.
            unsafe {
                PostQuitMessage(0);
            }
            return 0;
        }
        _ => {}
    }
    // SAFETY: Standard fallback window procedure for unhandled messages.
    unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) }
}

/// RAII wrapper ensuring Win32 `HANDLE` values are closed once on drop.
struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an owned Win32 handle not yet closed.
            unsafe {
                CloseHandle(self.0);
            }
            self.0 = null_mut();
        }
    }
}

/// Callbacks for the non-hot-path foreground-integrity and desktop-switch
/// WinEvent monitor thread.
pub trait ForegroundEventSink: Send + Sync {
    /// Returns `true` when this PC is currently remotely controlled.
    fn is_controlled(&self) -> bool;
    /// Returns `true` when `WM_WTSSESSION_CHANGE` currently marks the session locked/disconnected.
    fn is_session_locked(&self) -> bool;
    /// Invoked when the foreground window has a higher integrity level than the daemon.
    fn on_higher_integrity_foreground(&self);
    /// Invoked when the input desktop state is queried or switched.
    fn on_desktop_state_changed(&self, state: InputDesktopState);
    /// Signals completion of an explicit `WM_APP_FG_CHECK` request.
    fn ack_foreground_check(&self);
    /// Emits a non-fatal diagnostic warning (for example when an optional
    /// notification hook or desktop query degrades).
    fn warn(&self, msg: &str);
}

/// Safe `Copy + Send + Sync` handle for posting `WM_APP_FG_*` messages to
/// the foreground-integrity monitor thread.
#[derive(Debug, Clone, Copy)]
pub struct ForegroundThreadHandle(u32);

impl ForegroundThreadHandle {
    /// Posts `msg` to the foreground monitor thread's Win32 message queue.
    pub fn post_command(self, msg: u32) -> Result<(), WindowsError> {
        if self.0 == 0 {
            return Err(WindowsError::ThreadExited);
        }
        // SAFETY: `self.0` is a valid thread id whose Win32 message queue was primed before ready.
        let ok = unsafe { PostThreadMessageW(self.0, msg, 0, 0) };
        if ok == 0 {
            Err(win32_err("PostThreadMessageW"))
        } else {
            Ok(())
        }
    }
}

type FgContext = (Arc<dyn ForegroundEventSink>, Option<ProcessPrivilege>);

thread_local! {
    static FG_CTX: RefCell<Option<FgContext>> = const { RefCell::new(None) };
    static LAST_DESKTOP_QUERY_FAILED: Cell<bool> = const { Cell::new(false) };
}

struct OwnedDesktop(HDESK);

impl Drop for OwnedDesktop {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was returned by `OpenInputDesktop` and is closed once on drop.
            unsafe {
                CloseDesktop(self.0);
            }
            self.0 = null_mut();
        }
    }
}

fn query_input_desktop_state_checked(
    session_locked: bool,
) -> (InputDesktopState, Option<(&'static str, std::io::Error)>) {
    if session_locked {
        return (InputDesktopState::SessionLocked, None);
    }
    // SAFETY: Queries read-only metadata on the current input desktop; returned handle
    // is closed immediately by `OwnedDesktop`.
    let hdesk = unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS) };
    if hdesk.is_null() {
        let err = std::io::Error::last_os_error();
        return (
            classify_desktop_query(false, false, None),
            Some(("OpenInputDesktop", err)),
        );
    }
    let _desk_guard = OwnedDesktop(hdesk);

    let mut name_buf = [0u16; 128];
    let mut needed: u32 = 0;
    // SAFETY: `hdesk` is a valid open `HDESK`; `name_buf` is valid writable storage.
    let ok = unsafe {
        GetUserObjectInformationW(
            hdesk,
            UOI_NAME,
            name_buf.as_mut_ptr().cast::<c_void>(),
            size_of_val(&name_buf) as u32,
            &raw mut needed,
        )
    };
    if ok == 0 {
        let err = std::io::Error::last_os_error();
        return (
            classify_desktop_query(false, true, None),
            Some(("GetUserObjectInformationW(UOI_NAME)", err)),
        );
    }
    let nul_pos = name_buf
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(name_buf.len());
    let name = String::from_utf16_lossy(&name_buf[..nul_pos]);
    (classify_desktop_query(false, true, Some(&name)), None)
}

/// Queries the active input desktop off the hot path via `OpenInputDesktop` and
/// `GetUserObjectInformationW(UOI_NAME)`.
///
/// Secure desktops (`Winlogon`, UAC) and locked sessions are reported explicitly;
/// if `OpenInputDesktop` or `GetUserObjectInformationW` fails, returns
/// [`InputDesktopState::Unknown`] instead of misclassifying the normal desktop
/// as secure or locked.
pub fn query_input_desktop_state(session_locked: bool) -> InputDesktopState {
    query_input_desktop_state_checked(session_locked).0
}

fn read_token_integrity_rid(token: HANDLE) -> Result<u32, IntegrityReadError> {
    let mut len: u32 = 0;
    // SAFETY: Queries required buffer size for `TokenIntegrityLevel`.
    unsafe {
        GetTokenInformation(token, TokenIntegrityLevel, null_mut(), 0, &mut len);
    }
    if len == 0 {
        // SAFETY: `GetLastError` reads the calling thread's Win32 error code.
        let err = unsafe { GetLastError() };
        return Err(if err == ERROR_ACCESS_DENIED {
            IntegrityReadError::AccessDenied
        } else {
            IntegrityReadError::Unavailable
        });
    }
    let mut buf = vec![0u8; len as usize];
    let mut ret_len: u32 = 0;
    // SAFETY: `buf` is `len` bytes long and writable for `GetTokenInformation`.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            buf.as_mut_ptr().cast::<c_void>(),
            len,
            &mut ret_len,
        )
    };
    if ok == 0 || (ret_len as usize) < size_of::<TOKEN_MANDATORY_LABEL>() {
        // SAFETY: `GetLastError` reads the calling thread's Win32 error code.
        let err = unsafe { GetLastError() };
        return Err(if err == ERROR_ACCESS_DENIED {
            IntegrityReadError::AccessDenied
        } else {
            IntegrityReadError::Unavailable
        });
    }
    // SAFETY: `GetTokenInformation(TokenIntegrityLevel)` writes a `TOKEN_MANDATORY_LABEL`
    // at the start of `buf`, and its `Label.Sid` points inside `buf`.
    let label = unsafe { &*buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>() };
    let sid = label.Label.Sid;
    if sid.is_null() {
        return Err(IntegrityReadError::Unavailable);
    }
    // SAFETY: `sid` is a valid SID returned by `GetTokenInformation`.
    let count_ptr = unsafe { GetSidSubAuthorityCount(sid) };
    if count_ptr.is_null() {
        return Err(IntegrityReadError::Unavailable);
    }
    // SAFETY: `count_ptr` points to the sub-authority count byte inside `sid`.
    let count = u32::from(unsafe { *count_ptr });
    if count == 0 {
        return Err(IntegrityReadError::Unavailable);
    }
    // SAFETY: `count - 1` is within `[0, count)` for `sid`.
    let rid_ptr = unsafe { GetSidSubAuthority(sid, count - 1) };
    if rid_ptr.is_null() {
        return Err(IntegrityReadError::Unavailable);
    }
    // SAFETY: `rid_ptr` points to the last `u32` sub-authority (the integrity RID).
    Ok(unsafe { *rid_ptr })
}

fn read_current_process_privilege() -> Result<ProcessPrivilege, WindowsError> {
    let mut tok: HANDLE = null_mut();
    // SAFETY: `GetCurrentProcess()` returns a pseudo-handle; `tok` receives a new token handle.
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) };
    if ok == 0 {
        return Err(win32_err("OpenProcessToken(current)"));
    }
    let _tok_guard = OwnedHandle(tok);

    let integrity_rid = read_token_integrity_rid(tok).map_err(|_| WindowsError::Win32 {
        api: "GetTokenInformation(TokenIntegrityLevel)",
        source: std::io::Error::last_os_error(),
    })?;

    let mut ui_access_val: u32 = 0;
    let mut ret_len: u32 = 0;
    // SAFETY: `ui_access_val` is a writable `u32` for `TokenUIAccess`.
    let ui_ok = unsafe {
        GetTokenInformation(
            tok,
            TokenUIAccess,
            (&mut ui_access_val as *mut u32).cast::<c_void>(),
            size_of::<u32>() as u32,
            &mut ret_len,
        )
    };
    let ui_access = ui_ok != 0 && ui_access_val != 0;

    Ok(ProcessPrivilege {
        integrity_rid,
        ui_access,
    })
}

fn read_foreground_integrity() -> Result<u32, IntegrityReadError> {
    // SAFETY: `GetForegroundWindow` returns the current foreground `HWND` or null.
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_null() {
        return Err(IntegrityReadError::Unavailable);
    }
    let mut pid: u32 = 0;
    // SAFETY: `hwnd` is non-null; `pid` is a writable stack `u32`.
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
    }
    if pid == 0 {
        return Err(IntegrityReadError::Unavailable);
    }
    // SAFETY: `PROCESS_QUERY_LIMITED_INFORMATION` queries token metadata only.
    let hproc = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if hproc.is_null() {
        // SAFETY: `GetLastError` reads the calling thread's Win32 error code.
        let err = unsafe { GetLastError() };
        return Err(if err == ERROR_ACCESS_DENIED {
            IntegrityReadError::AccessDenied
        } else {
            IntegrityReadError::Unavailable
        });
    }
    let _proc_guard = OwnedHandle(hproc);

    let mut tok: HANDLE = null_mut();
    // SAFETY: `hproc` is a valid process handle owned by `_proc_guard`.
    let ok = unsafe { OpenProcessToken(hproc, TOKEN_QUERY, &mut tok) };
    if ok == 0 {
        // SAFETY: `GetLastError` reads the calling thread's Win32 error code.
        let err = unsafe { GetLastError() };
        return Err(if err == ERROR_ACCESS_DENIED {
            IntegrityReadError::AccessDenied
        } else {
            IntegrityReadError::Unavailable
        });
    }
    let _tok_guard = OwnedHandle(tok);

    read_token_integrity_rid(tok)
}

fn query_desktop_and_warn(sink: &dyn ForegroundEventSink) -> InputDesktopState {
    let (desktop, err_opt) = query_input_desktop_state_checked(sink.is_session_locked());
    match err_opt {
        Some((api, err)) => {
            if !LAST_DESKTOP_QUERY_FAILED.replace(true) {
                sink.warn(&format!(
                    "omniput-backend-windows: warning: `{api}` failed ({err}); treating desktop state as unknown instead of secure"
                ));
            }
        }
        None => {
            LAST_DESKTOP_QUERY_FAILED.set(false);
        }
    }
    desktop
}

fn check_foreground_and_notify(
    sink: &dyn ForegroundEventSink,
    daemon_priv: Option<ProcessPrivilege>,
) {
    let desktop = query_desktop_and_warn(sink);
    sink.on_desktop_state_changed(desktop);
    if !sink.is_controlled() {
        return;
    }
    if matches!(
        desktop,
        InputDesktopState::SecureDesktop | InputDesktopState::SessionLocked
    ) {
        sink.on_desktop_state_changed(desktop);
        return;
    }
    let Some(priv_) = daemon_priv else {
        return;
    };
    match evaluate_foreground_integrity(priv_, desktop, read_foreground_integrity()) {
        ForegroundIntegrityVerdict::BlockedHigherIntegrity { .. } => {
            sink.on_higher_integrity_foreground();
        }
        ForegroundIntegrityVerdict::BlockedSecureOrLockedDesktop(d) => {
            sink.on_desktop_state_changed(d);
        }
        ForegroundIntegrityVerdict::Allowed => {}
    }
}

unsafe extern "system" fn fg_win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    _hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if event != EVENT_SYSTEM_FOREGROUND && event != EVENT_SYSTEM_DESKTOPSWITCH {
        return;
    }
    FG_CTX.with_borrow(|slot| {
        if let Some((sink, priv_)) = slot.as_ref() {
            check_foreground_and_notify(sink.as_ref(), *priv_);
        }
    });
}

/// Runs a dedicated non-hot-path Win32 message loop owning out-of-context
/// `EVENT_SYSTEM_FOREGROUND` and `EVENT_SYSTEM_DESKTOPSWITCH` WinEvent hooks,
/// checking desktop availability and foreground token integrity whenever control
/// is granted, focus changes, or the input desktop switches.
///
/// Failures in optional notifications (`SetWinEventHook`, process privilege
/// query, or desktop query) log a warning and degrade gracefully instead of
/// failing capture.
pub fn run_foreground_monitor_loop(
    sink: Arc<dyn ForegroundEventSink>,
    on_ready: impl FnOnce(Result<ForegroundThreadHandle, WindowsError>),
) -> Result<(), WindowsError> {
    LAST_DESKTOP_QUERY_FAILED.set(false);
    let daemon_priv = match read_current_process_privilege() {
        Ok(p) => Some(p),
        Err(err) => {
            sink.warn(&format!(
                "omniput-backend-windows: warning: foreground privilege check disabled ({err}); continuing without UIPI pre-check"
            ));
            None
        }
    };

    // Prime the thread message queue before reporting the thread ID so
    // `PostThreadMessageW` never fails with `ERROR_INVALID_THREAD_ID`.
    let mut msg = MSG {
        hwnd: null_mut(),
        message: 0,
        wParam: 0,
        lParam: 0,
        time: 0,
        pt: POINT { x: 0, y: 0 },
    };
    // SAFETY: `msg` is a valid stack `MSG`; `PM_NOREMOVE` ensures a queue exists.
    unsafe {
        PeekMessageW(&mut msg, null_mut(), 0, 0, PM_NOREMOVE);
    }

    FG_CTX.with_borrow_mut(|slot| {
        *slot = Some((Arc::clone(&sink), daemon_priv));
    });

    // SAFETY: `WINEVENT_OUTOFCONTEXT` delivers `EVENT_SYSTEM_FOREGROUND` on this
    // dedicated thread's message loop with no DLL injection.
    let fg_hook = if daemon_priv.is_some() {
        let hook = unsafe {
            SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                null_mut(),
                Some(fg_win_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        };
        if hook.is_null() {
            let err = std::io::Error::last_os_error();
            sink.warn(&format!(
                "omniput-backend-windows: warning: SetWinEventHook(EVENT_SYSTEM_FOREGROUND) failed ({err}); foreground focus monitoring degraded"
            ));
        }
        hook
    } else {
        null_mut()
    };

    // SAFETY: `WINEVENT_OUTOFCONTEXT` delivers `EVENT_SYSTEM_DESKTOPSWITCH` on
    // this dedicated thread's message loop with no DLL injection.
    let desktop_hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_DESKTOPSWITCH,
            EVENT_SYSTEM_DESKTOPSWITCH,
            null_mut(),
            Some(fg_win_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        )
    };
    if desktop_hook.is_null() {
        let err = std::io::Error::last_os_error();
        sink.warn(&format!(
            "omniput-backend-windows: warning: SetWinEventHook(EVENT_SYSTEM_DESKTOPSWITCH) failed ({err}); desktop-switch notifications degraded"
        ));
    }

    // Perform an initial desktop state query at startup.
    let initial_desktop = query_desktop_and_warn(sink.as_ref());
    sink.on_desktop_state_changed(initial_desktop);

    let tid = current_thread_id();
    on_ready(Ok(ForegroundThreadHandle(tid)));

    let res = loop {
        // SAFETY: `msg` is a valid stack `MSG`.
        let ret = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
        if ret == 0 {
            break Ok(());
        }
        if ret == -1 {
            let err = std::io::Error::last_os_error();
            sink.warn(&format!(
                "omniput-backend-windows: warning: GetMessageW(fg) failed ({err}); foreground monitor thread exiting in degraded mode"
            ));
            break Ok(());
        }
        if msg.message == WM_APP_FG_QUIT {
            break Ok(());
        }
        if msg.message == WM_APP_FG_CHECK {
            check_foreground_and_notify(sink.as_ref(), daemon_priv);
            sink.ack_foreground_check();
            continue;
        }
        // SAFETY: `msg` was populated by `GetMessageW`.
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    };

    // SAFETY: Non-null hooks were returned by `SetWinEventHook` on this same thread.
    unsafe {
        if !desktop_hook.is_null() {
            UnhookWinEvent(desktop_hook);
        }
        if !fg_hook.is_null() {
            UnhookWinEvent(fg_hook);
        }
    }
    FG_CTX.with_borrow_mut(|slot| {
        *slot = None;
    });
    res
}

/// Outcome of waiting on [`OverlappedDirWatcher::wait`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirWaitOutcome {
    Changed { overflow: bool },
    Timeout,
    Stopped,
}

/// Thread-safe waker for [`OverlappedDirWatcher`].
#[derive(Clone)]
pub struct DirWatcherWaker {
    stopped: Arc<AtomicBool>,
    event: Arc<ManualResetEvent>,
}

struct ManualResetEvent(HANDLE);

// SAFETY: Win32 event kernel handles are thread-safe to signal/wait across threads.
unsafe impl Send for ManualResetEvent {}
// SAFETY: Sharing a manual-reset event handle across threads for `SetEvent`/`WaitForMultipleObjects`
// requires no additional synchronization.
unsafe impl Sync for ManualResetEvent {}

impl ManualResetEvent {
    fn new() -> Result<Self, WindowsError> {
        // SAFETY: Passing null attributes/name with `bManualReset = 1` creates a private manual-reset event.
        let handle = unsafe { CreateEventW(null(), 1, 0, null()) };
        if handle.is_null() {
            return Err(win32_err("CreateEventW(manual)"));
        }
        Ok(Self(handle))
    }

    fn signal(&self) {
        // SAFETY: `self.0` is a valid event handle owned until `Drop`.
        unsafe {
            SetEvent(self.0);
        }
    }

    fn reset(&self) {
        // SAFETY: `self.0` is a valid event handle owned until `Drop`.
        unsafe {
            ResetEvent(self.0);
        }
    }
}

impl Drop for ManualResetEvent {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was created by `CreateEventW` and is closed once on drop.
            unsafe {
                CloseHandle(self.0);
            }
            self.0 = null_mut();
        }
    }
}

impl DirWatcherWaker {
    /// Creates a new waker pair for [`OverlappedDirWatcher`].
    pub fn new() -> Result<Self, WindowsError> {
        Ok(Self {
            stopped: Arc::new(AtomicBool::new(false)),
            event: Arc::new(ManualResetEvent::new()?),
        })
    }

    /// Signals shutdown and wakes any active `WaitForMultipleObjects`.
    pub fn wake(&self) {
        self.stopped.store(true, Ordering::Release);
        self.event.signal();
    }

    /// Returns `true` once [`Self::wake`] has been called.
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
}

/// Safe wrapper around an overlapped `ReadDirectoryChangesW` handle on one directory.
pub struct OverlappedDirWatcher {
    dir: OwnedHandle,
    io_event: ManualResetEvent,
    overlapped: Box<OVERLAPPED>,
    buf: Box<[u32; 1024]>,
    pending: bool,
}

impl OverlappedDirWatcher {
    /// Opens `dir` for non-recursive change notifications (`ReadDirectoryChangesW`).
    pub fn open(dir: &std::path::Path) -> Result<Self, WindowsError> {
        use std::os::windows::ffi::OsStrExt;

        let mut wide: Vec<u16> = dir.as_os_str().encode_wide().collect();
        wide.push(0);

        // SAFETY: `wide` is null-terminated UTF-16; `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED`
        // opens a directory handle suitable for asynchronous `ReadDirectoryChangesW`.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return Err(win32_err("CreateFileW(watch_dir)"));
        }
        let dir_handle = OwnedHandle(handle);
        let io_event = ManualResetEvent::new()?;
        // SAFETY: `OVERLAPPED` is a plain C struct where zero-initialization is valid.
        let overlapped = Box::new(unsafe { std::mem::zeroed::<OVERLAPPED>() });
        let buf = Box::new([0u32; 1024]);

        Ok(Self {
            dir: dir_handle,
            io_event,
            overlapped,
            buf,
            pending: false,
        })
    }

    fn start_read(&mut self) -> Result<(), WindowsError> {
        self.io_event.reset();
        // SAFETY: `OVERLAPPED` is re-initialized cleanly before a new asynchronous call.
        *self.overlapped = unsafe { std::mem::zeroed::<OVERLAPPED>() };
        self.overlapped.hEvent = self.io_event.0;

        let buf_bytes = (self.buf.len() * size_of::<u32>()) as u32;
        let filter = FILE_NOTIFY_CHANGE_FILE_NAME
            | FILE_NOTIFY_CHANGE_LAST_WRITE
            | FILE_NOTIFY_CHANGE_SIZE
            | FILE_NOTIFY_CHANGE_CREATION;

        // SAFETY: `self.dir.0` is an open overlapped directory handle, `self.buf` and
        // `self.overlapped` are heap-allocated at stable addresses kept alive until any
        // pending I/O is completed or cancelled in `Drop`.
        let ok = unsafe {
            ReadDirectoryChangesW(
                self.dir.0,
                self.buf.as_mut_ptr().cast::<c_void>(),
                buf_bytes,
                0,
                filter,
                null_mut(),
                (&raw mut *self.overlapped).cast::<OVERLAPPED>(),
                None,
            )
        };
        if ok == 0 {
            // SAFETY: `GetLastError` reads the calling thread's error code.
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                return Err(WindowsError::Win32 {
                    api: "ReadDirectoryChangesW",
                    source: std::io::Error::from_raw_os_error(err as i32),
                });
            }
        }
        self.pending = true;
        Ok(())
    }

    /// Waits up to `timeout` for directory change notifications or `waker` signal.
    pub fn wait(
        &mut self,
        waker: &DirWatcherWaker,
        timeout: Option<Duration>,
        out_names: &mut Vec<String>,
    ) -> Result<DirWaitOutcome, WindowsError> {
        out_names.clear();
        if waker.is_stopped() {
            return Ok(DirWaitOutcome::Stopped);
        }
        if !self.pending {
            self.start_read()?;
        }

        let ms = match timeout {
            Some(d) => d.as_millis().min(u128::from(INFINITE - 1)) as u32,
            None => INFINITE,
        };
        let handles = [self.io_event.0, waker.event.0];
        // SAFETY: Both handles in `handles` are valid Win32 event handles alive for this wait.
        let wait_res = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, ms) };
        if wait_res == WAIT_OBJECT_0 {
            let mut bytes: u32 = 0;
            // SAFETY: `self.overlapped` was submitted to `ReadDirectoryChangesW` on `self.dir.0`.
            let ok = unsafe {
                GetOverlappedResult(
                    self.dir.0,
                    (&raw const *self.overlapped).cast::<OVERLAPPED>(),
                    &mut bytes,
                    0,
                )
            };
            self.pending = false;
            if ok == 0 {
                // SAFETY: `GetLastError` reads the calling thread's error code.
                let err = unsafe { GetLastError() };
                if err == ERROR_OPERATION_ABORTED {
                    return Ok(DirWaitOutcome::Stopped);
                }
                return Err(WindowsError::Win32 {
                    api: "GetOverlappedResult(ReadDirectoryChangesW)",
                    source: std::io::Error::from_raw_os_error(err as i32),
                });
            }
            if bytes == 0 {
                return Ok(DirWaitOutcome::Changed { overflow: true });
            }
            self.collect_notify_names(bytes as usize, out_names);
            Ok(DirWaitOutcome::Changed { overflow: false })
        } else if wait_res == WAIT_OBJECT_0 + 1 {
            Ok(DirWaitOutcome::Stopped)
        } else if wait_res == WAIT_TIMEOUT {
            Ok(DirWaitOutcome::Timeout)
        } else {
            Err(win32_err("WaitForMultipleObjects(dir_watcher)"))
        }
    }

    fn collect_notify_names(&self, bytes_len: usize, out_names: &mut Vec<String>) {
        let max_bytes = bytes_len.min(self.buf.len() * size_of::<u32>());
        let base_ptr = self.buf.as_ptr().cast::<u8>();
        let mut offset = 0usize;

        while offset + size_of::<FILE_NOTIFY_INFORMATION>() <= max_bytes {
            // SAFETY: `base_ptr` is 4-byte aligned (from `[u32; 1024]`) and `NextEntryOffset`
            // advances by 4-byte-aligned offsets within `max_bytes`.
            let info = unsafe { &*(base_ptr.add(offset).cast::<FILE_NOTIFY_INFORMATION>()) };
            let name_bytes = info.FileNameLength as usize;
            let name_off = offset + std::mem::offset_of!(FILE_NOTIFY_INFORMATION, FileName);
            if name_bytes > 0 && name_bytes.is_multiple_of(2) && name_off + name_bytes <= max_bytes
            {
                // SAFETY: `name_off` is 2-byte aligned inside `self.buf` and bounded by `max_bytes`.
                let wide = unsafe {
                    std::slice::from_raw_parts(base_ptr.add(name_off).cast::<u16>(), name_bytes / 2)
                };
                out_names.push(String::from_utf16_lossy(wide));
            }
            if info.NextEntryOffset == 0 {
                break;
            }
            let next = offset.saturating_add(info.NextEntryOffset as usize);
            if next <= offset || !next.is_multiple_of(align_of::<FILE_NOTIFY_INFORMATION>()) {
                break;
            }
            offset = next;
        }
    }
}

impl Drop for OverlappedDirWatcher {
    fn drop(&mut self) {
        if self.pending && !self.dir.0.is_null() {
            // SAFETY: Cancel any in-flight `ReadDirectoryChangesW` and wait synchronously for the
            // kernel to stop referencing `self.buf` and `self.overlapped` before dropping them.
            unsafe {
                CancelIoEx(
                    self.dir.0,
                    (&raw const *self.overlapped).cast::<OVERLAPPED>(),
                );
                let mut bytes: u32 = 0;
                GetOverlappedResult(
                    self.dir.0,
                    (&raw const *self.overlapped).cast::<OVERLAPPED>(),
                    &mut bytes,
                    1,
                );
            }
            self.pending = false;
        }
    }
}

/// Returns the system uptime in milliseconds, including sleep/hibernate time
/// (`GetTickCount64`).
pub fn tick_count_ms() -> u64 {
    // SAFETY: `GetTickCount64` takes no parameters and always succeeds.
    unsafe { GetTickCount64() }
}

/// Returns monotonic time that keeps counting across sleep and hibernate
/// (`QueryInterruptTime`, 100 ns units since boot).
pub fn interrupt_time() -> Duration {
    let mut ticks: u64 = 0;
    // SAFETY: `ticks` is valid stack storage for `QueryInterruptTime`, which
    // only writes the current interrupt-time count to it.
    unsafe { QueryInterruptTime(&mut ticks) };
    Duration::from_nanos(ticks.saturating_mul(100))
}

/// Returns monotonic awake-only time excluding sleep/hibernate intervals
/// (`QueryUnbiasedInterruptTime`).
pub fn unbiased_interrupt_time() -> Duration {
    let mut ticks: u64 = 0;
    // SAFETY: `ticks` is valid stack storage for `QueryUnbiasedInterruptTime`.
    let ok = unsafe { QueryUnbiasedInterruptTime(&mut ticks) };
    if ok != 0 {
        Duration::from_nanos(ticks.saturating_mul(100))
    } else {
        Duration::from_millis(tick_count_ms())
    }
}

/// Thread-safe shutdown waker for [`WindowsNetWatcher`].
#[derive(Clone)]
pub struct WindowsNetWatcherWaker {
    stopped: Arc<AtomicBool>,
    stop_event: Arc<ManualResetEvent>,
}

impl WindowsNetWatcherWaker {
    /// Signals [`WindowsNetWatcher::wait_for_change`] to exit cleanly.
    pub fn wake(&self) {
        self.stopped.store(true, Ordering::Release);
        self.stop_event.signal();
    }
}

/// Outcome of waiting on [`WindowsNetWatcher::wait_raw`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetWatchWaitOutcome {
    Changed,
    Timeout,
    Stopped,
}

unsafe extern "system" fn ip_iface_change_cb(
    callercontext: *const c_void,
    _row: *const MIB_IPINTERFACE_ROW,
    _notificationtype: MIB_NOTIFICATION_TYPE,
) {
    if !callercontext.is_null() {
        // SAFETY: `callercontext` is `Arc::as_ptr(&self.change_event)`, kept
        // alive until after `CancelMibChangeNotify2` returns in `Drop`.
        unsafe {
            (&*callercontext.cast::<ManualResetEvent>()).signal();
        }
    }
}

unsafe extern "system" fn unicast_addr_change_cb(
    callercontext: *const c_void,
    _row: *const MIB_UNICASTIPADDRESS_ROW,
    _notificationtype: MIB_NOTIFICATION_TYPE,
) {
    if !callercontext.is_null() {
        // SAFETY: `callercontext` is `Arc::as_ptr(&self.change_event)`, kept
        // alive until after `CancelMibChangeNotify2` returns in `Drop`.
        unsafe {
            (&*callercontext.cast::<ManualResetEvent>()).signal();
        }
    }
}

/// Synchronous Windows network interface and unicast IP change watcher backed
/// by `NotifyIpInterfaceChange` and `NotifyUnicastIpAddressChange`.
pub struct WindowsNetWatcher {
    change_event: Arc<ManualResetEvent>,
    stop_event: Arc<ManualResetEvent>,
    stopped: Arc<AtomicBool>,
    iface_handle: HANDLE,
    addr_handle: HANDLE,
    _not_send: PhantomData<Cell<()>>,
}

impl WindowsNetWatcher {
    /// Registers OS IP-interface and unicast-address change notifications.
    pub fn new() -> Result<Self, WindowsError> {
        let change_event = Arc::new(ManualResetEvent::new()?);
        let stop_event = Arc::new(ManualResetEvent::new()?);
        let stopped = Arc::new(AtomicBool::new(false));
        let ctx = Arc::as_ptr(&change_event).cast::<c_void>();

        let mut iface_handle: HANDLE = null_mut();
        // SAFETY: `ctx` points to the heap-allocated `ManualResetEvent` kept
        // alive until `CancelMibChangeNotify2` finishes in `Drop`.
        let rc_iface = unsafe {
            NotifyIpInterfaceChange(
                AF_UNSPEC,
                Some(ip_iface_change_cb),
                ctx,
                0,
                &raw mut iface_handle,
            )
        };
        if rc_iface != NO_ERROR {
            return Err(WindowsError::Win32 {
                api: "NotifyIpInterfaceChange",
                source: std::io::Error::from_raw_os_error(rc_iface as i32),
            });
        }

        let mut addr_handle: HANDLE = null_mut();
        // SAFETY: Same lifetime invariant as `NotifyIpInterfaceChange`.
        let rc_addr = unsafe {
            NotifyUnicastIpAddressChange(
                AF_UNSPEC,
                Some(unicast_addr_change_cb),
                ctx,
                0,
                &raw mut addr_handle,
            )
        };
        if rc_addr != NO_ERROR {
            // SAFETY: `iface_handle` was registered above and must be cancelled
            // before dropping `change_event`.
            unsafe {
                CancelMibChangeNotify2(iface_handle);
            }
            return Err(WindowsError::Win32 {
                api: "NotifyUnicastIpAddressChange",
                source: std::io::Error::from_raw_os_error(rc_addr as i32),
            });
        }

        Ok(Self {
            change_event,
            stop_event,
            stopped,
            iface_handle,
            addr_handle,
            _not_send: PhantomData,
        })
    }

    /// Returns a thread-safe waker that unblocks [`Self::wait_for_change`].
    #[must_use]
    pub fn waker(&self) -> WindowsNetWatcherWaker {
        WindowsNetWatcherWaker {
            stopped: Arc::clone(&self.stopped),
            stop_event: Arc::clone(&self.stop_event),
        }
    }

    /// Waits up to `timeout` for a network change notification or shutdown wake.
    pub fn wait_raw(&self, timeout: Option<Duration>) -> Result<NetWatchWaitOutcome, WindowsError> {
        if self.stopped.load(Ordering::Acquire) {
            return Ok(NetWatchWaitOutcome::Stopped);
        }
        let ms = match timeout {
            Some(d) => d.as_millis().min(u128::from(INFINITE - 1)) as u32,
            None => INFINITE,
        };
        let handles = [self.change_event.0, self.stop_event.0];
        // SAFETY: Both handles are valid Win32 event handles owned until `Drop`.
        let res = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, ms) };
        if res == WAIT_OBJECT_0 {
            self.change_event.reset();
            if self.stopped.load(Ordering::Acquire) {
                Ok(NetWatchWaitOutcome::Stopped)
            } else {
                Ok(NetWatchWaitOutcome::Changed)
            }
        } else if res == WAIT_OBJECT_0 + 1 {
            Ok(NetWatchWaitOutcome::Stopped)
        } else if res == WAIT_TIMEOUT {
            Ok(NetWatchWaitOutcome::Timeout)
        } else {
            Err(win32_err("WaitForMultipleObjects(net_watcher)"))
        }
    }

    /// Blocks until a debounced (`100 ms`) network interface/address change
    /// occurs (`Ok(true)`) or shutdown is signaled (`Ok(false)`).
    pub fn wait_for_change(&self) -> Result<bool, WindowsError> {
        const DEBOUNCE: Duration = Duration::from_millis(100);
        let mut deadline: Option<std::time::Instant> = None;
        loop {
            let timeout =
                deadline.map(|dl| dl.saturating_duration_since(std::time::Instant::now()));
            match self.wait_raw(timeout)? {
                NetWatchWaitOutcome::Stopped => return Ok(false),
                NetWatchWaitOutcome::Timeout => return Ok(true),
                NetWatchWaitOutcome::Changed => {
                    deadline = Some(std::time::Instant::now() + DEBOUNCE);
                }
            }
        }
    }
}

impl Drop for WindowsNetWatcher {
    fn drop(&mut self) {
        if !self.addr_handle.is_null() {
            // SAFETY: `CancelMibChangeNotify2` waits for any running callback to
            // finish before returning, keeping `change_event` valid.
            unsafe {
                CancelMibChangeNotify2(self.addr_handle);
            }
            self.addr_handle = null_mut();
        }
        if !self.iface_handle.is_null() {
            // SAFETY: Same guarantee as above.
            unsafe {
                CancelMibChangeNotify2(self.iface_handle);
            }
            self.iface_handle = null_mut();
        }
    }
}
