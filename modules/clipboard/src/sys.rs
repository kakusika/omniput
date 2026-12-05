//! Isolated Win32 FFI boundary for `omniput-clipboard`.
//!
//! This is the **only** module in `omniput-clipboard` where `unsafe_code` is
//! allowed (`unsafe_op_in_unsafe_fn` remains `deny`). Every Win32 API call is
//! wrapped in a small safe function or RAII guard, and every `unsafe` block
//! carries its own `// SAFETY:` justification.

use std::cell::RefCell;
use std::ffi::OsStr;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::ptr::{copy_nonoverlapping, null, null_mut};
use std::sync::mpsc;
use std::time::Duration;

use omniput_clipboard_core::ClipboardFormat;
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, GetLastError, GlobalFree, HGLOBAL, HWND, INVALID_HANDLE_VALUE, LPARAM,
    LRESULT, POINT, WAIT_TIMEOUT, WPARAM,
};
use windows_sys::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE,
};
use windows_sys::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, CountClipboardFormats, EmptyClipboard,
    GetClipboardData, GetClipboardOwner, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, RemoveClipboardFormatListener, SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE,
    MSG, MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW, PostMessageW, PostQuitMessage,
    QS_ALLINPUT, RegisterClassExW, TranslateMessage, UnregisterClassW, WM_APP, WM_CLIPBOARDUPDATE,
    WM_CLOSE, WM_DESTROY, WM_RENDERALLFORMATS, WM_RENDERFORMAT, WNDCLASSEXW,
};

use crate::windows::{CF_DIB, CF_DIBV5, CF_UNICODETEXT, OPEN_CLIPBOARD_BACKOFF_MS, WinFormatIds};

/// Custom window message posted to wake command draining on the clipboard thread.
pub(crate) const WM_APP_WAKE: u32 = WM_APP + 1;
/// Custom window message posted to tear down the message-only clipboard window.
pub(crate) const WM_APP_SHUTDOWN: u32 = WM_APP + 2;

fn to_wide_nul(s: &str) -> Vec<u16> {
    let mut wide: Vec<u16> = OsStr::new(s).encode_wide().collect();
    wide.push(0);
    wide
}

fn stderr_handle_valid() -> bool {
    // SAFETY: `GetStdHandle(STD_ERROR_HANDLE)` is safe to call anytime.
    let h = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
    !h.is_null() && h != INVALID_HANDLE_VALUE
}

/// Attaches to the launching parent console if available so developer terminal
/// runs see stderr output, while remaining detached under Task Scheduler.
pub(crate) fn ensure_attached_stderr() -> bool {
    if stderr_handle_valid() {
        return true;
    }
    // SAFETY: `ATTACH_PARENT_PROCESS` safely attempts to attach to the
    // launching console if one exists and fails silently otherwise.
    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    stderr_handle_valid()
}

/// Registers a named Win32 clipboard format via `RegisterClipboardFormatW`.
pub(crate) fn register_clipboard_format(name: &str) -> Result<u32, String> {
    let wide = to_wide_nul(name);
    // SAFETY: `wide` is a NUL-terminated UTF-16 string.
    let id = unsafe { RegisterClipboardFormatW(wide.as_ptr()) };
    if id == 0 {
        Err(format!(
            "RegisterClipboardFormatW({name}) failed: {}",
            io::Error::last_os_error()
        ))
    } else {
        Ok(id)
    }
}

/// Returns the current clipboard owner `HWND` as a `usize`, or `None` if unowned.
pub(crate) fn get_clipboard_owner() -> Option<usize> {
    // SAFETY: `GetClipboardOwner` takes no arguments and is safe to call from any thread.
    let owner = unsafe { GetClipboardOwner() };
    if owner.is_null() {
        None
    } else {
        Some(owner as usize)
    }
}

struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        // SAFETY: `ClipboardGuard` is only constructed after `OpenClipboard` succeeded.
        unsafe {
            CloseClipboard();
        }
    }
}

struct GlobalLockGuard {
    handle: HGLOBAL,
    ptr: *const u8,
}

impl GlobalLockGuard {
    fn lock(handle: HGLOBAL) -> Option<Self> {
        // SAFETY: `handle` is a non-null clipboard `HGLOBAL` obtained from `GetClipboardData`.
        let ptr = unsafe { GlobalLock(handle) };
        if ptr.is_null() {
            None
        } else {
            Some(Self {
                handle,
                ptr: ptr.cast::<u8>(),
            })
        }
    }
}

