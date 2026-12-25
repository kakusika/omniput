//! Windows Win32 + Slint backend for `omniput-drop`.
//!
//! Hosts a hidden `WM_COPYDATA` control window (`OmniputDropControlWindow`).
//! Files come in through OLE drop targets on the overlays and on strips at the
//! screen edges, and leave the card through a shell drag.

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod platform {
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::io;
    use std::path::PathBuf;
    use std::ptr::{null, null_mut};
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use omniput_ipc::IpcEndpoint;
    use omniput_module_sdk::control::{
        DEFAULT_CONTROL_TIMEOUT_MS, send_copydata_command, spawn_copydata_listener,
    };
    use omniput_surface::picker;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use slint::platform::{PointerEventButton, WindowEvent};
    use slint::{ComponentHandle, LogicalPosition, ModelRc, SharedString, VecModel};
    use windows_sys::Win32::Foundation::{
        DRAGDROP_S_DROP, E_NOINTERFACE, HMODULE, HWND, POINT, POINTL, RECT, S_OK,
    };
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
    };
    use windows_sys::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, STGMEDIUM, TYMED_HGLOBAL};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Ole::{
        CF_HDROP, DROPEFFECT_COPY, DROPEFFECT_NONE, OleInitialize, OleUninitialize,
        RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON,
    };
    use windows_sys::Win32::UI::Shell::{
        DragQueryFileW, HDROP, ILCreateFromPathW, ILFree, SHCreateDataObject, SHDoDragDrop,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWL_EXSTYLE,
        GetCursorPos, GetMessageW, GetWindowLongPtrW, HWND_TOPMOST, LWA_ALPHA, MSG, RegisterClassW,
        SW_HIDE, SW_SHOWNOACTIVATE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOSIZE, SWP_SHOWWINDOW,
        SetLayeredWindowAttributes, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow,
        TranslateMessage, WM_TIMER, WNDCLASSW, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    };
    use windows_sys::core::{GUID, HRESULT};

    use crate::card::{Card, Placement, meant, meant_ids};
    use crate::control::{DropCommand, parse_command};
    use crate::engine::{
        DropEdge, DropUiSnapshot, EdgeSpot, EngineAction, EngineHandle, spawn_engine,
    };
    use crate::zone::{self, Zone};
    use crate::{DropEdgeZone, DropInboxCard, DropPeerItem, DropSenderOverlay, theme};

    pub const CONTROL_WINDOW_CLASS_NAME: &str = "OmniputDropControlWindow";
    const EDGE_WINDOW_CLASS_NAME: &str = "OmniputDropEdgeSensorWindow";
    const COPYDATA_DROP_CMD: usize = 0x4F50_4452; // "OPDR"
    const PICK_TITLE: &str = "Send Files via omniput-drop";
    const SENDER_W: i32 = 360;
    const SENDER_H: i32 = 264;
    /// Border strips exist only while something is dragged, so they may be
    /// thicker than on Linux without getting in the way of clicks.
    const EDGE_STRIP_THICKNESS: i32 = 6;
    /// Movement, in pixels, that turns a held button into a drag.
    const DRAG_DISTANCE: i32 = 24;
    const DRAG_CHECK_INTERVAL_MS: u32 = 50;

    static DROP_ENGINE: OnceLock<EngineHandle> = OnceLock::new();
    /// Whether files are being dragged over one of the overlays.
    static FILES_ABOVE: AtomicBool = AtomicBool::new(false);
    /// Whether files of the card are being dragged out. They are not for this
    /// module's own drop targets.
    static OWN_DRAG: AtomicBool = AtomicBool::new(false);
    /// Set when files were dropped at an edge, until the UI thread has seen it.
    static FILES_DROPPED: AtomicBool = AtomicBool::new(false);
    /// Edges that currently take files. Empty while the overlay is open.
    static SENSOR_EDGES: Mutex<Vec<DropEdge>> = Mutex::new(Vec::new());

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn send_control_command(command: &str) -> io::Result<()> {
        send_copydata_command(
            CONTROL_WINDOW_CLASS_NAME,
            COPYDATA_DROP_CMD,
            command,
            DEFAULT_CONTROL_TIMEOUT_MS,
        )
    }

    fn spawn_control_listener<F>(on_cmd: F)
    where
        F: Fn(String) + Send + Sync + 'static,
    {
        spawn_copydata_listener(
            "drop-win-control",
            CONTROL_WINDOW_CLASS_NAME,
            COPYDATA_DROP_CMD,
            on_cmd,
        );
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
    const IID_IDATAOBJECT: GUID = GUID {
        data1: 0x0000_010E,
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
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        get_data:
            unsafe extern "system" fn(*mut c_void, *const FORMATETC, *mut STGMEDIUM) -> HRESULT,
        get_data_here:
            unsafe extern "system" fn(*mut c_void, *const FORMATETC, *mut STGMEDIUM) -> HRESULT,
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
                    files.push(PathBuf::from(String::from_utf16_lossy(
                        &buf[..len as usize],
                    )));
                }
            }
        }
        unsafe { ReleaseStgMedium(&raw mut medium) };
        files
    }

    #[repr(C)]
    struct IDropTargetVtbl {
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        drag_enter:
            unsafe extern "system" fn(*mut c_void, *mut c_void, u32, POINTL, *mut u32) -> HRESULT,
        drag_over: unsafe extern "system" fn(*mut c_void, u32, POINTL, *mut u32) -> HRESULT,
        drag_leave: unsafe extern "system" fn(*mut c_void) -> HRESULT,
        drop: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, POINTL, *mut u32) -> HRESULT,
    }

    #[repr(C)]
    struct FileDropTarget {
        vtbl: *const IDropTargetVtbl,
        ref_count: AtomicU32,
        active_file_drag: bool,
        /// Border strip it belongs to; `None` for the overlay itself.
        edge: Option<DropEdge>,
    }

    static FILE_DROP_TARGET_VTBL: IDropTargetVtbl = IDropTargetVtbl {
        query_interface: file_dt_query_interface,
        add_ref: file_dt_add_ref,
        release: file_dt_release,
        drag_enter: file_dt_drag_enter,
        drag_over: file_dt_drag_over,
        drag_leave: file_dt_drag_leave,
        drop: file_dt_drop,
    };

    unsafe extern "system" fn file_dt_query_interface(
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
                    file_dt_add_ref(this);
                }
                return S_OK;
            }
        }
        unsafe { *ppv = null_mut() };
        E_NOINTERFACE
    }

    unsafe extern "system" fn file_dt_add_ref(this: *mut c_void) -> u32 {
        let obj = unsafe { &*(this as *const FileDropTarget) };
        obj.ref_count.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn file_dt_release(this: *mut c_void) -> u32 {
        let obj = unsafe { &*(this as *const FileDropTarget) };
        let prev = obj.ref_count.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            unsafe {
                drop(Box::from_raw(this as *mut FileDropTarget));
            }
            0
        } else {
            prev - 1
        }
    }

    unsafe extern "system" fn file_dt_drag_enter(
        this: *mut c_void,
        data_obj: *mut c_void,
        _grf_key_state: u32,
        pt: POINTL,
        pdw_effect: *mut u32,
    ) -> HRESULT {
        let obj = unsafe { &mut *(this as *mut FileDropTarget) };
        let has_files =
            !OWN_DRAG.load(Ordering::Relaxed) && unsafe { data_object_has_files(data_obj) };
        obj.active_file_drag = has_files;
        if obj.edge.is_none() {
            FILES_ABOVE.store(has_files, Ordering::Relaxed);
        }
        if !pdw_effect.is_null() {
            unsafe {
                *pdw_effect = if has_files {
                    DROPEFFECT_COPY
                } else {
                    DROPEFFECT_NONE
                };
            }
        }
        if has_files
            && let Some(edge) = &obj.edge
            && let Some(eng) = DROP_ENGINE.get()
        {
            let (x, y, ..) = strip_rect(edge);
            eng.send(EngineAction::OpenSenderAtEdge(EdgeSpot {
                at: edge.along(pt.x - x, pt.y - y),
                edge: edge.clone(),
            }));
        }
        S_OK
    }

    unsafe extern "system" fn file_dt_drag_over(
        this: *mut c_void,
        _grf_key_state: u32,
        _pt: POINTL,
        pdw_effect: *mut u32,
    ) -> HRESULT {
        let obj = unsafe { &*(this as *const FileDropTarget) };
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

    unsafe extern "system" fn file_dt_drag_leave(this: *mut c_void) -> HRESULT {
        let obj = unsafe { &mut *(this as *mut FileDropTarget) };
        obj.active_file_drag = false;
        FILES_ABOVE.store(false, Ordering::Relaxed);
        S_OK
    }

    unsafe extern "system" fn file_dt_drop(
        this: *mut c_void,
        data_obj: *mut c_void,
        _grf_key_state: u32,
        _pt: POINTL,
        pdw_effect: *mut u32,
    ) -> HRESULT {
        let obj = unsafe { &mut *(this as *mut FileDropTarget) };
        obj.active_file_drag = false;
        FILES_ABOVE.store(false, Ordering::Relaxed);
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
            let edge = match &obj.edge {
                Some(edge) => Some(edge.clone()),
                None => eng.snapshot().sender_spot.map(|spot| spot.edge),
            };
            eng.send(match edge {
                Some(edge) => {
                    FILES_DROPPED.store(true, Ordering::Relaxed);
                    EngineAction::SendFiles(files, edge.peer.fingerprint)
                }
                None => EngineAction::QueueFiles(files),
            });
        }
        S_OK
    }

    /// Makes `hwnd` accept dragged files. The thread that owns the window must
    /// have initialised OLE.
    unsafe fn register_file_target(hwnd: HWND, edge: Option<DropEdge>) {
        let target = Box::into_raw(Box::new(FileDropTarget {
            vtbl: &raw const FILE_DROP_TARGET_VTBL,
            ref_count: AtomicU32::new(1),
            active_file_drag: false,
            edge,
        }));
        unsafe {
            let result = RegisterDragDrop(hwnd, target as *mut c_void);
            // Windows holds its own reference for as long as it is registered.
            file_dt_release(target as *mut c_void);
            if result != S_OK {
                eprintln!("omniput-drop: a window cannot accept files (0x{result:08X})");
            }
        }
    }

    /// The strip along `edge` in desktop coordinates.
    fn strip_rect(edge: &DropEdge) -> (i32, i32, i32, i32) {
        let (x, y, w, h) = edge.strip(EDGE_STRIP_THICKNESS);
        (edge.display.x + x, edge.display.y + y, w, h)
    }

    /// Notices when a mouse button is held and moved.
    #[derive(Default)]
    struct DragWatch {
        pressed_at: Option<(i32, i32)>,
        dragging: bool,
    }

    impl DragWatch {
        fn is_dragging(&mut self) -> bool {
            // SAFETY: no preconditions. The top bit tells the current state.
            let held = [VK_LBUTTON, VK_RBUTTON]
                .iter()
                .any(|&b| unsafe { GetAsyncKeyState(i32::from(b)) } < 0);
            let mut pt = POINT { x: 0, y: 0 };
            // SAFETY: valid output pointer.
            if !held || unsafe { GetCursorPos(&raw mut pt) } == 0 {
                *self = Self::default();
                return false;
            }
            let (x, y) = *self.pressed_at.get_or_insert((pt.x, pt.y));
            self.dragging |= (pt.x - x).abs().max((pt.y - y).abs()) >= DRAG_DISTANCE;
            self.dragging
        }
    }

    /// Keeps a window on every edge that takes files, visible only during drags.
    #[derive(Default)]
    struct EdgeSensors {
        windows: Vec<(HWND, DropEdge)>,
        drag: DragWatch,
        visible: bool,
    }

    impl EdgeSensors {
        fn update(&mut self, class: &[u16], instance: HMODULE) {
            let edges = SENSOR_EDGES.lock().map(|e| e.clone()).unwrap_or_default();
            let show =
                self.drag.is_dragging() && !edges.is_empty() && !OWN_DRAG.load(Ordering::Relaxed);
            if !show {
                if self.visible {
                    for (hwnd, _) in &self.windows {
                        // SAFETY: the window belongs to this thread.
                        unsafe { ShowWindow(*hwnd, SW_HIDE) };
                    }
                    self.visible = false;
                }
                return;
            }
            if !self.windows.iter().map(|(_, e)| e).eq(edges.iter()) {
                self.clear();
                self.windows = edges
                    .into_iter()
                    // SAFETY: this thread has initialised OLE and pumps messages.
                    .filter_map(|edge| unsafe { create_strip(class, instance, edge) })
                    .collect();
                self.visible = false;
            }
            if !self.visible {
                for (hwnd, _) in &self.windows {
                    // SAFETY: the window belongs to this thread.
                    unsafe { ShowWindow(*hwnd, SW_SHOWNOACTIVATE) };
                }
                self.visible = true;
            }
        }

        fn clear(&mut self) {
            for (hwnd, _) in self.windows.drain(..) {
                // SAFETY: the window belongs to this thread and is destroyed once.
                unsafe {
                    RevokeDragDrop(hwnd);
                    DestroyWindow(hwnd);
                }
            }
        }
    }

    /// Creates the hidden strip window of `edge`.
    unsafe fn create_strip(
        class: &[u16],
        instance: HMODULE,
        edge: DropEdge,
    ) -> Option<(HWND, DropEdge)> {
        let (x, y, w, h) = strip_rect(&edge);
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
                class.as_ptr(),
                class.as_ptr(),
                WS_POPUP,
                x,
                y,
                w,
                h,
                null_mut(),
                null_mut(),
                instance,
                null(),
            );
            if hwnd.is_null() {
                return None;
            }
            // Alpha = 1/255: visually invisible while still hit-testable for OLE D&D.
            SetLayeredWindowAttributes(hwnd, 0, 1, LWA_ALPHA);
            register_file_target(hwnd, Some(edge.clone()));
            Some((hwnd, edge))
        }
    }

    fn spawn_edge_sensors() {
        let _ = std::thread::Builder::new()
            .name("drop-win-edge".into())
            .spawn(|| unsafe {
                let _ = OleInitialize(null());
                let instance = GetModuleHandleW(null());
                let class = to_wide_null(EDGE_WINDOW_CLASS_NAME);
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(DefWindowProcW),
                    hInstance: instance,
                    lpszClassName: class.as_ptr(),
                    ..std::mem::zeroed()
                };
                RegisterClassW(&raw const wc);
                let mut sensors = EdgeSensors::default();
                SetTimer(null_mut(), 0, DRAG_CHECK_INTERVAL_MS, None);

                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&raw mut msg, null_mut(), 0, 0) > 0 {
                    if msg.message == WM_TIMER && msg.hwnd.is_null() {
                        sensors.update(&class, instance);
                        continue;
                    }
                    TranslateMessage(&raw const msg);
                    DispatchMessageW(&raw const msg);
                }
                sensors.clear();
                OleUninitialize();
            });
    }

    /// Size of an overlay on screen, which depends on the display's scaling.
    fn overlay_size(window: &slint::Window, spot: Option<&EdgeSpot>) -> (i32, i32) {
        let (width, height) = spot.map_or((SENDER_W, SENDER_H), zone::window_size);
        (scaled(window, width), scaled(window, height))
    }

    fn scaled(window: &slint::Window, length: i32) -> i32 {
        (length as f32 * window.scale_factor()).round() as i32
    }

    fn overlay_window_origin(spot: Option<&EdgeSpot>, (width, height): (i32, i32)) -> (i32, i32) {
        if let Some(spot) = spot {
            let (x, y) = spot.overlay_origin(width, height);
            return (spot.edge.display.x + x, spot.edge.display.y + y);
        }
        let (l, t, r, b) = primary_work_area();
        (l + ((r - l) - width) / 2, t + ((b - t) - height) / 2)
    }

    /// Places the window that has just been shown and makes it take files.
    fn configure_overlay_window(window: &slint::Window, spot: Option<&EdgeSpot>) {
        let Some(hwnd) = hwnd_from_slint(window) else {
            return;
        };
        let (x, y) = overlay_window_origin(spot, overlay_size(window, spot));
        let no_activate = spot.is_some();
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
            // winit registers a drop target of its own on every window and
            // Slint ignores what it reports, so the files would vanish.
            RevokeDragDrop(hwnd);
            register_file_target(hwnd, None);
            let mut flags = SWP_NOSIZE | SWP_FRAMECHANGED | SWP_SHOWWINDOW;
            if no_activate {
                flags |= SWP_NOACTIVATE;
            }
            let _ = SetWindowPos(hwnd, HWND_TOPMOST, x, y, 0, 0, flags);
        }
    }

    /// Places the card's window that has just been shown or has changed.
    fn configure_card_window(window: &slint::Window, at: &Placement) {
        let Some(hwnd) = hwnd_from_slint(window) else {
            return;
        };
        let size = (scaled(window, at.size.0), scaled(window, at.size.1));
        let (x, y) = overlay_window_origin(Some(&at.spot), size);
        unsafe {
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let next = (ex
                | (WS_EX_TOOLWINDOW as isize)
                | (WS_EX_TOPMOST as isize)
                | (WS_EX_NOACTIVATE as isize))
                & !(WS_EX_APPWINDOW as isize);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);
            // It only gives files away.
            RevokeDragDrop(hwnd);
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
            );
        }
    }

    /// Lets the user drag `paths` out of `window` and returns whether they were
    /// dropped somewhere. Runs until the mouse button is released.
    fn drag_out(window: &slint::Window, paths: &[PathBuf]) -> bool {
        let Some(hwnd) = hwnd_from_slint(window) else {
            return false;
        };
        OWN_DRAG.store(true, Ordering::Relaxed);
        // SAFETY: the item lists come from NUL-terminated paths, are passed with
        // their count and freed once; the data object is released once.
        let dropped = unsafe {
            let items: Vec<_> = paths
                .iter()
                .map(|path| ILCreateFromPathW(to_wide_null(&path.to_string_lossy()).as_ptr()))
                .collect();
            let mut data: *mut c_void = null_mut();
            let created = !items.is_empty()
                && items.iter().all(|item| !item.is_null())
                && SHCreateDataObject(
                    null(),
                    items.len() as u32,
                    items.as_ptr().cast(),
                    null_mut(),
                    &IID_IDATAOBJECT,
                    &raw mut data,
                ) == S_OK
                && !data.is_null();
            for item in items {
                ILFree(item);
            }
            if created {
                // Never a move: the files are not the target's to delete.
                let mut effect = DROPEFFECT_NONE;
                let result = SHDoDragDrop(hwnd, data, null_mut(), DROPEFFECT_COPY, &raw mut effect);
                let vtbl = *(data as *const *const IDataObjectVtbl);
                ((*vtbl).release)(data);
                result == DRAGDROP_S_DROP && effect != DROPEFFECT_NONE
            } else {
                eprintln!("omniput-drop: the files cannot be dragged");
                false
            }
        };
        OWN_DRAG.store(false, Ordering::Relaxed);
        // Windows had the mouse until now; the card has not seen the release.
        window.dispatch_event(WindowEvent::PointerReleased {
            position: LogicalPosition::new(-1.0, -1.0),
            button: PointerEventButton::Left,
        });
        window.dispatch_event(WindowEvent::PointerExited);
        dropped
    }

    struct UiSyncState {
        sender_visible: bool,
        zone: Zone,
        /// Where the zone's window was put.
        zone_shown_at: Option<EdgeSpot>,
        zone_opened_at: Instant,
        card: Card,
        /// Where the card's window was put.
        card_shown_at: Option<Placement>,
    }

    fn sync_ui(
        sender_ui: &DropSenderOverlay,
        zone_ui: &DropEdgeZone,
        card_ui: &DropInboxCard,
        snap: &DropUiSnapshot,
        eng: &EngineHandle,
        st: &mut UiSyncState,
    ) {
        if let Ok(mut edges) = SENSOR_EDGES.lock() {
            *edges = if snap.sender_open {
                Vec::new()
            } else {
                snap.edges.clone()
            };
        }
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

        let files_above = FILES_ABOVE.load(Ordering::Relaxed);
        let centered = snap.sender_open && snap.sender_spot.is_none();
        sender_ui.set_dnd_hover(files_above && centered);
        if centered && !st.sender_visible {
            let _ = sender_ui.show();
            configure_overlay_window(sender_ui.window(), None);
        } else if !centered && st.sender_visible {
            let _ = sender_ui.hide();
        }
        st.sender_visible = centered;

        sync_zone(zone_ui, snap, eng, files_above, st);

        sync_card(card_ui, snap, st);
    }

    fn sync_card(ui: &DropInboxCard, snap: &DropUiSnapshot, st: &mut UiSyncState) {
        let spot = |at: Option<&Placement>| at.map(|p| p.spot.clone());
        let here = spot(st.card_shown_at.as_ref());
        if here.is_some() && here == spot(st.card.placement()) {
            st.card.window_ready();
        }
        st.card.show(ui, snap, Instant::now());
        if st.card_shown_at.as_ref() != st.card.placement() {
            st.card_shown_at = st.card.placement().cloned();
            if let Some(at) = &st.card_shown_at {
                let _ = ui.show();
                configure_card_window(ui.window(), at);
            } else {
                let _ = ui.hide();
            }
        }
    }

    fn sync_zone(
        ui: &DropEdgeZone,
        snap: &DropUiSnapshot,
        eng: &EngineHandle,
        files_above: bool,
        st: &mut UiSyncState,
    ) {
        let now = Instant::now();
        if FILES_DROPPED.swap(false, Ordering::Relaxed) {
            st.zone.files_dropped(now);
        }
        if st.zone_shown_at.is_some() && st.zone_shown_at.as_ref() == st.zone.spot() {
            st.zone.window_ready();
        }
        if st.zone.update(snap, files_above, now) {
            eng.send(EngineAction::CloseSender);
        }
        st.zone.show(ui, snap);
        if st.zone_shown_at.as_ref() != st.zone.spot() {
            st.zone_shown_at = st.zone.spot().cloned();
            if let Some(spot) = &st.zone_shown_at {
                let _ = ui.show();
                configure_overlay_window(ui.window(), Some(spot));
                st.zone_opened_at = now;
            } else {
                let _ = ui.hide();
            }
        }

        // Close it when the pointer has gone elsewhere without dropping anything.
        if let Some(spot) = &snap.sender_spot
            && !snap.is_sending
            && st.zone_shown_at.is_some()
            && st.zone_opened_at.elapsed() >= Duration::from_millis(300)
        {
            let (width, height) = overlay_size(ui.window(), Some(spot));
            let (left, top) = overlay_window_origin(Some(spot), (width, height));
            let mut pt = POINT { x: 0, y: 0 };
            // SAFETY: valid output pointer.
            if unsafe { GetCursorPos(&raw mut pt) } != 0 {
                const PAD: i32 = 28;
                let inside = (left - PAD..=left + width + PAD).contains(&pt.x)
                    && (top - PAD..=top + height + PAD).contains(&pt.y);
                if !inside {
                    eng.send(EngineAction::CloseSenderIfIdle);
                }
            }
        }
    }

    pub fn run(ipc_override: Option<IpcEndpoint>, open_now: bool) {
        let sender_ui = DropSenderOverlay::new().expect("create DropSenderOverlay");
        let zone_ui = DropEdgeZone::new().expect("create DropEdgeZone");
        let card_ui = DropInboxCard::new().expect("create DropInboxCard");
        let resolved_theme = theme::resolve_system();
        theme::apply_to_window(&sender_ui, &resolved_theme);
        theme::apply_to_window(&zone_ui, &resolved_theme);
        theme::apply_to_window(&card_ui, &resolved_theme);
        let motion = theme::motion(&resolved_theme);

        let sender_weak = sender_ui.as_weak();
        let zone_weak = zone_ui.as_weak();
        let card_weak = card_ui.as_weak();
        let ui_flags = Rc::new(RefCell::new(UiSyncState {
            sender_visible: false,
            zone: Zone::new(motion),
            zone_shown_at: None,
            zone_opened_at: Instant::now(),
            card: Card::new(motion.exit),
            card_shown_at: None,
        }));
        let ui_flags_sync = Rc::clone(&ui_flags);

        // The timer below picks up what changed.
        let engine = spawn_engine(ipc_override, || {});
        let _ = DROP_ENGINE.set(engine.clone());

        spawn_edge_sensors();

        // Applies engine updates on the UI thread. Often enough that a drag sees
        // the zone come out at once.
        let sync_timer = slint::Timer::default();
        {
            let sw = sender_weak.clone();
            let zw = zone_weak.clone();
            let cw = card_weak.clone();
            let eng = engine.clone();
            sync_timer.start(
                slint::TimerMode::Repeated,
                Duration::from_millis(30),
                move || {
                    let (Some(s_ui), Some(z_ui), Some(c_ui)) =
                        (sw.upgrade(), zw.upgrade(), cw.upgrade())
                    else {
                        return;
                    };
                    let snap = eng.snapshot();
                    let mut st = ui_flags_sync.borrow_mut();
                    sync_ui(&s_ui, &z_ui, &c_ui, &snap, &eng, &mut st);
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
                                    let files = picker::pick_files(PICK_TITLE);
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
                    let files = picker::pick_files(PICK_TITLE);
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
            let cw = card_weak.clone();
            card_ui.on_drag_requested(move |id| {
                let files = eng.snapshot().inbox;
                let files = meant(&files, &id).into_iter();
                let (ids, paths): (Vec<_>, Vec<_>) =
                    files.map(|f| (f.id.clone(), f.path.clone())).unzip();
                let eng = eng.clone();
                let cw = cw.clone();
                // Not from inside the card's own event: the drag has an event
                // loop of its own.
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = cw.upgrade()
                        && drag_out(ui.window(), &paths)
                    {
                        eng.send(EngineAction::TakeFiles(ids));
                    }
                });
            });
        }
        {
            let eng = engine.clone();
            card_ui.on_save_requested(move |id| {
                let ids = meant_ids(&eng.snapshot().inbox, &id);
                eng.send(EngineAction::SaveFiles(ids));
            });
        }
        {
            let eng = engine.clone();
            card_ui.on_discard_requested(move |id| {
                let ids = meant_ids(&eng.snapshot().inbox, &id);
                eng.send(EngineAction::DiscardFiles(ids));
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
    use omniput_ipc::IpcEndpoint;
    use std::io;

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
