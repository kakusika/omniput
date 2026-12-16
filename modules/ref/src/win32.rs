//! Windows Win32 layered non-activating pin window backend for `omniput-ref`.
//!
//! Hosts a hidden control window (`OmniputRefControlWindow`) receiving
//! `WM_COPYDATA` commands and creates one `WS_EX_LAYERED | WS_EX_NOACTIVATE |
//! WS_EX_TOPMOST | WS_EX_TOOLWINDOW` popup window per pinned reference image,
//! rendered with `UpdateLayeredWindow` and accepting drag-and-drop via `WM_DROPFILES`.

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod platform {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
        CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC,
        GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint, ReleaseDC,
        SelectObject,
    };
    use windows_sys::Win32::System::DataExchange::{
        COPYDATASTRUCT, CloseClipboard, GetClipboardData, OpenClipboard, RegisterClipboardFormatW,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows_sys::Win32::System::Ole::CF_DIB;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
    };
    use windows_sys::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW,
        GetCursorPos, GetMessageW, HWND_TOPMOST, IDC_ARROW, IDC_HAND, IDC_SIZEALL, IDC_SIZENESW,
        IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, LoadCursorW, MA_NOACTIVATE, MSG, PostQuitMessage,
        RegisterClassW, SMTO_ABORTIFHUNG, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOSIZE, SendMessageTimeoutW, SetCursor, SetWindowPos, ShowWindow, TranslateMessage,
        ULW_ALPHA, UpdateLayeredWindow, WM_COPYDATA, WM_DESTROY, WM_DROPFILES, WM_LBUTTONDOWN,
        WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_SETCURSOR, WNDCLASSW,
        WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    };

    const WM_MOUSELEAVE: u32 = 0x02A3;

    use crate::control::{RefCommand, parse_command};
    use crate::image_store::{
        ImageStore, MAX_FOLDER_IMPORT, collect_image_paths, decode_image_bytes, decode_image_file,
        save_cached_png,
    };
    use crate::picker;
    use crate::render::{
        ChromeButton, HANDLE_PAD, HitZone, ResizeEdge, hit_test_pin, padded_surface_size,
        render_pin_bgra,
    };
    use crate::state::{
        DEFAULT_INITIAL_MAX_SIDE, OPACITY_STEP, PinnedImageEntry, RefState, clamp_opacity,
        cleanup_cached_entry, generate_pin_id, load_ref_state, save_ref_state,
    };

    pub const CONTROL_WINDOW_CLASS_NAME: &str = "OmniputRefControlWindow";
    const PIN_WINDOW_CLASS_NAME: &str = "OmniputRefPinWindow";
    const COPYDATA_REF_CMD: usize = 0x4F50_5246; // "OPRF"
    const MAX_CMD_BYTES: usize = 4096;
    const SEND_TIMEOUT_MS: u32 = 500;

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn send_control_command(command: &str) -> io::Result<()> {
        let class_w = to_wide_null(CONTROL_WINDOW_CLASS_NAME);
        // SAFETY: `class_w` is NUL-terminated UTF-16.
        let hwnd = unsafe { FindWindowW(class_w.as_ptr(), null()) };
        if hwnd.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no running omniput-ref instance found",
            ));
        }
        let bytes = command.as_bytes();
        let cds = COPYDATASTRUCT {
            dwData: COPYDATA_REF_CMD,
            cbData: bytes.len() as u32,
            lpData: bytes.as_ptr() as *mut c_void,
        };
        let mut result: usize = 0;
        // SAFETY: `cds` and `bytes` remain alive across `SendMessageTimeoutW`.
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

    #[derive(Debug, Clone)]
    enum DragMode {
        Move {
            pin_id: String,
            start_pin_x: i32,
            start_pin_y: i32,
            start_cursor_x: i32,
            start_cursor_y: i32,
        },
        Resize {
            pin_id: String,
            edge: ResizeEdge,
            start_x: i32,
            start_y: i32,
            start_w: u32,
            start_h: u32,
            start_cursor_x: i32,
            start_cursor_y: i32,
        },
    }

    struct Win32App {
        hinstance: *mut c_void,
        pin_class_w: Vec<u16>,
        ctrl_hwnd: HWND,
        ref_state: RefState,
        images: ImageStore,
        hwnds: HashMap<String, HWND>,
        hwnd_to_id: HashMap<isize, String>,
        hovered_pin: Option<String>,
        drag: Option<DragMode>,
    }

    thread_local! {
        static APP: RefCell<Option<Win32App>> = const { RefCell::new(None) };
    }

    impl Win32App {
        fn work_area() -> (i32, i32, u32, u32) {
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
                    let rc = info.rcWork;
                    return (
                        rc.left,
                        rc.top,
                        (rc.right - rc.left).max(320) as u32,
                        (rc.bottom - rc.top).max(240) as u32,
                    );
                }
            }
            (0, 0, 1920, 1080)
        }

        fn restore_saved_session(&mut self) {
            let mut loaded = load_ref_state();
            let mut retained = Vec::with_capacity(loaded.pins.len());
            for pin in loaded.pins.drain(..) {
                if let Ok(img) = decode_image_file(Path::new(&pin.image_path)) {
                    self.images.insert(pin.id.clone(), img);
                    retained.push(pin);
                }
            }
            self.ref_state = RefState {
                all_hidden: loaded.all_hidden,
                pins: retained,
            };
            self.sync_windows();
        }

        fn create_pin_window(&mut self, entry: &PinnedImageEntry) -> Option<HWND> {
            let (surf_w, surf_h) = padded_surface_size(entry.width, entry.height);
            unsafe {
                let hwnd = CreateWindowExW(
                    WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    self.pin_class_w.as_ptr(),
                    self.pin_class_w.as_ptr(),
                    WS_POPUP,
                    entry.x - HANDLE_PAD,
                    entry.y - HANDLE_PAD,
                    surf_w as i32,
                    surf_h as i32,
                    null_mut(),
                    null_mut(),
                    self.hinstance,
                    null(),
                );
                if hwnd.is_null() {
                    return None;
                }
                DragAcceptFiles(hwnd, 1);
                self.hwnds.insert(entry.id.clone(), hwnd);
                self.hwnd_to_id.insert(hwnd as isize, entry.id.clone());
                Some(hwnd)
            }
        }

        fn destroy_pin_window(&mut self, id: &str) {
            if let Some(hwnd) = self.hwnds.remove(id) {
                self.hwnd_to_id.remove(&(hwnd as isize));
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
        }

        fn sync_windows(&mut self) {
            let active_ids: Vec<String> = self.ref_state.pins.iter().map(|p| p.id.clone()).collect();
            let stale: Vec<String> = self
                .hwnds
                .keys()
                .filter(|id| !active_ids.contains(id))
                .cloned()
                .collect();
            for id in stale {
                self.destroy_pin_window(&id);
            }

            let pins_snapshot = self.ref_state.pins.clone();
            for pin in &pins_snapshot {
                let hwnd = match self.hwnds.get(&pin.id).copied() {
                    Some(h) => h,
                    None => match self.create_pin_window(pin) {
                        Some(h) => h,
                        None => continue,
                    },
                };
                if self.ref_state.all_hidden {
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                } else {
                    self.redraw_pin(&pin.id);
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    }
                }
            }
        }

        fn redraw_pin(&self, id: &str) {
            let Some(&hwnd) = self.hwnds.get(id) else {
                return;
            };
            let Some(pin) = self.ref_state.pins.iter().find(|p| p.id == id) else {
                return;
            };
            let Some(img) = self.images.get(id) else {
                return;
            };
            let hovered = self.hovered_pin.as_deref() == Some(id);
            let interacting = match &self.drag {
                Some(DragMode::Move { pin_id, .. } | DragMode::Resize { pin_id, .. }) => {
                    pin_id == id
                }
                None => false,
            };
            let (surf_w, surf_h) = padded_surface_size(pin.width, pin.height);
            let bgra = render_pin_bgra(
                img,
                pin.width,
                pin.height,
                pin.opacity,
                hovered,
                pin.locked,
                interacting,
            );
            unsafe {
                present_layered_bgra(
                    hwnd,
                    pin.x - HANDLE_PAD,
                    pin.y - HANDLE_PAD,
                    surf_w,
                    surf_h,
                    &bgra,
                );
            }
        }

        fn pin_image_file(&mut self, path: &Path) {
            let paths = collect_image_paths(path, MAX_FOLDER_IMPORT);
            if paths.is_empty() {
                return;
            }
            let work = Self::work_area();
            let mut added = false;
            for file_path in paths {
                let Ok(img) = decode_image_file(&file_path) else {
                    continue;
                };
                let (nat_w, nat_h) = (img.width(), img.height());
                let (w, h) =
                    PinnedImageEntry::initial_size(nat_w, nat_h, DEFAULT_INITIAL_MAX_SIDE);
                let (x, y) = self.ref_state.next_cascade_position(w, h, work);
                let id = generate_pin_id();
                self.images.insert(id.clone(), img);
                self.ref_state.pins.push(PinnedImageEntry {
                    id,
                    image_path: file_path.to_string_lossy().into_owned(),
                    is_cached: false,
                    x,
                    y,
                    width: w,
                    height: h,
                    natural_width: nat_w,
                    natural_height: nat_h,
                    opacity: 1.0,
                    locked: false,
                    flip_h: false,
                    grayscale: false,
                });
                self.ref_state.all_hidden = false;
                added = true;
            }
            if added {
                save_ref_state(&self.ref_state);
                self.sync_windows();
            }
        }

        fn pin_decoded_image_cached(&mut self, img: image::RgbaImage) {
            let id = generate_pin_id();
            let Ok(cache_path) = save_cached_png(&id, &img) else {
                return;
            };
            let (nat_w, nat_h) = (img.width(), img.height());
            let (w, h) = PinnedImageEntry::initial_size(nat_w, nat_h, DEFAULT_INITIAL_MAX_SIDE);
            let (x, y) = self.ref_state.next_cascade_position(w, h, Self::work_area());
            self.images.insert(id.clone(), img);
            self.ref_state.pins.push(PinnedImageEntry {
                id,
                image_path: cache_path.to_string_lossy().into_owned(),
                is_cached: true,
                x,
                y,
                width: w,
                height: h,
                natural_width: nat_w,
                natural_height: nat_h,
                opacity: 1.0,
                locked: false,
                flip_h: false,
                grayscale: false,
            });
            self.ref_state.all_hidden = false;
            save_ref_state(&self.ref_state);
            self.sync_windows();
        }

        fn pin_from_clipboard(&mut self) {
            if let Some(img) = read_clipboard_image() {
                self.pin_decoded_image_cached(img);
            }
        }

        fn apply_command(&mut self, cmd: RefCommand) {
            match cmd {
                RefCommand::PinClipboard => self.pin_from_clipboard(),
                RefCommand::PinPath(p) => self.pin_image_file(Path::new(&p)),
                RefCommand::PickFiles => {
                    std::thread::spawn(|| {
                        for p in picker::pick_image_files() {
                            let _ = send_control_command(&format!("pin-path {}", p.display()));
                        }
                    });
                }
                RefCommand::PickFolder => {
                    std::thread::spawn(|| {
                        if let Some(dir) = picker::pick_image_folder() {
                            let _ = send_control_command(&format!("pin-path {}", dir.display()));
                        }
                    });
                }
                RefCommand::ToggleAll => {
                    self.ref_state.all_hidden = !self.ref_state.all_hidden;
                    save_ref_state(&self.ref_state);
                    self.sync_windows();
                }
                RefCommand::ShowAll => {
                    if self.ref_state.all_hidden {
                        self.ref_state.all_hidden = false;
                        save_ref_state(&self.ref_state);
                        self.sync_windows();
                    }
                }
                RefCommand::HideAll => {
                    if !self.ref_state.all_hidden {
                        self.ref_state.all_hidden = true;
                        save_ref_state(&self.ref_state);
                        self.sync_windows();
                    }
                }
                RefCommand::Clear => {
                    for entry in self.ref_state.pins.drain(..) {
                        cleanup_cached_entry(&entry);
                    }
                    self.images.clear();
                    self.ref_state.all_hidden = false;
                    self.hovered_pin = None;
                    self.drag = None;
                    save_ref_state(&self.ref_state);
                    self.sync_windows();
                }
                RefCommand::ToggleLock(id) => {
                    if let Some(pin) = self.ref_state.pins.iter_mut().find(|p| p.id == id) {
                        pin.locked = !pin.locked;
                        save_ref_state(&self.ref_state);
                    }
                    self.redraw_pin(&id);
                }
                RefCommand::SetOpacity { id, opacity } => {
                    if let Some(pin) = self.ref_state.pins.iter_mut().find(|p| p.id == id) {
                        pin.opacity = clamp_opacity(opacity);
                        save_ref_state(&self.ref_state);
                    }
                    self.redraw_pin(&id);
                }
                RefCommand::Close(id) => {
                    if let Some(removed) = self.ref_state.remove_pin(&id) {
                        cleanup_cached_entry(&removed);
                        self.images.remove(&id);
                        if self.hovered_pin.as_deref() == Some(id.as_str()) {
                            self.hovered_pin = None;
                        }
                        save_ref_state(&self.ref_state);
                        self.destroy_pin_window(&id);
                    }
                }
                RefCommand::Quit => unsafe {
                    if !self.ctrl_hwnd.is_null() {
                        let _ = DestroyWindow(self.ctrl_hwnd);
                    }
                },
            }
        }
    }

    unsafe fn present_layered_bgra(
        hwnd: HWND,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        bgra: &[u8],
    ) {
        unsafe {
            let screen_dc = GetDC(null_mut());
            if screen_dc.is_null() {
                return;
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_null() {
                ReleaseDC(null_mut(), screen_dc);
                return;
            }
            let mut bmi: BITMAPINFO = std::mem::zeroed();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32), // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..std::mem::zeroed()
            };
            let mut bits: *mut c_void = null_mut();
            let dib = CreateDIBSection(mem_dc, &raw const bmi, DIB_RGB_COLORS, &raw mut bits, null_mut(), 0);
            if !dib.is_null() && !bits.is_null() {
                let dst = std::slice::from_raw_parts_mut(bits as *mut u8, bgra.len());
                dst.copy_from_slice(bgra);
                let old = SelectObject(mem_dc, dib as *mut c_void);
                let pt_dst = POINT { x, y };
                let pt_src = POINT { x: 0, y: 0 };
                let size = SIZE {
                    cx: width as i32,
                    cy: height as i32,
                };
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                let _ = UpdateLayeredWindow(
                    hwnd,
                    screen_dc,
                    &raw const pt_dst,
                    &raw const size,
                    mem_dc,
                    &raw const pt_src,
                    0,
                    &raw const blend,
                    ULW_ALPHA,
                );
                SelectObject(mem_dc, old);
                DeleteObject(dib as *mut c_void);
            }
            DeleteDC(mem_dc);
            ReleaseDC(null_mut(), screen_dc);
        }
    }

    fn read_clipboard_image() -> Option<image::RgbaImage> {
        unsafe {
            if OpenClipboard(null_mut()) == 0 {
                return None;
            }
            let png_name = to_wide_null("PNG");
            let png_fmt = RegisterClipboardFormatW(png_name.as_ptr());

            let result = (|| {
                if png_fmt != 0 {
                    let h = GetClipboardData(png_fmt);
                    if !h.is_null() {
                        let size = GlobalSize(h);
                        let ptr = GlobalLock(h);
                        if !ptr.is_null() && size > 0 {
                            let bytes = std::slice::from_raw_parts(ptr as *const u8, size).to_vec();
                            GlobalUnlock(h);
                            if let Ok(img) = decode_image_bytes(&bytes) {
                                return Some(img);
                            }
                        }
                    }
                }
                let h = GetClipboardData(CF_DIB as u32);
                if !h.is_null() {
                    let size = GlobalSize(h);
                    let ptr = GlobalLock(h);
                    if !ptr.is_null() && size >= 40 {
                        let dib = std::slice::from_raw_parts(ptr as *const u8, size);
                        let header_size =
                            u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]) as usize;
                        let bit_count = u16::from_le_bytes([dib[14], dib[15]]);
                        let clr_used =
                            u32::from_le_bytes([dib[32], dib[33], dib[34], dib[35]]) as usize;
                        let palette_bytes = if bit_count <= 8 {
                            (if clr_used == 0 {
                                1usize << bit_count
                            } else {
                                clr_used
                            }) * 4
                        } else {
                            0
                        };
                        let pixel_offset = (14 + header_size + palette_bytes) as u32;
                        let file_size = (14 + size) as u32;
                        let mut bmp = Vec::with_capacity(14 + size);
                        bmp.extend_from_slice(b"BM");
                        bmp.extend_from_slice(&file_size.to_le_bytes());
                        bmp.extend_from_slice(&0u32.to_le_bytes());
                        bmp.extend_from_slice(&pixel_offset.to_le_bytes());
                        bmp.extend_from_slice(dib);
                        GlobalUnlock(h);
                        if let Ok(img) = decode_image_bytes(&bmp) {
                            return Some(img);
                        }
                    } else if !ptr.is_null() {
                        GlobalUnlock(h);
                    }
                }
                None
            })();

            let _ = CloseClipboard();
            result
        }
    }

    unsafe extern "system" fn control_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_COPYDATA if lparam != 0 => {
                let cds = unsafe { &*(lparam as *const COPYDATASTRUCT) };
                let len = cds.cbData as usize;
                if cds.dwData == COPYDATA_REF_CMD
                    && !cds.lpData.is_null()
                    && len > 0
                    && len <= MAX_CMD_BYTES
                {
                    let bytes = unsafe { std::slice::from_raw_parts(cds.lpData as *const u8, len) };
                    if let Ok(text) = std::str::from_utf8(bytes) {
                        APP.with(|cell| {
                            if let Some(app) = cell.borrow_mut().as_mut() {
                                for line in text.lines() {
                                    if let Some(cmd) = parse_command(line) {
                                        app.apply_command(cmd);
                                    }
                                }
                            }
                        });
                    }
                    return 1;
                }
                0
            }
            WM_DESTROY => {
                unsafe { PostQuitMessage(0) };
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    unsafe extern "system" fn pin_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
            WM_DROPFILES => {
                let hdrop = wparam as HDROP;
                let mut dropped = Vec::new();
                unsafe {
                    let count = DragQueryFileW(hdrop, u32::MAX, null_mut(), 0);
                    for i in 0..count {
                        let len = DragQueryFileW(hdrop, i, null_mut(), 0);
                        if len > 0 {
                            let mut buf = vec![0u16; (len + 1) as usize];
                            DragQueryFileW(hdrop, i, buf.as_mut_ptr(), len + 1);
                            let path = String::from_utf16_lossy(&buf[..len as usize]);
                            dropped.push(PathBuf::from(path));
                        }
                    }
                    DragFinish(hdrop);
                }
                APP.with(|cell| {
                    if let Some(app) = cell.borrow_mut().as_mut() {
                        for p in dropped {
                            app.pin_image_file(&p);
                        }
                    }
                });
                0
            }
            WM_SETCURSOR => {
                let cursor_id = APP.with(|cell| {
                    let borrow = cell.borrow();
                    let app = borrow.as_ref()?;
                    let id = app.hwnd_to_id.get(&(hwnd as isize))?;
                    let pin = app.ref_state.pins.iter().find(|p| &p.id == id)?;
                    let mut pt = POINT { x: 0, y: 0 };
                    unsafe {
                        let _ = GetCursorPos(&raw mut pt);
                    }
                    let zone = hit_test_pin(
                        pt.x - pin.x,
                        pt.y - pin.y,
                        pin.width,
                        pin.height,
                        true,
                        pin.locked,
                    );
                    Some(match zone {
                        HitZone::Button(_) => IDC_HAND,
                        HitZone::Resize(ResizeEdge::Top | ResizeEdge::Bottom) => IDC_SIZENS,
                        HitZone::Resize(ResizeEdge::Left | ResizeEdge::Right) => IDC_SIZEWE,
                        HitZone::Resize(ResizeEdge::TopLeft | ResizeEdge::BottomRight) => {
                            IDC_SIZENWSE
                        }
                        HitZone::Resize(ResizeEdge::TopRight | ResizeEdge::BottomLeft) => {
                            IDC_SIZENESW
                        }
                        HitZone::Body if !pin.locked => IDC_SIZEALL,
                        HitZone::Body => IDC_ARROW,
                    })
                });
                if let Some(cid) = cursor_id {
                    unsafe {
                        SetCursor(LoadCursorW(null_mut(), cid));
                    }
                    return 1;
                }
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            WM_MOUSEMOVE => {
                APP.with(|cell| {
                    let mut borrow = cell.borrow_mut();
                    let Some(app) = borrow.as_mut() else {
                        return;
                    };
                    let Some(id) = app.hwnd_to_id.get(&(hwnd as isize)).cloned() else {
                        return;
                    };
                    if app.hovered_pin.as_deref() != Some(id.as_str()) {
                        let prev = app.hovered_pin.replace(id.clone());
                        if let Some(prev_id) = prev {
                            app.redraw_pin(&prev_id);
                        }
                        app.redraw_pin(&id);
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        unsafe {
                            let _ = TrackMouseEvent(&raw mut tme);
                        }
                    }

                    if let Some(drag) = app.drag.clone() {
                        let mut pt = POINT { x: 0, y: 0 };
                        unsafe {
                            let _ = GetCursorPos(&raw mut pt);
                        }
                        let (_, _, max_w, max_h) = Win32App::work_area();
                        match drag {
                            DragMode::Move {
                                pin_id,
                                start_pin_x,
                                start_pin_y,
                                start_cursor_x,
                                start_cursor_y,
                            } => {
                                let nx = start_pin_x + (pt.x - start_cursor_x);
                                let ny = start_pin_y + (pt.y - start_cursor_y);
                                if let Some(pin) =
                                    app.ref_state.pins.iter_mut().find(|p| p.id == pin_id)
                                {
                                    pin.x = nx;
                                    pin.y = ny;
                                }
                                unsafe {
                                    let _ = SetWindowPos(
                                        hwnd,
                                        HWND_TOPMOST,
                                        nx - HANDLE_PAD,
                                        ny - HANDLE_PAD,
                                        0,
                                        0,
                                        SWP_NOSIZE | SWP_NOACTIVATE,
                                    );
                                }
                            }
                            DragMode::Resize {
                                pin_id,
                                edge,
                                start_x,
                                start_y,
                                start_w,
                                start_h,
                                start_cursor_x,
                                start_cursor_y,
                            } => {
                                let dx = pt.x - start_cursor_x;
                                let dy = pt.y - start_cursor_y;
                                let mut updated = false;
                                if let Some(pin) =
                                    app.ref_state.pins.iter_mut().find(|p| p.id == pin_id)
                                {
                                    let (nx, ny, nw, nh) = PinnedImageEntry::compute_aspect_resize(
                                        start_x,
                                        start_y,
                                        start_w,
                                        start_h,
                                        pin.natural_width,
                                        pin.natural_height,
                                        edge,
                                        dx,
                                        dy,
                                        max_w,
                                        max_h,
                                    );
                                    if pin.x != nx
                                        || pin.y != ny
                                        || pin.width != nw
                                        || pin.height != nh
                                    {
                                        pin.x = nx;
                                        pin.y = ny;
                                        pin.width = nw;
                                        pin.height = nh;
                                        updated = true;
                                    }
                                }
                                if updated {
                                    app.redraw_pin(&pin_id);
                                }
                            }
                        }
                    }
                });
                0
            }
            WM_MOUSELEAVE => {
                APP.with(|cell| {
                    if let Some(app) = cell.borrow_mut().as_mut()
                        && let Some(prev) = app.hovered_pin.take()
                    {
                        app.redraw_pin(&prev);
                    }
                });
                0
            }
            WM_LBUTTONDOWN => {
                APP.with(|cell| {
                    let mut borrow = cell.borrow_mut();
                    let Some(app) = borrow.as_mut() else {
                        return;
                    };
                    let Some(id) = app.hwnd_to_id.get(&(hwnd as isize)).cloned() else {
                        return;
                    };
                    let Some(pin) = app.ref_state.pins.iter().find(|p| p.id == id).cloned() else {
                        return;
                    };
                    let mut pt = POINT { x: 0, y: 0 };
                    unsafe {
                        let _ = GetCursorPos(&raw mut pt);
                    }
                    let zone = hit_test_pin(
                        pt.x - pin.x,
                        pt.y - pin.y,
                        pin.width,
                        pin.height,
                        true,
                        pin.locked,
                    );
                    match zone {
                        HitZone::Button(ChromeButton::Close) => {
                            app.apply_command(RefCommand::Close(id));
                        }
                        HitZone::Button(ChromeButton::Lock) => {
                            app.apply_command(RefCommand::ToggleLock(id));
                        }
                        HitZone::Button(ChromeButton::OpacityDown) => {
                            app.apply_command(RefCommand::SetOpacity {
                                id,
                                opacity: pin.opacity - OPACITY_STEP,
                            });
                        }
                        HitZone::Button(ChromeButton::OpacityUp) => {
                            app.apply_command(RefCommand::SetOpacity {
                                id,
                                opacity: pin.opacity + OPACITY_STEP,
                            });
                        }
                        HitZone::Resize(edge) => {
                            app.ref_state.bring_to_front(&id);
                            unsafe {
                                let _ = SetWindowPos(
                                    hwnd,
                                    HWND_TOPMOST,
                                    0,
                                    0,
                                    0,
                                    0,
                                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                                );
                                SetCapture(hwnd);
                            }
                            app.drag = Some(DragMode::Resize {
                                pin_id: id.clone(),
                                edge,
                                start_x: pin.x,
                                start_y: pin.y,
                                start_w: pin.width,
                                start_h: pin.height,
                                start_cursor_x: pt.x,
                                start_cursor_y: pt.y,
                            });
                            app.redraw_pin(&id);
                        }
                        HitZone::Body => {
                            if pin.locked {
                                return;
                            }
                            app.ref_state.bring_to_front(&id);
                            unsafe {
                                let _ = SetWindowPos(
                                    hwnd,
                                    HWND_TOPMOST,
                                    0,
                                    0,
                                    0,
                                    0,
                                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                                );
                                SetCapture(hwnd);
                            }
                            app.drag = Some(DragMode::Move {
                                pin_id: id.clone(),
                                start_pin_x: pin.x,
                                start_pin_y: pin.y,
                                start_cursor_x: pt.x,
                                start_cursor_y: pt.y,
                            });
                            app.redraw_pin(&id);
                        }
                    }
                });
                0
            }
            WM_LBUTTONUP => {
                APP.with(|cell| {
                    if let Some(app) = cell.borrow_mut().as_mut()
                        && let Some(drag) = app.drag.take()
                    {
                        unsafe {
                            let _ = ReleaseCapture();
                        }
                        let pin_id = match drag {
                            DragMode::Move { pin_id, .. } | DragMode::Resize { pin_id, .. } => {
                                pin_id
                            }
                        };
                        save_ref_state(&app.ref_state);
                        app.redraw_pin(&pin_id);
                    }
                });
                0
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam >> 16) as u16) as i16;
                APP.with(|cell| {
                    if let Some(app) = cell.borrow_mut().as_mut()
                        && let Some(id) = app.hwnd_to_id.get(&(hwnd as isize)).cloned()
                    {
                        let mut changed = false;
                        if let Some(pin) = app.ref_state.pins.iter_mut().find(|p| p.id == id)
                            && !pin.locked
                        {
                            let step = if delta > 0 { 0.05 } else { -0.05 };
                            pin.opacity = clamp_opacity(pin.opacity + step);
                            changed = true;
                        }
                        if changed {
                            save_ref_state(&app.ref_state);
                            app.redraw_pin(&id);
                        }
                    }
                });
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    pub fn run() {
        unsafe {
            let hinstance = GetModuleHandleW(null());
            let ctrl_class_w = to_wide_null(CONTROL_WINDOW_CLASS_NAME);
            let pin_class_w = to_wide_null(PIN_WINDOW_CLASS_NAME);

            let ctrl_wc = WNDCLASSW {
                lpfnWndProc: Some(control_wnd_proc),
                hInstance: hinstance,
                lpszClassName: ctrl_class_w.as_ptr(),
                ..std::mem::zeroed()
            };
            RegisterClassW(&raw const ctrl_wc);

            let pin_wc = WNDCLASSW {
                lpfnWndProc: Some(pin_wnd_proc),
                hInstance: hinstance,
                lpszClassName: pin_class_w.as_ptr(),
                ..std::mem::zeroed()
            };
            RegisterClassW(&raw const pin_wc);

            let ctrl_hwnd = CreateWindowExW(
                0,
                ctrl_class_w.as_ptr(),
                ctrl_class_w.as_ptr(),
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
            if ctrl_hwnd.is_null() {
                eprintln!("omniput-ref: failed to create Windows control window");
                std::process::exit(1);
            }

            let mut app = Win32App {
                hinstance,
                pin_class_w,
                ctrl_hwnd,
                ref_state: RefState::default(),
                images: ImageStore::default(),
                hwnds: HashMap::new(),
                hwnd_to_id: HashMap::new(),
                hovered_pin: None,
                drag: None,
            };
            app.restore_saved_session();

            APP.with(|cell| {
                *cell.borrow_mut() = Some(app);
            });

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&raw mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&raw const msg);
                DispatchMessageW(&raw const msg);
            }

            APP.with(|cell| {
                *cell.borrow_mut() = None;
            });
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod platform {
    use std::io;
    #[allow(dead_code)]
    pub fn send_control_command(_command: &str) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Win32 backend is only supported on Windows",
        ))
    }
    #[allow(dead_code)]
    pub fn run() {}
}

#[allow(unused_imports)]
pub use platform::{run, send_control_command};