impl Drop for GlobalLockGuard {
    fn drop(&mut self) {
        // SAFETY: `self.handle` was successfully locked by `GlobalLock`.
        unsafe {
            GlobalUnlock(self.handle);
        }
    }
}

/// Owned `HGLOBAL` allocated via `GlobalAlloc(GMEM_MOVEABLE, ...)` that frees
/// itself on drop unless ownership is transferred to `SetClipboardData`.
struct OwnedGlobalMem(HGLOBAL);

impl OwnedGlobalMem {
    fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        // Win32 `GlobalAlloc(GMEM_MOVEABLE, 0)` can behave inconsistently across
        // layers; allocate at least 1 byte if `bytes` is empty.
        let alloc_len = bytes.len().max(1);
        // SAFETY: `GlobalAlloc` with `GMEM_MOVEABLE` allocates `alloc_len` bytes.
        let h = unsafe { GlobalAlloc(GMEM_MOVEABLE, alloc_len) };
        if h.is_null() {
            return Err(format!(
                "GlobalAlloc failed: {}",
                io::Error::last_os_error()
            ));
        }
        let guard = Self(h);
        // SAFETY: `guard.0` is a valid newly allocated moveable `HGLOBAL`.
        let ptr = unsafe { GlobalLock(guard.0) };
        if ptr.is_null() {
            return Err(format!("GlobalLock failed: {}", io::Error::last_os_error()));
        }
        if !bytes.is_empty() {
            // SAFETY: `ptr` points to `alloc_len >= bytes.len()` writable bytes
            // and does not overlap with `bytes`.
            unsafe {
                copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
            }
        }
        // SAFETY: `guard.0` was locked above and is unlocked before handing to clipboard.
        unsafe {
            GlobalUnlock(guard.0);
        }
        Ok(guard)
    }

    fn into_clipboard(mut self, format_id: u32) -> Result<(), String> {
        let h = self.0;
        // SAFETY: Clipboard is already open and `h` is an unlocked `HGLOBAL`.
        let res = unsafe { SetClipboardData(format_id, h) };
        if res.is_null() {
            // `self` still owns `h` and will call `GlobalFree` on drop.
            Err(format!(
                "SetClipboardData({format_id}) failed: {}",
                io::Error::last_os_error()
            ))
        } else {
            // Windows clipboard now owns `h`; disarm `Drop`.
            self.0 = null_mut();
            Ok(())
        }
    }
}

impl Drop for OwnedGlobalMem {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Ownership was not transferred to `SetClipboardData`, so we free `self.0`.
            unsafe {
                GlobalFree(self.0);
            }
            self.0 = null_mut();
        }
    }
}

/// Allocates global memory for `bytes` and calls `SetClipboardData(format_id, h)`.
pub(crate) fn set_clipboard_bytes_on_open(format_id: u32, bytes: &[u8]) -> Result<(), String> {
    OwnedGlobalMem::from_bytes(bytes)?.into_clipboard(format_id)
}

/// Registers delayed rendering (`SetClipboardData(format_id, NULL)`) on an open clipboard.
pub(crate) fn set_clipboard_delayed_on_open(format_id: u32) -> Result<(), String> {
    // SAFETY: Clipboard is open and owned by our window; `NULL` requests `WM_RENDERFORMAT`.
    let res = unsafe { SetClipboardData(format_id, null_mut()) };
    if res.is_null() {
        // Note: `SetClipboardData(fmt, NULL)` returns `NULL` on BOTH delayed-render
        // registration success (GetLastError == 0) AND failure (GetLastError != 0)!
        // SAFETY: Reads thread-local last error set by `SetClipboardData`.
        let err = unsafe { GetLastError() };
        if err != 0 {
            return Err(format!(
                "SetClipboardData({format_id}, NULL) failed: {}",
                io::Error::from_raw_os_error(err as i32)
            ));
        }
    }
    Ok(())
}

