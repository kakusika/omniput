//! Windows Win32 + Slint backend for `omniput-drop`.
//!
//! Hosts a hidden `WM_COPYDATA` control window (`OmniputDropControlWindow`),
//! subclasses the `DropSenderOverlay` HWND to accept native `WM_DROPFILES`
//! drag-and-drop, and configures `DropReceiveToast` with `WS_EX_NOACTIVATE`
//! at the bottom-right of the primary monitor work area.

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod platform {
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::ptr::{null, null_mut};
    use std::rc::Rc;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicIsize, AtomicU8, AtomicU32, Ordering};
    use std::time::Instant;

    use omniput_ipc::IpcEndpoint;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use slint::{
        ComponentHandle, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel,
    };
    use windows_sys::Win32::Foundation::{
        E_NOINTERFACE, HWND, LPARAM, LRESULT, POINT, POINTL, RECT, S_OK, WPARAM,
    };
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
    };
    use windows_sys::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, STGMEDIUM, TYMED_HGLOBAL};
    use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Ole::{
        CF_HDROP, DROPEFFECT_COPY, DROPEFFECT_NONE, OleInitialize, OleUninitialize,
        RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop,
    };
    use windows_sys::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, CreateWindowExW, DefWindowProcW, DispatchMessageW, FindWindowW,
        GWL_EXSTYLE, GWLP_WNDPROC, GetCursorPos, GetMessageW, GetWindowLongPtrW, HWND_TOPMOST,
        LWA_ALPHA, MSG, RegisterClassW, SMTO_ABORTIFHUNG, SW_HIDE, SW_SHOWNOACTIVATE,
        SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
        SendMessageTimeoutW, SetLayeredWindowAttributes, SetTimer, SetWindowLongPtrW, SetWindowPos,
        ShowWindow, TranslateMessage, WM_COPYDATA, WM_DROPFILES, WM_TIMER, WNDCLASSW,
        WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_POPUP,
    };
    use windows_sys::core::{GUID, HRESULT};

    use crate::config::DropEdge;
    use crate::control::{DropCommand, parse_command};
    use crate::engine::{DropUiSnapshot, EngineAction, EngineHandle, spawn_engine};
    use crate::picker;
    use crate::storage::{open_file, pin_in_ref, reveal_in_folder};
    use crate::{DropPeerItem, DropReceiveToast, DropSenderOverlay, theme};

    pub const CONTROL_WINDOW_CLASS_NAME: &str = "OmniputDropControlWindow";
    const EDGE_WINDOW_CLASS_NAME: &str = "OmniputDropEdgeSensorWindow";
    const COPYDATA_DROP_CMD: usize = 0x4F50_4452; // "OPDR"
    const MAX_CMD_BYTES: usize = 4096;
    const SEND_TIMEOUT_MS: u32 = 500;
    const SENDER_W: i32 = 360;
    const SENDER_H: i32 = 264;
    const TOAST_W: i32 = 344;
    const TOAST_H: i32 = 112;
    const EDGE_STRIP_THICKNESS: i32 = 4;
    const EDGE_STRIP_HORIZONTAL_LEN: i32 = 420;
    const EDGE_STRIP_VERTICAL_LEN: i32 = 360;
    const EDGE_TIMER_ID: usize = 1;

    type ControlCb = Box<dyn Fn(String) + Send + Sync>;
    static CONTROL_CB: OnceLock<ControlCb> = OnceLock::new();
    static DROP_ENGINE: OnceLock<EngineHandle> = OnceLock::new();
    static ORIG_SENDER_WNDPROC: AtomicIsize = AtomicIsize::new(0);
    static DESIRED_EDGE: AtomicU8 = AtomicU8::new(0);

    fn encode_edge(edge: DropEdge) -> u8 {
        match edge {
            DropEdge::Off => 0,
            DropEdge::Top => 1,
            DropEdge::Bottom => 2,
            DropEdge::Left => 3,
            DropEdge::Right => 4,
        }
    }

    fn decode_edge(code: u8) -> DropEdge {
        match code {
            1 => DropEdge::Top,
            2 => DropEdge::Bottom,
            3 => DropEdge::Left,
            4 => DropEdge::Right,
            _ => DropEdge::Off,
        }
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn send_control_command(command: &str) -> io::Result<()> {
        let class_w = to_wide_null(CONTROL_WINDOW_CLASS_NAME);
        let hwnd = unsafe { FindWindowW(class_w.as_ptr(), null()) };
        if hwnd.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no running omniput-drop instance found",
            ));
        }
        let bytes = command.as_bytes();
        let cds = COPYDATASTRUCT {
            dwData: COPYDATA_DROP_CMD,
            cbData: bytes.len() as u32,
            lpData: bytes.as_ptr() as *mut c_void,
        };
        let mut result: usize = 0;
        let ok = unsafe {
            SendMessageTimeoutW(
                hwnd,
                WM_COPYDATA,
                0,
                (&raw const cds) as LPARAM,
                SMTO_ABORTIFHUNG,
                SEND_TIMEOUT_MS,
                &raw mut result,
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    unsafe extern "system" fn control_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_COPYDATA && lparam != 0 {
            let cds = unsafe { &*(lparam as *const COPYDATASTRUCT) };
            let len = cds.cbData as usize;
            if cds.dwData == COPYDATA_DROP_CMD
                && !cds.lpData.is_null()
                && len > 0
                && len <= MAX_CMD_BYTES
            {
                let bytes = unsafe { std::slice::from_raw_parts(cds.lpData as *const u8, len) };
                if let Ok(text) = std::str::from_utf8(bytes)
                    && let Some(cb) = CONTROL_CB.get()
                {
                    cb(text.to_string());
                }
                return 1;
            }
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    unsafe extern "system" fn sender_subclass_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_DROPFILES {
            let hdrop = wparam as HDROP;
            let mut dropped = Vec::new();
            unsafe {
                let count = DragQueryFileW(hdrop, u32::MAX, null_mut(), 0);
                for i in 0..count {
                    let len = DragQueryFileW(hdrop, i, null_mut(), 0);
                    if len > 0 {
                        let mut buf = vec![0u16; (len + 1) as usize];
                        DragQueryFileW(hdrop, i, buf.as_mut_ptr(), len + 1);
                        dropped.push(PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])));
                    }
                }
                DragFinish(hdrop);
            }
            if !dropped.is_empty()
                && let Some(eng) = DROP_ENGINE.get()
            {
                eng.send(EngineAction::QueueFiles(dropped));
            }
            return 0;
        }
        let orig = ORIG_SENDER_WNDPROC.load(Ordering::Acquire);
        if orig != 0 {
            let proc_fn: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT =
                unsafe { std::mem::transmute(orig) };
            unsafe { CallWindowProcW(Some(proc_fn), hwnd, msg, wparam, lparam) }
        } else {
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }

    fn spawn_control_listener<F>(on_cmd: F)
    where
        F: Fn(String) + Send + Sync + 'static,
    {
        let _ = CONTROL_CB.set(Box::new(on_cmd));
        let _ = std::thread::Builder::new()
            .name("drop-win-control".into())
            .spawn(|| unsafe {
                let hinstance = GetModuleHandleW(null());
                let class_w = to_wide_null(CONTROL_WINDOW_CLASS_NAME);
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(control_wnd_proc),
                    hInstance: hinstance,
                    lpszClassName: class_w.as_ptr(),
                    ..std::mem::zeroed()
                };
                RegisterClassW(&raw const wc);
                let hwnd = CreateWindowExW(
                    0,
                    class_w.as_ptr(),
                    class_w.as_ptr(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    null_mut(),
                    null_mut(),
                    hinstance,
                    null(),
                );
                if hwnd.is_null() {
                    return;
                }
                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&raw mut msg, null_mut(), 0, 0) > 0 {
                    TranslateMessage(&raw const msg);
                    DispatchMessageW(&raw const msg);
                }
            });
    }

    fn hwnd_from_slint(window: &slint::Window) -> Option<HWND> {
        let handle = window.window_handle();
        let raw = handle.window_handle().ok()?.as_raw();
        match raw {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get() as HWND),
            _ => None,
        }
    }

    fn primary_work_area() -> (i32, i32, i32, i32) {
        unsafe {
            let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                rcMonitor: RECT {
                    left: 0,
                    top: 0,
                    right: 1920,
                    bottom: 1080,
                },
                rcWork: RECT {
                    left: 0,
                    top: 0,
                    right: 1920,
                    bottom: 1080,
                },
                dwFlags: 0,
            };
            if !hmon.is_null() && GetMonitorInfoW(hmon, &raw mut info) != 0 {
                let r = info.rcWork;
                return (r.left, r.top, r.right, r.bottom);
            }
        }
        (0, 0, 1920, 1080)
    }

    const IID_IUNKNOWN: GUID = GUID {
        data1: 0x0000_0000,
        data2: 0x0000,
        data3: 0x0000,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };
    const IID_IDROPTARGET: GUID = GUID {
        data1: 0x0000_0122,
        data2: 0x0000,
        data3: 0x0000,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };

    fn guid_eq(a: &GUID, b: &GUID) -> bool {
        a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
    }

    fn hdrop_format_etc() -> FORMATETC {
        FORMATETC {
            cfFormat: CF_HDROP,
            ptd: null_mut(),
            dwAspect: DVASPECT_CONTENT,
            lindex: -1,
            tymed: TYMED_HGLOBAL as u32,
        }
    }

    #[repr(C)]
    struct IDataObjectVtbl {
        query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        get_data: unsafe extern "system" fn(*mut c_void, *const FORMATETC, *mut STGMEDIUM) -> HRESULT,
        get_data_here: unsafe extern "system" fn(*mut c_void, *const FORMATETC, *mut STGMEDIUM) -> HRESULT,
        query_get_data: unsafe extern "system" fn(*mut c_void, *const FORMATETC) -> HRESULT,
    }

    unsafe fn data_object_has_files(data_obj: *mut c_void) -> bool {
        if data_obj.is_null() {
            return false;
        }
        let vtbl = unsafe { *(data_obj as *const *const IDataObjectVtbl) };
        if vtbl.is_null() {
            return false;
        }
        let fmt = hdrop_format_etc();
        unsafe { ((*vtbl).query_get_data)(data_obj, &raw const fmt) == S_OK }
    }

    unsafe fn data_object_extract_files(data_obj: *mut c_void) -> Vec<PathBuf> {
        let mut files = Vec::new();
        if data_obj.is_null() {
            return files;
        }
        let vtbl = unsafe { *(data_obj as *const *const IDataObjectVtbl) };
        if vtbl.is_null() {
            return files;
        }
        let fmt = hdrop_format_etc();
        let mut medium: STGMEDIUM = unsafe { std::mem::zeroed() };
        if unsafe { ((*vtbl).get_data)(data_obj, &raw const fmt, &raw mut medium) } != S_OK {
            return files;
        }
        let hdrop = unsafe { medium.u.hGlobal } as HDROP;
        if !hdrop.is_null() {
            let count = unsafe { DragQueryFileW(hdrop, u32::MAX, null_mut(), 0) };
            for i in 0..count {
                let len = unsafe { DragQueryFileW(hdrop, i, null_mut(), 0) };
                if len > 0 {
                    let mut buf = vec![0u16; (len + 1) as usize];
                    unsafe { DragQueryFileW(hdrop, i, buf.as_mut_ptr(), len + 1) };
                    files.push(PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])));
                }
            }
        }
        unsafe { ReleaseStgMedium(&raw mut medium) };
        files
    }

    #[repr(C)]
    struct IDropTargetVtbl {
        query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        drag_enter: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, POINTL, *mut u32) -> HRESULT,
        drag_over: unsafe extern "system" fn(*mut c_void, u32, POINTL, *mut u32) -> HRESULT,
        drag_leave: unsafe extern "system" fn(*mut c_void) -> HRESULT,
        drop: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, POINTL, *mut u32) -> HRESULT,
    }

    #[repr(C)]
    struct EdgeDropTarget {
        vtbl: *const IDropTargetVtbl,
        ref_count: AtomicU32,
        active_file_drag: bool,
    }

    static EDGE_DROP_TARGET_VTBL: IDropTargetVtbl = IDropTargetVtbl {
        query_interface: edge_dt_query_interface,
        add_ref: edge_dt_add_ref,
        release: edge_dt_release,
        drag_enter: edge_dt_drag_enter,
        drag_over: edge_dt_drag_over,
        drag_leave: edge_dt_drag_leave,
        drop: edge_dt_drop,
    };

    unsafe extern "system" fn edge_dt_query_interface(
        this: *mut c_void,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> HRESULT {
        if ppv.is_null() {
            return E_NOINTERFACE;
        }
        if !riid.is_null() {
            let iid = unsafe { &*riid };
            if guid_eq(iid, &IID_IUNKNOWN) || guid_eq(iid, &IID_IDROPTARGET) {
                unsafe {
                    *ppv = this;
                    edge_dt_add_ref(this);
                }
                return S_OK;
            }
        }
        unsafe { *ppv = null_mut() };
        E_NOINTERFACE
    }

    unsafe extern "system" fn edge_dt_add_ref(this: *mut c_void) -> u32 {
        let obj = unsafe { &*(this as *const EdgeDropTarget) };
        obj.ref_count.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn edge_dt_release(this: *mut c_void) -> u32 {
        let obj = unsafe { &*(this as *const EdgeDropTarget) };
        let prev = obj.ref_count.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            unsafe {
                drop(Box::from_raw(this as *mut EdgeDropTarget));
            }
            0
        } else {
            prev - 1
        }
    }

    unsafe extern "system" fn edge_dt_drag_enter(
        this: *mut c_void,
        data_obj: *mut c_void,
        _grf_key_state: u32,
        _pt: POINTL,
        pdw_effect: *mut u32,
    ) -> HRESULT {
        let obj = unsafe { &mut *(this as *mut EdgeDropTarget) };
        let has_files = unsafe { data_object_has_files(data_obj) };
        obj.active_file_drag = has_files;
        if !pdw_effect.is_null() {
            unsafe {
                *pdw_effect = if has_files {
                    DROPEFFECT_COPY
                } else {
                    DROPEFFECT_NONE
                };
            }
        }
        if has_files {
            let edge = decode_edge(DESIRED_EDGE.load(Ordering::Relaxed));
            if edge != DropEdge::Off
                && let Some(eng) = DROP_ENGINE.get()
            {
                eng.send(EngineAction::OpenSenderAtEdge(edge));
            }
        }
        S_OK
    }

    unsafe extern "system" fn edge_dt_drag_over(
        this: *mut c_void,
        _grf_key_state: u32,
        _pt: POINTL,
        pdw_effect: *mut u32,
    ) -> HRESULT {
        let obj = unsafe { &*(this as *const EdgeDropTarget) };
        if !pdw_effect.is_null() {
            unsafe {
                *pdw_effect = if obj.active_file_drag {
                    DROPEFFECT_COPY
                } else {
                    DROPEFFECT_NONE
                };
            }
        }
        S_OK
    }

    unsafe extern "system" fn edge_dt_drag_leave(this: *mut c_void) -> HRESULT {
        let obj = unsafe { &mut *(this as *mut EdgeDropTarget) };
        obj.active_file_drag = false;
        S_OK
    }

    unsafe extern "system" fn edge_dt_drop(
        this: *mut c_void,
        data_obj: *mut c_void,
        _grf_key_state: u32,
        _pt: POINTL,
        pdw_effect: *mut u32,
    ) -> HRESULT {
        let obj = unsafe { &mut *(this as *mut EdgeDropTarget) };
        obj.active_file_drag = false;
        let files = unsafe { data_object_extract_files(data_obj) };
        if !pdw_effect.is_null() {
            unsafe {
                *pdw_effect = if files.is_empty() {
                    DROPEFFECT_NONE
                } else {
                    DROPEFFECT_COPY
                };
            }
        }
        if !files.is_empty()
            && let Some(eng) = DROP_ENGINE.get()
        {
            eng.send(EngineAction::QueueFiles(files));
        }
        S_OK
    }

    fn edge_strip_rect(edge: DropEdge) -> (i32, i32, i32, i32) {
        let (l, t, r, b) = primary_work_area();
        let w = (r - l).max(1);
        let h = (b - t).max(1);
        match edge {
            DropEdge::Top => {
                let sw = EDGE_STRIP_HORIZONTAL_LEN.min(w);
                (l + (w - sw) / 2, t, sw, EDGE_STRIP_THICKNESS)
            }
            DropEdge::Bottom => {
                let sw = EDGE_STRIP_HORIZONTAL_LEN.min(w);
                (
                    l + (w - sw) / 2,
                    b - EDGE_STRIP_THICKNESS,
                    sw,
                    EDGE_STRIP_THICKNESS,
                )
            }
            DropEdge::Left => {
                let sh = EDGE_STRIP_VERTICAL_LEN.min(h);
                (l, t + (h - sh) / 2, EDGE_STRIP_THICKNESS, sh)
            }
            DropEdge::Right => {
                let sh = EDGE_STRIP_VERTICAL_LEN.min(h);
                (
                    r - EDGE_STRIP_THICKNESS,
                    t + (h - sh) / 2,
                    EDGE_STRIP_THICKNESS,
                    sh,
                )
            }
            DropEdge::Off => (0, 0, 1, 1),
        }
    }

    unsafe extern "system" fn edge_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_TIMER && wparam == EDGE_TIMER_ID {
            let edge = decode_edge(DESIRED_EDGE.load(Ordering::Relaxed));
            if edge == DropEdge::Off {
                unsafe { ShowWindow(hwnd, SW_HIDE) };
            } else {
                let (x, y, w, h) = edge_strip_rect(edge);
                unsafe {
                    SetWindowPos(
                        hwnd,
                        HWND_TOPMOST,
                        x,
                        y,
                        w,
                        h,
                        SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                    ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                }
            }
            return 0;
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn spawn_edge_sensor() {
        let _ = std::thread::Builder::new()
            .name("drop-win-edge".into())
            .spawn(|| unsafe {
                let _ = OleInitialize(null());
                let hinstance = GetModuleHandleW(null());
                let class_w = to_wide_null(EDGE_WINDOW_CLASS_NAME);
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(edge_wnd_proc),
                    hInstance: hinstance,
                    lpszClassName: class_w.as_ptr(),
                    ..std::mem::zeroed()
                };
                RegisterClassW(&raw const wc);
                let hwnd = CreateWindowExW(
                    WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
                    class_w.as_ptr(),
                    class_w.as_ptr(),
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    null_mut(),
                    null_mut(),
                    hinstance,
                    null(),
                );
                if hwnd.is_null() {
                    OleUninitialize();
                    return;
                }
                // Alpha = 1/255: visually invisible while still hit-testable for OLE D&D.
                SetLayeredWindowAttributes(hwnd, 0, 1, LWA_ALPHA);
                let target = Box::into_raw(Box::new(EdgeDropTarget {
                    vtbl: &raw const EDGE_DROP_TARGET_VTBL,
                    ref_count: AtomicU32::new(1),
                    active_file_drag: false,
                }));
                let _ = RegisterDragDrop(hwnd, target as *mut c_void);
                SetTimer(hwnd, EDGE_TIMER_ID, 200, None);

                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&raw mut msg, null_mut(), 0, 0) > 0 {
                    TranslateMessage(&raw const msg);
                    DispatchMessageW(&raw const msg);
                }
                let _ = RevokeDragDrop(hwnd);
                edge_dt_release(target as *mut c_void);
                OleUninitialize();
            });
    }

    fn sender_window_origin(anchor_edge: Option<DropEdge>) -> (i32, i32) {
        let (l, t, r, b) = primary_work_area();
        match anchor_edge {
            Some(DropEdge::Top) => (l + ((r - l) - SENDER_W) / 2, t),
            Some(DropEdge::Bottom) => (l + ((r - l) - SENDER_W) / 2, b - SENDER_H),
            Some(DropEdge::Left) => (l, t + ((b - t) - SENDER_H) / 2),
            Some(DropEdge::Right) => (r - SENDER_W, t + ((b - t) - SENDER_H) / 2),
            Some(DropEdge::Off) | None => (
                l + ((r - l) - SENDER_W) / 2,
                t + ((b - t) - SENDER_H) / 2,
            ),
        }
    }

    fn configure_sender_window(
        window: &slint::Window,
        anchor_edge: Option<DropEdge>,
        subclassed: &mut bool,
    ) {
        let Some(hwnd) = hwnd_from_slint(window) else {
            return;
        };
        let (x, y) = sender_window_origin(anchor_edge);
        let no_activate = anchor_edge.is_some();
        unsafe {
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let mut next = (ex | (WS_EX_TOOLWINDOW as isize) | (WS_EX_TOPMOST as isize))
                & !(WS_EX_APPWINDOW as isize);
            if no_activate {
                next |= WS_EX_NOACTIVATE as isize;
            } else {
                next &= !(WS_EX_NOACTIVATE as isize);
            }
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);
            DragAcceptFiles(hwnd, 1);
            if !*subclassed {
                let prev = SetWindowLongPtrW(
                    hwnd,
                    GWLP_WNDPROC,
                    sender_subclass_proc as *const () as usize as isize,
                );
                ORIG_SENDER_WNDPROC.store(prev, Ordering::Release);
                *subclassed = true;
            }
            let mut flags = SWP_NOSIZE | SWP_FRAMECHANGED | SWP_SHOWWINDOW;
            if no_activate {
                flags |= SWP_NOACTIVATE;
            }
            let _ = SetWindowPos(hwnd, HWND_TOPMOST, x, y, 0, 0, flags);
        }
    }

    fn configure_toast_window(window: &slint::Window) {
        let Some(hwnd) = hwnd_from_slint(window) else {
            return;
        };
        let (_l, _t, r, b) = primary_work_area();
        let x = r - TOAST_W - 18;
        let y = b - TOAST_H - 18;
        unsafe {
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let next = (ex
                | (WS_EX_TOOLWINDOW as isize)
                | (WS_EX_TOPMOST as isize)
                | (WS_EX_NOACTIVATE as isize))
                & !(WS_EX_APPWINDOW as isize);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
            );
        }
    }

    fn load_thumbnail_image(path: &Path) -> Option<slint::Image> {
        let bytes = fs::read(path).ok()?;
        let img = image::load_from_memory(&bytes).ok()?;
        let thumb = img.thumbnail(96, 96).to_rgba8();
        let (w, h) = thumb.dimensions();
        let mut pb = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
        pb.make_mut_bytes().copy_from_slice(thumb.as_raw());
        Some(slint::Image::from_rgba8(pb))
    }

    struct UiSyncState {
        sender_visible: bool,
        toast_visible: bool,
        sender_subclassed: bool,
        last_thumb_id: Option<u64>,
        last_anchor_edge: Option<DropEdge>,
        edge_opened_at: Option<Instant>,
    }

    fn sync_ui(
        sender_ui: &DropSenderOverlay,
        toast_ui: &DropReceiveToast,
        snap: &DropUiSnapshot,
        eng: &EngineHandle,
        st: &mut UiSyncState,
    ) {
        let desired_sensor = if snap.enabled && !snap.sender_open {
            snap.edge_trigger
        } else {
            DropEdge::Off
        };
        DESIRED_EDGE.store(encode_edge(desired_sensor), Ordering::Relaxed);

        let peer_items: Vec<DropPeerItem> = snap
            .online_peers
            .iter()
            .map(|p| DropPeerItem {
                name: SharedString::from(p.name.as_str()),
                fingerprint: SharedString::from(p.fingerprint.as_str()),
            })
            .collect();
        sender_ui.set_peers(ModelRc::new(VecModel::from(peer_items)));
        let hint = match snap.online_peers.as_slice() {
            [] => "No online peers running omniput-drop".to_string(),
            [only] if snap.auto_send_single_peer => format!("Auto-send to {}", only.name),
            [only] => format!("1 peer online ({})", only.name),
            many => format!("{} peers online", many.len()),
        };
        sender_ui.set_peer_hint(SharedString::from(hint));
        sender_ui.set_pending_count(snap.pending_files.len() as i32);
        let summary = match snap.pending_files.as_slice() {
            [] => String::new(),
            [one] => one
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("1 file")
                .to_string(),
            many => format!("{} files", many.len()),
        };
        sender_ui.set_pending_summary(SharedString::from(summary));
        sender_ui.set_is_sending(snap.is_sending);
        sender_ui.set_sending_label(SharedString::from(snap.sending_label.as_str()));
        sender_ui.set_sending_progress(snap.sending_progress);
        sender_ui.set_status_error(SharedString::from(snap.status_error.as_str()));

        if snap.sender_open && (!st.sender_visible || st.last_anchor_edge != snap.sender_anchor_edge)
        {
            let _ = sender_ui.show();
            configure_sender_window(
                sender_ui.window(),
                snap.sender_anchor_edge,
                &mut st.sender_subclassed,
            );
            st.sender_visible = true;
            st.last_anchor_edge = snap.sender_anchor_edge;
            st.edge_opened_at = snap.sender_anchor_edge.map(|_| Instant::now());
        } else if !snap.sender_open && st.sender_visible {
            let _ = sender_ui.hide();
            st.sender_visible = false;
            st.last_anchor_edge = None;
            st.edge_opened_at = None;
        }

        // Auto-collapse edge-opened sender overlay if the user drags away without dropping.
        if st.sender_visible
            && let Some(edge) = snap.sender_anchor_edge
            && snap.pending_files.is_empty()
            && !snap.is_sending
            && st
                .edge_opened_at
                .is_some_and(|t| t.elapsed() >= std::time::Duration::from_millis(300))
        {
            let (ox, oy) = sender_window_origin(Some(edge));
            let mut pt = POINT { x: 0, y: 0 };
            let got_pt = unsafe { GetCursorPos(&raw mut pt) != 0 };
            if got_pt {
                let pad = 28;
                let inside = pt.x >= ox - pad
                    && pt.x <= ox + SENDER_W + pad
                    && pt.y >= oy - pad
                    && pt.y <= oy + SENDER_H + pad;
                if !inside {
                    eng.send(EngineAction::CloseSenderIfIdle);
                }
            }
        }

        if let Some(card) = snap.received_cards.first() {
            toast_ui.set_peer_name(SharedString::from(card.peer_name.as_str()));
            toast_ui.set_file_name(SharedString::from(card.file_name.as_str()));
            toast_ui.set_size_label(SharedString::from(card.size_label.as_str()));
            toast_ui.set_is_image(card.is_image);
            toast_ui.set_extra_count((snap.received_cards.len().saturating_sub(1)) as i32);
            if st.last_thumb_id != Some(card.id) {
                st.last_thumb_id = Some(card.id);
                if card.is_image
                    && let Some(img) = load_thumbnail_image(&card.saved_path)
                {
                    toast_ui.set_thumbnail(img);
                    toast_ui.set_has_thumbnail(true);
                } else {
                    toast_ui.set_has_thumbnail(false);
                }
            }
            if !st.toast_visible {
                let _ = toast_ui.show();
                configure_toast_window(toast_ui.window());
                st.toast_visible = true;
            }
        } else if st.toast_visible {
            let _ = toast_ui.hide();
            st.toast_visible = false;
            st.last_thumb_id = None;
        }
    }

    pub fn run(ipc_override: Option<IpcEndpoint>, open_now: bool) {
        let sender_ui = DropSenderOverlay::new().expect("create DropSenderOverlay");
        let toast_ui = DropReceiveToast::new().expect("create DropReceiveToast");
        let resolved_theme = theme::resolve_system();
        theme::apply_to_window(&sender_ui, &resolved_theme);
        theme::apply_to_window(&toast_ui, &resolved_theme);

        let sender_weak = sender_ui.as_weak();
        let toast_weak = toast_ui.as_weak();
        let ui_flags = Rc::new(RefCell::new(UiSyncState {
            sender_visible: false,
            toast_visible: false,
            sender_subclassed: false,
            last_thumb_id: None,
            last_anchor_edge: None,
            edge_opened_at: None,
        }));
        let ui_flags_sync = Rc::clone(&ui_flags);

        let engine_cell: Rc<RefCell<Option<EngineHandle>>> = Rc::new(RefCell::new(None));
        let eng_for_notify = Rc::clone(&engine_cell);

        let sender_w_cb = sender_weak.clone();
        let toast_w_cb = toast_weak.clone();
        let engine = spawn_engine(ipc_override, move || {
            let sw = sender_w_cb.clone();
            let tw = toast_w_cb.clone();
            let _ = slint::invoke_from_event_loop(move || {
                let (Some(s_ui), Some(t_ui)) = (sw.upgrade(), tw.upgrade()) else {
                    return;
                };
                if let Some(eng) = DROP_ENGINE.get() {
                    let snap = eng.snapshot();
                    let _ = (&s_ui, &t_ui, snap);
                }
            });
        });
        let _ = DROP_ENGINE.set(engine.clone());
        *eng_for_notify.borrow_mut() = Some(engine.clone());

        DESIRED_EDGE.store(encode_edge(DropEdge::default()), Ordering::Relaxed);
        spawn_edge_sensor();

        // Periodic UI sync timer (50ms) so all engine updates apply cleanly on the UI thread.
        let sync_timer = slint::Timer::default();
        {
            let sw = sender_weak.clone();
            let tw = toast_weak.clone();
            let eng = engine.clone();
            sync_timer.start(
                slint::TimerMode::Repeated,
                std::time::Duration::from_millis(50),
                move || {
                    let (Some(s_ui), Some(t_ui)) = (sw.upgrade(), tw.upgrade()) else {
                        return;
                    };
                    let snap = eng.snapshot();
                    let mut st = ui_flags_sync.borrow_mut();
                    sync_ui(&s_ui, &t_ui, &snap, &eng, &mut st);
                },
            );
        }

        // Control listener for CLI and system tray commands.
        {
            let eng = engine.clone();
            spawn_control_listener(move |raw| {
                for line in raw.lines() {
                    if let Some(cmd) = parse_command(line) {
                        match cmd {
                            DropCommand::Open => eng.send(EngineAction::OpenSender),
                            DropCommand::Close => eng.send(EngineAction::CloseSender),
                            DropCommand::SendPath(p) => {
                                eng.send(EngineAction::QueueFiles(vec![PathBuf::from(p)]));
                            }
                            DropCommand::PickAndSend => {
                                let eng2 = eng.clone();
                                std::thread::spawn(move || {
                                    let files = picker::pick_files();
                                    if !files.is_empty() {
                                        eng2.send(EngineAction::QueueFiles(files));
                                    }
                                });
                            }
                            DropCommand::Quit => {
                                let _ = slint::invoke_from_event_loop(|| {
                                    let _ = slint::quit_event_loop();
                                });
                            }
                        }
                    }
                }
            });
        }

        {
            let eng = engine.clone();
            sender_ui.on_close_requested(move || eng.send(EngineAction::CloseSender));
        }
        {
            let eng = engine.clone();
            sender_ui.on_pick_files_requested(move || {
                let eng2 = eng.clone();
                std::thread::spawn(move || {
                    let files = picker::pick_files();
                    if !files.is_empty() {
                        eng2.send(EngineAction::QueueFiles(files));
                    }
                });
            });
        }
        {
            let eng = engine.clone();
            sender_ui.on_peer_selected(move |fp| {
                eng.send(EngineAction::SendPendingToPeer(fp.to_string()));
            });
        }
        {
            let eng = engine.clone();
            sender_ui.on_cancel_pending_requested(move || eng.send(EngineAction::ClearPending));
        }
        {
            let eng = engine.clone();
            toast_ui.on_open_requested(move || {
                if let Some(card) = eng.snapshot().received_cards.first() {
                    open_file(&card.saved_path);
                }
            });
        }
        {
            let eng = engine.clone();
            toast_ui.on_reveal_requested(move || {
                if let Some(card) = eng.snapshot().received_cards.first() {
                    reveal_in_folder(&card.saved_path);
                }
            });
        }
        {
            let eng = engine.clone();
            toast_ui.on_pin_ref_requested(move || {
                if let Some(card) = eng.snapshot().received_cards.first() {
                    pin_in_ref(&card.saved_path);
                }
            });
        }
        {
            let eng = engine.clone();
            toast_ui.on_dismiss_requested(move || {
                if let Some(card) = eng.snapshot().received_cards.first() {
                    eng.send(EngineAction::DismissCard(card.id));
                }
            });
        }

        if open_now {
            engine.send(EngineAction::OpenSender);
        }

        slint::run_event_loop_until_quit().expect("slint event loop failed");
        drop(sync_timer);
    }
}

#[cfg(not(target_os = "windows"))]
mod platform {
    use std::io;
    use omniput_ipc::IpcEndpoint;

    #[allow(dead_code)]
    pub fn send_control_command(_command: &str) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Win32 backend is only supported on Windows",
        ))
    }

    #[allow(dead_code)]
    pub fn run(_ipc_override: Option<IpcEndpoint>, _open_now: bool) {}
}

#[allow(unused_imports)]
pub use platform::{run, send_control_command};