/// Opens the clipboard from a worker thread using bounded stepped sleeps
/// (never busy-waiting) when another process temporarily holds it.
fn open_clipboard_sleep_retry(owner: HWND) -> Result<ClipboardGuard, String> {
    for (idx, &delay_ms) in OPEN_CLIPBOARD_BACKOFF_MS.iter().enumerate() {
        // SAFETY: `owner` is either null (read-only open) or a valid window handle.
        if unsafe { OpenClipboard(owner) } != 0 {
            return Ok(ClipboardGuard);
        }
        // SAFETY: Reads thread-local error immediately after failed `OpenClipboard`.
        let code = unsafe { GetLastError() };
        if code != ERROR_ACCESS_DENIED && idx + 1 >= 3 {
            return Err(format!(
                "OpenClipboard failed: {}",
                io::Error::from_raw_os_error(code as i32)
            ));
        }
        std::thread::sleep(Duration::from_millis(u64::from(delay_ms)));
    }
    // SAFETY: Final attempt after backoff schedule.
    if unsafe { OpenClipboard(owner) } != 0 {
        Ok(ClipboardGuard)
    } else {
        Err(format!(
            "OpenClipboard timed out: {}",
            io::Error::last_os_error()
        ))
    }
}

/// Opens the clipboard on the message-only window thread without blocking the
/// window queue: waits between retries using `MsgWaitForMultipleObjects` and
/// pumps pending non-command messages.
fn open_clipboard_pumping(hwnd: HWND) -> Result<ClipboardGuard, String> {
    for (idx, &delay_ms) in OPEN_CLIPBOARD_BACKOFF_MS.iter().enumerate() {
        // SAFETY: `hwnd` is a valid window created on this thread.
        if unsafe { OpenClipboard(hwnd) } != 0 {
            return Ok(ClipboardGuard);
        }
        // SAFETY: Reads thread-local error immediately after failed `OpenClipboard`.
        let code = unsafe { GetLastError() };
        if code != ERROR_ACCESS_DENIED && idx + 1 >= 3 {
            return Err(format!(
                "OpenClipboard failed: {}",
                io::Error::from_raw_os_error(code as i32)
            ));
        }
        // SAFETY: `nCount = 0` waits up to `delay_ms` or until input/messages arrive,
        // avoiding busy-waiting while keeping the message loop responsive.
        let wait_res = unsafe { MsgWaitForMultipleObjects(0, null(), 0, delay_ms, QS_ALLINPUT) };
        if wait_res != WAIT_TIMEOUT {
            pump_pending_messages();
        }
    }
    // SAFETY: Final attempt after backoff schedule.
    if unsafe { OpenClipboard(hwnd) } != 0 {
        Ok(ClipboardGuard)
    } else {
        Err(format!(
            "OpenClipboard timed out: {}",
            io::Error::last_os_error()
        ))
    }
}

fn pump_pending_messages() {
    let mut msg = MSG {
        hwnd: null_mut(),
        message: 0,
        wParam: 0,
        lParam: 0,
        time: 0,
        pt: POINT { x: 0, y: 0 },
    };
    // SAFETY: `msg` is valid stack storage on the window thread.
    while unsafe { PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) } != 0 {
        // SAFETY: Standard Win32 message dispatch for pumped messages.
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

pub(crate) enum RawReadError {
    TooLarge {
        format: Option<ClipboardFormat>,
        size: u64,
    },
    Io(String),
}

pub(crate) struct ClipboardRawRead {
    pub(crate) text_utf16: Option<Vec<u8>>,
    pub(crate) html: Option<Vec<u8>>,
    pub(crate) png: Option<Vec<u8>>,
    pub(crate) dib_v5: Option<Vec<u8>>,
    pub(crate) dib: Option<Vec<u8>>,
    pub(crate) has_exclude_monitor: bool,
    pub(crate) can_history: Option<Vec<u8>>,
    pub(crate) can_cloud: Option<Vec<u8>>,
}

fn read_open_format_bytes(
    format_id: u32,
    canonical: Option<ClipboardFormat>,
    raw_cap: u64,
) -> Result<Option<Vec<u8>>, RawReadError> {
    // SAFETY: Clipboard is currently open; `IsClipboardFormatAvailable` queries format presence.
    if unsafe { IsClipboardFormatAvailable(format_id) } == 0 {
        return Ok(None);
    }
    // SAFETY: Clipboard is open; `GetClipboardData` returns a clipboard-owned handle or NULL.
    let handle = unsafe { GetClipboardData(format_id) };
    if handle.is_null() {
        return Ok(None);
    }
    // SAFETY: `handle` is an `HGLOBAL` from `GetClipboardData` for text/HTML/PNG/DIB/DWORD formats.
    let size = unsafe { GlobalSize(handle) } as u64;
    if size > raw_cap {
        return Err(RawReadError::TooLarge {
            format: canonical,
            size,
        });
    }
    let Some(lock) = GlobalLockGuard::lock(handle) else {
        return Err(RawReadError::Io(format!(
            "GlobalLock failed reading clipboard format {format_id}: {}",
            io::Error::last_os_error()
        )));
    };
    let len = size as usize;
    let mut out = vec![0u8; len];
    if len > 0 {
        // SAFETY: `lock.ptr` is locked for at least `size` bytes (`len <= GlobalSize(handle)`),
        // and `out` is a freshly allocated non-overlapping buffer of `len` bytes.
        unsafe {
            copy_nonoverlapping(lock.ptr, out.as_mut_ptr(), len);
        }
    }
    Ok(Some(out))
}

/// Reads all supported raw clipboard bytes off the window thread while holding
/// `OpenClipboard(NULL)` only for the fast handle copies.
pub(crate) fn read_clipboard_raw(
    ids: &WinFormatIds,
    our_hwnd: usize,
    max_bytes: u64,
) -> Result<Option<ClipboardRawRead>, RawReadError> {
    if get_clipboard_owner() == Some(our_hwnd) {
        return Ok(None);
    }
    let _guard = open_clipboard_sleep_retry(null_mut()).map_err(RawReadError::Io)?;
    if get_clipboard_owner() == Some(our_hwnd) {
        return Ok(None);
    }
    // SAFETY: Clipboard is open; checks our private marker format as a secondary no-echo guard.
    if unsafe { IsClipboardFormatAvailable(ids.owner_marker) } != 0 {
        return Ok(None);
    }

    // Allow headroom for UTF-16 -> UTF-8 (2x) and CF_HTML headers; exact `max_bytes`
    // validation still runs after decoding/normalization.
    let text_cap = max_bytes.saturating_mul(2).saturating_add(4096);
    let image_cap = max_bytes.saturating_mul(4).max(1024 * 1024);

    // SAFETY: Clipboard is open; queries presence of monitor exclusion marker.
    let has_exclude_monitor = unsafe { IsClipboardFormatAvailable(ids.exclude_monitor) } != 0;
    let can_history = read_open_format_bytes(ids.can_history, None, 64)?;
    let can_cloud = read_open_format_bytes(ids.can_cloud, None, 64)?;

    let text_utf16 = read_open_format_bytes(CF_UNICODETEXT, Some(ClipboardFormat::Text), text_cap)?;
    let html = read_open_format_bytes(ids.html, Some(ClipboardFormat::Html), text_cap)?;

    let png = read_open_format_bytes(ids.png, Some(ClipboardFormat::ImagePng), max_bytes)?;
    let (dib_v5, dib) = if png.is_some() {
        (None, None)
    } else {
        let v5 = read_open_format_bytes(CF_DIBV5, Some(ClipboardFormat::ImagePng), image_cap)?;
        if v5.is_some() {
            (v5, None)
        } else {
            (
                None,
                read_open_format_bytes(CF_DIB, Some(ClipboardFormat::ImagePng), image_cap)?,
            )
        }
    };

    Ok(Some(ClipboardRawRead {
        text_utf16,
        html,
        png,
        dib_v5,
        dib,
        has_exclude_monitor,
        can_history,
        can_cloud,
    }))
}

/// Replaces the clipboard contents while taking ownership for `hwnd`.
///
/// Entries with `Some(bytes)` are written immediately via `GlobalAlloc`;
/// entries with `None` register Win32 delayed rendering (`WM_RENDERFORMAT`).
pub(crate) fn write_clipboard_entries(
    hwnd_raw: usize,
    entries: &[(u32, Option<Vec<u8>>)],
) -> Result<(), String> {
    let hwnd = hwnd_raw as HWND;
    let _guard = open_clipboard_pumping(hwnd)?;
    // SAFETY: Clipboard is open with `hwnd` as owner; `EmptyClipboard` clears
    // prior data and assigns clipboard ownership to `hwnd`.
    if unsafe { EmptyClipboard() } == 0 {
        return Err(format!(
            "EmptyClipboard failed: {}",
            io::Error::last_os_error()
        ));
    }
    for (fmt_id, payload) in entries {
        match payload {
            Some(bytes) => set_clipboard_bytes_on_open(*fmt_id, bytes)?,
            None => set_clipboard_delayed_on_open(*fmt_id)?,
        }
    }
    Ok(())
}

/// Clears the clipboard ONLY if `hwnd_raw` still owns it.
pub(crate) fn clear_clipboard_if_owner(hwnd_raw: usize) -> Result<(), String> {
    if get_clipboard_owner() != Some(hwnd_raw) {
        return Ok(());
    }
    let hwnd = hwnd_raw as HWND;
    let _guard = open_clipboard_pumping(hwnd)?;
    if get_clipboard_owner() != Some(hwnd_raw) {
        return Ok(());
    }
    // SAFETY: Clipboard is open and verified to still belong to `hwnd`.
    if unsafe { EmptyClipboard() } == 0 {
        return Err(format!(
            "EmptyClipboard failed during clear: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// Commands dispatched to the message-only clipboard window thread.
pub(crate) trait WinWindowHandler: 'static {
    fn on_clipboard_update(&mut self, has_formats: bool);
    fn on_render_format(&mut self, format_id: u32) -> Option<Vec<u8>>;
    fn on_render_all_formats(&mut self) -> Vec<(u32, Vec<u8>)>;
    fn on_wake(&mut self, hwnd_raw: usize);
}

struct WindowTlsState {
    handler: Box<dyn WinWindowHandler>,
    shutting_down: bool,
}

thread_local! {
    static WINDOW_STATE: RefCell<Option<WindowTlsState>> = const { RefCell::new(None) };
}

unsafe extern "system" fn clipboard_wnd_proc(
    hwnd: HWND,
    msg: u32,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            // Suppress echo when our own message-only window owns the clipboard
            // or while shutting down (`WM_RENDERALLFORMATS` / `EmptyClipboard`).
            if get_clipboard_owner() != Some(hwnd as usize) {
                // SAFETY: `CountClipboardFormats` reads the system clipboard format count.
                let count = unsafe { CountClipboardFormats() };
                WINDOW_STATE.with_borrow_mut(|slot| {
                    if let Some(st) = slot.as_mut()
                        && !st.shutting_down
                    {
                        st.handler.on_clipboard_update(count > 0);
                    }
                });
            }
            0
        }
        WM_RENDERFORMAT => {
            let format_id = w_param as u32;
            let payload = WINDOW_STATE.with_borrow_mut(|slot| {
                slot.as_mut()
                    .and_then(|st| st.handler.on_render_format(format_id))
            });
            if let Some(bytes) = payload {
                // Clipboard is already open during `WM_RENDERFORMAT`; never call
                // `OpenClipboard` or `CloseClipboard` here.
                let _ = set_clipboard_bytes_on_open(format_id, &bytes);
            }
            0
        }
        WM_RENDERALLFORMATS => {
            let items = WINDOW_STATE.with_borrow_mut(|slot| {
                if let Some(st) = slot.as_mut() {
                    st.shutting_down = true;
                    st.handler.on_render_all_formats()
                } else {
                    Vec::new()
                }
            });
            if !items.is_empty()
                && get_clipboard_owner() == Some(hwnd as usize)
                && let Ok(_guard) = open_clipboard_pumping(hwnd)
            {
                // SAFETY: Per Win32 `WM_RENDERALLFORMATS` contract, `OpenClipboard` +
                // `EmptyClipboard` + `SetClipboardData` preserves rendered formats
                // after owner window destruction while clearing unrendered NULL entries.
                if unsafe { EmptyClipboard() } != 0 {
                    for (fmt_id, bytes) in items {
                        let _ = set_clipboard_bytes_on_open(fmt_id, &bytes);
                    }
                }
            }
            0
        }
        WM_APP_WAKE => 0,
        WM_APP_SHUTDOWN | WM_CLOSE => {
            WINDOW_STATE.with_borrow_mut(|slot| {
                if let Some(st) = slot.as_mut() {
                    st.shutting_down = true;
                }
            });
            // SAFETY: `hwnd` is owned by this thread; destroying it emits
            // `WM_RENDERALLFORMATS` (if delayed formats remain) and `WM_DESTROY`.
            unsafe {
                DestroyWindow(hwnd);
            }
            0
        }
        WM_DESTROY => {
            // SAFETY: `hwnd` was registered with `AddClipboardFormatListener`.
            unsafe {
                let _ = RemoveClipboardFormatListener(hwnd);
                PostQuitMessage(0);
            }
            0
        }
        // SAFETY: Default Win32 message handler for all unhandled messages.
        _ => unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) },
    }
}

struct ListenerGuard(HWND);

impl Drop for ListenerGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a valid window with `AddClipboardFormatListener` armed.
            unsafe {
                let _ = RemoveClipboardFormatListener(self.0);
            }
        }
    }
}

/// Runs the dedicated message-only Win32 clipboard window loop on the current thread.
pub(crate) fn run_clipboard_window_loop(
    handler: Box<dyn WinWindowHandler>,
    startup_tx: mpsc::Sender<Result<usize, String>>,
) {
    // SAFETY: Passing null returns the current executable module's `HINSTANCE`.
    let hinstance = unsafe { GetModuleHandleW(null()) };
    // SAFETY: Always safe to query current thread ID.
    let tid = unsafe { GetCurrentThreadId() };
    let class_name = to_wide_nul(&format!("omniput_win_clipboard_{tid}"));
    let empty_title = [0u16; 1];

    // SAFETY: `WNDCLASSEXW` is zero-initialized before setting required fields.
    let mut wc: WNDCLASSEXW = unsafe { zeroed() };
    wc.cbSize = size_of::<WNDCLASSEXW>() as u32;
    wc.lpfnWndProc = Some(clipboard_wnd_proc);
    wc.hInstance = hinstance;
    wc.lpszClassName = class_name.as_ptr();

    // SAFETY: `wc` is valid and `class_name` is NUL-terminated.
    let atom = unsafe { RegisterClassExW(&wc) };
    if atom == 0 {
        let _ = startup_tx.send(Err(format!(
            "RegisterClassExW failed: {}",
            io::Error::last_os_error()
        )));
        return;
    }

    // SAFETY: Creates a hidden message-only window (`HWND_MESSAGE`) on this thread.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            empty_title.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            hinstance,
            null(),
        )
    };
    if hwnd.is_null() {
        let err = format!(
            "CreateWindowExW(HWND_MESSAGE) failed: {}",
            io::Error::last_os_error()
        );
        // SAFETY: `class_name` was registered on `hinstance`.
        unsafe {
            UnregisterClassW(class_name.as_ptr(), hinstance);
        }
        let _ = startup_tx.send(Err(err));
        return;
    }

    // SAFETY: `hwnd` is a valid window handle owned by this thread.
    if unsafe { AddClipboardFormatListener(hwnd) } == 0 {
        let err = format!(
            "AddClipboardFormatListener failed: {}",
            io::Error::last_os_error()
        );
        // SAFETY: Clean up created window and registered class on failure.
        unsafe {
            let _ = DestroyWindow(hwnd);
            UnregisterClassW(class_name.as_ptr(), hinstance);
        }
        let _ = startup_tx.send(Err(err));
        return;
    }
    let _listener_guard = ListenerGuard(hwnd);

    WINDOW_STATE.with_borrow_mut(|slot| {
        *slot = Some(WindowTlsState {
            handler,
            shutting_down: false,
        });
    });

    let hwnd_raw = hwnd as usize;
    let _ = startup_tx.send(Ok(hwnd_raw));

    let mut msg = MSG {
        hwnd: null_mut(),
        message: 0,
        wParam: 0,
        lParam: 0,
        time: 0,
        pt: POINT { x: 0, y: 0 },
    };
    loop {
        // SAFETY: `msg` is valid writable storage on the window thread.
        let ret = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
        if ret <= 0 {
            break;
        }
        // SAFETY: `msg` was initialized by `GetMessageW`.
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        // Drain queued commands outside `wnd_proc` so `open_clipboard_pumping`
        // can pump messages without ever re-entering command handling.
        WINDOW_STATE.with_borrow_mut(|slot| {
            if let Some(st) = slot.as_mut() {
                st.handler.on_wake(hwnd_raw);
            }
        });
    }

    WINDOW_STATE.with_borrow_mut(|slot| {
        *slot = None;
    });
    // SAFETY: Destroy window if still present and unregister class on thread exit.
    unsafe {
        let _ = DestroyWindow(hwnd);
        UnregisterClassW(class_name.as_ptr(), hinstance);
    }
}

/// Posts a wake or shutdown message to the clipboard message-only window.
pub(crate) fn post_window_message(hwnd_raw: usize, msg: u32) -> bool {
    if hwnd_raw == 0 {
        return false;
    }
    // SAFETY: `PostMessageW` is thread-safe; if the window already closed it
    // returns 0 harmlessly.
    unsafe { PostMessageW(hwnd_raw as HWND, msg, 0, 0) != 0 }
}
