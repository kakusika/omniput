//! Linux Wayland (Hyprland / wlroots) backend for `omniput-drop`.
//!
//! Renders `DropSenderOverlay` (centered layer-shell drop zone with `wl_data_device`
//! file drop support) and `DropReceiveToast` (bottom-right non-focus-stealing
//! notification card) via Slint's `MinimalSoftwareWindow` over safe `wl_shm` buffers.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::env;
use std::fs::{self, Permissions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use memfd::{FileSeal, Memfd, MemfdOptions};
use omniput_ipc::IpcEndpoint;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use slint::platform::software_renderer::{
    MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType,
};
use slint::platform::{Platform, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{
    ComponentHandle, LogicalPosition, ModelRc, PhysicalSize, Rgba8Pixel, SharedPixelBuffer,
    SharedString, VecModel,
};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_data_device::{self, WlDataDevice};
use wayland_client::protocol::wl_data_device_manager::{DndAction, WlDataDeviceManager};
use wayland_client::protocol::wl_data_offer::{self, WlDataOffer};
use wayland_client::protocol::wl_pointer::{self, ButtonState, WlPointer};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::protocol::wl_shm::{Format, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::{
    Layer, ZwlrLayerShellV1,
};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::{
    Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1,
};

use crate::config::DropEdge;
use crate::control::{DropCommand, parse_command};
use crate::engine::{DropUiSnapshot, EngineAction, EngineHandle, spawn_engine};
use crate::picker;
use crate::storage::{open_file, parse_uri_list, pin_in_ref, reveal_in_folder};
use crate::{DropPeerItem, DropReceiveToast, DropSenderOverlay, theme};

const CONTROL_IO_TIMEOUT: Duration = Duration::from_millis(500);
const SENDER_W: u32 = 360;
const SENDER_H: u32 = 264;
const TOAST_W: u32 = 344;
const TOAST_H: u32 = 112;
const EDGE_STRIP_THICKNESS: u32 = 4;
const EDGE_STRIP_HORIZONTAL_LEN: u32 = 420;
const EDGE_STRIP_VERTICAL_LEN: u32 = 360;
const BTN_LEFT: u32 = 0x110;

pub fn control_socket_path() -> PathBuf {
    if let Some(dir) = env::var_os("XDG_RUNTIME_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir).join("omniput-drop.sock");
    }
    let uid = rustix::process::getuid().as_raw();
    PathBuf::from(format!("/tmp/omniput-drop-{uid}.sock"))
}

pub fn send_control_command(command: &str) -> io::Result<()> {
    let path = control_socket_path();
    let mut stream = UnixStream::connect(&path)?;
    let _ = stream.set_write_timeout(Some(CONTROL_IO_TIMEOUT));
    stream.write_all(command.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()
}

struct ControlServer {
    path: PathBuf,
    listener: UnixListener,
}

impl ControlServer {
    fn bind(path: PathBuf) -> io::Result<Self> {
        if path.exists() {
            if UnixStream::connect(&path).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!(
                        "another omniput-drop instance is already listening on {}",
                        path.display()
                    ),
                ));
            }
            let _ = fs::remove_file(&path);
        }
        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        Ok(Self { path, listener })
    }

    fn as_fd(&self) -> BorrowedFd<'_> {
        self.listener.as_fd()
    }

    fn try_accept(&self) -> (Vec<DropCommand>, bool) {
        let mut cmds = Vec::new();
        let mut woke = false;
        loop {
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(CONTROL_IO_TIMEOUT));
                    let mut buf = [0u8; 4096];
                    if let Ok(n) = stream.read(&mut buf)
                        && let Ok(text) = std::str::from_utf8(&buf[..n])
                    {
                        for line in text.lines() {
                            if line.trim().eq_ignore_ascii_case("refresh") {
                                woke = true;
                            } else if let Some(cmd) = parse_command(line) {
                                cmds.push(cmd);
                            }
                        }
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        (cmds, woke)
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

struct MultiWindowPlatform {
    windows: Rc<RefCell<VecDeque<Rc<MinimalSoftwareWindow>>>>,
    start: Instant,
}

impl Platform for MultiWindowPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        let win = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        self.windows.borrow_mut().push_back(Rc::clone(&win));
        Ok(win)
    }

    fn duration_since_start(&self) -> Duration {
        self.start.elapsed()
    }
}

struct ShmBuffer {
    _memfd: Memfd,
    pool: WlShmPool,
    buffer: WlBuffer,
}

impl ShmBuffer {
    fn from_pixels(
        shm: &WlShm,
        qh: &QueueHandle<WaylandDrop>,
        width: u32,
        height: u32,
        pixels: &[PremultipliedRgbaColor],
    ) -> io::Result<Self> {
        let mut bgra = Vec::with_capacity(pixels.len() * 4);
        for px in pixels {
            bgra.push(px.blue);
            bgra.push(px.green);
            bgra.push(px.red);
            bgra.push(px.alpha);
        }
        let mfd = MemfdOptions::default()
            .allow_sealing(true)
            .create("omniput-drop-shm")
            .map_err(io::Error::other)?;
        let mut file = mfd.as_file();
        file.set_len(bgra.len() as u64)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&bgra)?;
        file.flush()?;
        let _ = mfd.add_seal(FileSeal::SealShrink);
        let pool = shm.create_pool(mfd.as_file().as_fd(), bgra.len() as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            (width * 4) as i32,
            Format::Argb8888,
            qh,
            (),
        );
        Ok(Self {
            _memfd: mfd,
            pool,
            buffer,
        })
    }
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
    }
}

struct LayerWindow {
    surface: WlSurface,
    layer_surface: ZwlrLayerSurfaceV1,
    width: u32,
    height: u32,
    configured: bool,
    buffer: Option<ShmBuffer>,
}

impl Drop for LayerWindow {
    fn drop(&mut self) {
        self.buffer = None;
        self.layer_surface.destroy();
        self.surface.destroy();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SurfaceKind {
    Sender,
    Edge,
    Toast,
}

fn edge_anchor(edge: DropEdge) -> Anchor {
    match edge {
        DropEdge::Top => Anchor::Top,
        DropEdge::Bottom => Anchor::Bottom,
        DropEdge::Left => Anchor::Left,
        DropEdge::Right => Anchor::Right,
        DropEdge::Off => Anchor::empty(),
    }
}

fn edge_collapsed_size(edge: DropEdge) -> (u32, u32) {
    match edge {
        DropEdge::Top | DropEdge::Bottom => (EDGE_STRIP_HORIZONTAL_LEN, EDGE_STRIP_THICKNESS),
        DropEdge::Left | DropEdge::Right => (EDGE_STRIP_THICKNESS, EDGE_STRIP_VERTICAL_LEN),
        DropEdge::Off => (1, 1),
    }
}

struct PendingDndOffer {
    offer: WlDataOffer,
    mimes: Vec<String>,
}

struct WaylandDrop {
    compositor: Option<WlCompositor>,
    shm: Option<WlShm>,
    layer_shell: Option<ZwlrLayerShellV1>,
    seat: Option<WlSeat>,
    pointer: Option<WlPointer>,
    data_device_mgr: Option<WlDataDeviceManager>,
    data_device: Option<WlDataDevice>,

    sender_win: Option<LayerWindow>,
    edge_win: Option<LayerWindow>,
    edge_sensor_edge: DropEdge,
    edge_expanded: bool,
    edge_dnd_active: bool,
    edge_buffer_dirty: bool,
    pending_edge_open: Option<DropEdge>,
    pending_edge_close_if_idle: bool,
    toast_win: Option<LayerWindow>,
    sender_sw: Rc<MinimalSoftwareWindow>,
    toast_sw: Rc<MinimalSoftwareWindow>,

    hovered: Option<SurfaceKind>,
    pointer_x: f32,
    pointer_y: f32,

    dnd_offers: HashMap<wayland_client::backend::ObjectId, PendingDndOffer>,
    active_dnd_offer: Option<wayland_client::backend::ObjectId>,
    dnd_hover: bool,
    dropped_paths: Vec<PathBuf>,
    needs_redraw: bool,
}

impl WaylandDrop {
    fn surface_kind(&self, id: &wayland_client::backend::ObjectId) -> Option<SurfaceKind> {
        if self
            .sender_win
            .as_ref()
            .is_some_and(|w| w.surface.id() == *id)
        {
            return Some(SurfaceKind::Sender);
        }
        if self
            .edge_win
            .as_ref()
            .is_some_and(|w| w.surface.id() == *id)
        {
            return Some(SurfaceKind::Edge);
        }
        if self
            .toast_win
            .as_ref()
            .is_some_and(|w| w.surface.id() == *id)
        {
            return Some(SurfaceKind::Toast);
        }
        None
    }

    fn set_edge_expanded(&mut self, expanded: bool) {
        if self.edge_expanded == expanded {
            return;
        }
        self.edge_expanded = expanded;
        let (target_w, target_h) = if expanded {
            (SENDER_W, SENDER_H)
        } else {
            edge_collapsed_size(self.edge_sensor_edge)
        };
        if let Some(win) = self.edge_win.as_mut() {
            win.layer_surface.set_size(target_w, target_h);
            win.layer_surface.set_keyboard_interactivity(if expanded {
                KeyboardInteractivity::OnDemand
            } else {
                KeyboardInteractivity::None
            });
            win.surface.commit();
            win.buffer = None;
        }
        if expanded {
            self.sender_sw
                .set_size(PhysicalSize::new(SENDER_W, SENDER_H));
            self.needs_redraw = true;
        } else {
            self.edge_buffer_dirty = true;
            if self.hovered == Some(SurfaceKind::Edge) {
                self.hovered = None;
            }
        }
    }

    fn ensure_edge(&mut self, qh: &QueueHandle<Self>, edge: DropEdge, expanded: bool) {
        if edge == DropEdge::Off {
            if self.edge_win.take().is_some() && self.hovered == Some(SurfaceKind::Edge) {
                self.hovered = None;
            }
            self.edge_sensor_edge = DropEdge::Off;
            self.edge_expanded = false;
            self.edge_dnd_active = false;
            return;
        }
        if self.edge_win.is_some() && self.edge_sensor_edge != edge {
            self.edge_win = None;
            self.edge_expanded = false;
            self.edge_dnd_active = false;
        }
        if self.edge_win.is_none() {
            let (Some(comp), Some(ls)) = (self.compositor.as_ref(), self.layer_shell.as_ref())
            else {
                return;
            };
            let (w, h) = if expanded {
                (SENDER_W, SENDER_H)
            } else {
                edge_collapsed_size(edge)
            };
            let surface = comp.create_surface(qh, ());
            let layer_surface = ls.get_layer_surface(
                &surface,
                None,
                Layer::Overlay,
                "omniput-drop-edge".to_string(),
                qh,
                (),
            );
            layer_surface.set_size(w, h);
            layer_surface.set_anchor(edge_anchor(edge));
            layer_surface.set_margin(0, 0, 0, 0);
            layer_surface.set_exclusive_zone(-1);
            layer_surface.set_keyboard_interactivity(if expanded {
                KeyboardInteractivity::OnDemand
            } else {
                KeyboardInteractivity::None
            });
            surface.commit();
            self.edge_sensor_edge = edge;
            self.edge_expanded = expanded;
            self.edge_buffer_dirty = true;
            if expanded {
                self.sender_sw
                    .set_size(PhysicalSize::new(SENDER_W, SENDER_H));
                self.needs_redraw = true;
            }
            self.edge_win = Some(LayerWindow {
                surface,
                layer_surface,
                width: w,
                height: h,
                configured: false,
                buffer: None,
            });
        } else {
            self.set_edge_expanded(expanded);
        }
    }

    fn ensure_sender(&mut self, qh: &QueueHandle<Self>, show: bool) {
        if !show {
            if self.sender_win.take().is_some() && self.hovered == Some(SurfaceKind::Sender) {
                self.hovered = None;
            }
            return;
        }
        if self.sender_win.is_some() {
            return;
        }
        let (Some(comp), Some(ls)) = (self.compositor.as_ref(), self.layer_shell.as_ref()) else {
            return;
        };
        let surface = comp.create_surface(qh, ());
        let layer_surface = ls.get_layer_surface(
            &surface,
            None,
            Layer::Overlay,
            "omniput-drop-sender".to_string(),
            qh,
            (),
        );
        layer_surface.set_size(SENDER_W, SENDER_H);
        layer_surface.set_anchor(Anchor::empty());
        layer_surface.set_exclusive_zone(-1);
        layer_surface.set_keyboard_interactivity(KeyboardInteractivity::OnDemand);
        surface.commit();
        self.sender_sw
            .set_size(PhysicalSize::new(SENDER_W, SENDER_H));
        self.sender_win = Some(LayerWindow {
            surface,
            layer_surface,
            width: SENDER_W,
            height: SENDER_H,
            configured: false,
            buffer: None,
        });
        self.needs_redraw = true;
    }

    fn ensure_toast(&mut self, qh: &QueueHandle<Self>, show: bool) {
        if !show {
            if self.toast_win.take().is_some() && self.hovered == Some(SurfaceKind::Toast) {
                self.hovered = None;
            }
            return;
        }
        if self.toast_win.is_some() {
            return;
        }
        let (Some(comp), Some(ls)) = (self.compositor.as_ref(), self.layer_shell.as_ref()) else {
            return;
        };
        let surface = comp.create_surface(qh, ());
        let layer_surface = ls.get_layer_surface(
            &surface,
            None,
            Layer::Overlay,
            "omniput-drop-toast".to_string(),
            qh,
            (),
        );
        layer_surface.set_size(TOAST_W, TOAST_H);
        layer_surface.set_anchor(Anchor::Bottom | Anchor::Right);
        layer_surface.set_margin(0, 18, 18, 0);
        layer_surface.set_exclusive_zone(-1);
        layer_surface.set_keyboard_interactivity(KeyboardInteractivity::None);
        surface.commit();
        self.toast_sw.set_size(PhysicalSize::new(TOAST_W, TOAST_H));
        self.toast_win = Some(LayerWindow {
            surface,
            layer_surface,
            width: TOAST_W,
            height: TOAST_H,
            configured: false,
            buffer: None,
        });
        self.needs_redraw = true;
    }

    fn render_windows(&mut self, qh: &QueueHandle<Self>) {
        let Some(shm) = self.shm.as_ref() else {
            return;
        };
        if let Some(win) = self.sender_win.as_mut()
            && win.configured
        {
            let w = win.width;
            let h = win.height;
            let sw = Rc::clone(&self.sender_sw);
            let mut rendered = false;
            let mut pixels = vec![PremultipliedRgbaColor::default(); (w * h) as usize];
            sw.draw_if_needed(|renderer| {
                renderer.render(&mut pixels, w as usize);
                rendered = true;
            });
            if (rendered || self.needs_redraw)
                && let Ok(buf) = ShmBuffer::from_pixels(shm, qh, w, h, &pixels)
            {
                win.surface.attach(Some(&buf.buffer), 0, 0);
                win.surface.damage_buffer(0, 0, w as i32, h as i32);
                win.surface.commit();
                win.buffer = Some(buf);
            }
        }
        if let Some(win) = self.edge_win.as_mut()
            && win.configured
        {
            let w = win.width;
            let h = win.height;
            if self.edge_expanded {
                let sw = Rc::clone(&self.sender_sw);
                let mut rendered = false;
                let mut pixels = vec![PremultipliedRgbaColor::default(); (w * h) as usize];
                sw.draw_if_needed(|renderer| {
                    renderer.render(&mut pixels, w as usize);
                    rendered = true;
                });
                if (rendered || self.needs_redraw || win.buffer.is_none())
                    && let Ok(buf) = ShmBuffer::from_pixels(shm, qh, w, h, &pixels)
                {
                    win.surface.attach(Some(&buf.buffer), 0, 0);
                    win.surface.damage_buffer(0, 0, w as i32, h as i32);
                    win.surface.commit();
                    win.buffer = Some(buf);
                }
            } else if win.buffer.is_none() || self.edge_buffer_dirty {
                let pixels = vec![PremultipliedRgbaColor::default(); (w * h) as usize];
                if let Ok(buf) = ShmBuffer::from_pixels(shm, qh, w, h, &pixels) {
                    win.surface.attach(Some(&buf.buffer), 0, 0);
                    win.surface.damage_buffer(0, 0, w as i32, h as i32);
                    win.surface.commit();
                    win.buffer = Some(buf);
                    self.edge_buffer_dirty = false;
                }
            }
        }
        if let Some(win) = self.toast_win.as_mut()
            && win.configured
        {
            let w = win.width;
            let h = win.height;
            let sw = Rc::clone(&self.toast_sw);
            let mut rendered = false;
            let mut pixels = vec![PremultipliedRgbaColor::default(); (w * h) as usize];
            sw.draw_if_needed(|renderer| {
                renderer.render(&mut pixels, w as usize);
                rendered = true;
            });
            if (rendered || self.needs_redraw)
                && let Ok(buf) = ShmBuffer::from_pixels(shm, qh, w, h, &pixels)
            {
                win.surface.attach(Some(&buf.buffer), 0, 0);
                win.surface.damage_buffer(0, 0, w as i32, h as i32);
                win.surface.commit();
                win.buffer = Some(buf);
            }
        }
        self.needs_redraw = false;
    }
}

delegate_noop!(WaylandDrop: ignore WlCompositor);
delegate_noop!(WaylandDrop: ignore WlShm);
delegate_noop!(WaylandDrop: ignore WlShmPool);
delegate_noop!(WaylandDrop: ignore WlBuffer);
delegate_noop!(WaylandDrop: ignore WlSurface);
delegate_noop!(WaylandDrop: ignore ZwlrLayerShellV1);
delegate_noop!(WaylandDrop: ignore WlDataDeviceManager);

impl Dispatch<WlRegistry, ()> for WaylandDrop {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor =
                        Some(registry.bind::<WlCompositor, _, _>(name, version.min(5), qh, ()));
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind::<WlShm, _, _>(name, version.min(1), qh, ()));
                }
                "zwlr_layer_shell_v1" => {
                    state.layer_shell = Some(registry.bind::<ZwlrLayerShellV1, _, _>(
                        name,
                        version.min(4),
                        qh,
                        (),
                    ));
                }
                "wl_data_device_manager" => {
                    state.data_device_mgr = Some(registry.bind::<WlDataDeviceManager, _, _>(
                        name,
                        version.min(3),
                        qh,
                        (),
                    ));
                }
                "wl_seat" => {
                    state.seat =
                        Some(registry.bind::<WlSeat, _, _>(name, version.min(7), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<WlSeat, ()> for WaylandDrop {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities } = event {
            if capabilities
                .into_result()
                .is_ok_and(|c| c.contains(wl_seat::Capability::Pointer))
                && state.pointer.is_none()
            {
                state.pointer = Some(seat.get_pointer(qh, ()));
            }
            if state.data_device.is_none()
                && let Some(mgr) = &state.data_device_mgr
            {
                state.data_device = Some(mgr.get_data_device(seat, qh, ()));
            }
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for WaylandDrop {
    fn event(
        state: &mut Self,
        layer_surface: &ZwlrLayerSurfaceV1,
        event: wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::Event;
        match event {
            Event::Configure {
                serial,
                width,
                height,
            } => {
                layer_surface.ack_configure(serial);
                if let Some(w) = state.sender_win.as_mut()
                    && w.layer_surface.id() == layer_surface.id()
                {
                    if width > 0 {
                        w.width = width;
                    }
                    if height > 0 {
                        w.height = height;
                    }
                    w.configured = true;
                    state.sender_sw.set_size(PhysicalSize::new(w.width, w.height));
                    state.needs_redraw = true;
                } else if let Some(w) = state.edge_win.as_mut()
                    && w.layer_surface.id() == layer_surface.id()
                {
                    if width > 0 {
                        w.width = width;
                    }
                    if height > 0 {
                        w.height = height;
                    }
                    w.configured = true;
                    w.buffer = None;
                    if state.edge_expanded {
                        state.sender_sw.set_size(PhysicalSize::new(w.width, w.height));
                        state.needs_redraw = true;
                    } else {
                        state.edge_buffer_dirty = true;
                    }
                } else if let Some(w) = state.toast_win.as_mut()
                    && w.layer_surface.id() == layer_surface.id()
                {
                    if width > 0 {
                        w.width = width;
                    }
                    if height > 0 {
                        w.height = height;
                    }
                    w.configured = true;
                    state.toast_sw.set_size(PhysicalSize::new(w.width, w.height));
                    state.needs_redraw = true;
                }
            }
            Event::Closed => {
                if state
                    .sender_win
                    .as_ref()
                    .is_some_and(|w| w.layer_surface.id() == layer_surface.id())
                {
                    state.sender_win = None;
                }
                if state
                    .edge_win
                    .as_ref()
                    .is_some_and(|w| w.layer_surface.id() == layer_surface.id())
                {
                    state.edge_win = None;
                    state.edge_expanded = false;
                    state.edge_dnd_active = false;
                }
                if state
                    .toast_win
                    .as_ref()
                    .is_some_and(|w| w.layer_surface.id() == layer_surface.id())
                {
                    state.toast_win = None;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlPointer, ()> for WaylandDrop {
    fn event(
        state: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface,
                surface_x,
                surface_y,
                ..
            } => {
                state.hovered = state.surface_kind(&surface.id());
                state.pointer_x = surface_x as f32;
                state.pointer_y = surface_y as f32;
                let pos = LogicalPosition::new(state.pointer_x, state.pointer_y);
                match state.hovered {
                    Some(SurfaceKind::Sender) => {
                        state.sender_sw.dispatch_event(WindowEvent::PointerMoved {
                            position: pos,
                        });
                    }
                    Some(SurfaceKind::Edge) if state.edge_expanded => {
                        state.sender_sw.dispatch_event(WindowEvent::PointerMoved {
                            position: pos,
                        });
                    }
                    Some(SurfaceKind::Toast) => {
                        state.toast_sw.dispatch_event(WindowEvent::PointerMoved {
                            position: pos,
                        });
                    }
                    _ => {}
                }
            }
            wl_pointer::Event::Leave { .. } => {
                match state.hovered.take() {
                    Some(SurfaceKind::Sender) => {
                        state.sender_sw.dispatch_event(WindowEvent::PointerExited);
                    }
                    Some(SurfaceKind::Edge) if state.edge_expanded => {
                        state.sender_sw.dispatch_event(WindowEvent::PointerExited);
                    }
                    Some(SurfaceKind::Toast) => {
                        state.toast_sw.dispatch_event(WindowEvent::PointerExited);
                    }
                    _ => {}
                }
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                state.pointer_x = surface_x as f32;
                state.pointer_y = surface_y as f32;
                let pos = LogicalPosition::new(state.pointer_x, state.pointer_y);
                match state.hovered {
                    Some(SurfaceKind::Sender) => {
                        state.sender_sw.dispatch_event(WindowEvent::PointerMoved {
                            position: pos,
                        });
                    }
                    Some(SurfaceKind::Edge) if state.edge_expanded => {
                        state.sender_sw.dispatch_event(WindowEvent::PointerMoved {
                            position: pos,
                        });
                    }
                    Some(SurfaceKind::Toast) => {
                        state.toast_sw.dispatch_event(WindowEvent::PointerMoved {
                            position: pos,
                        });
                    }
                    _ => {}
                }
            }
            wl_pointer::Event::Button {
                button: BTN_LEFT,
                state: btn_state,
                ..
            } => {
                let pos = LogicalPosition::new(state.pointer_x, state.pointer_y);
                let ev = match btn_state.into_result() {
                    Ok(ButtonState::Pressed) => Some(WindowEvent::PointerPressed {
                        position: pos,
                        button: PointerEventButton::Left,
                    }),
                    Ok(ButtonState::Released) => Some(WindowEvent::PointerReleased {
                        position: pos,
                        button: PointerEventButton::Left,
                    }),
                    _ => None,
                };
                if let Some(ev) = ev {
                    match state.hovered {
                        Some(SurfaceKind::Sender) => state.sender_sw.dispatch_event(ev),
                        Some(SurfaceKind::Edge) if state.edge_expanded => {
                            state.sender_sw.dispatch_event(ev)
                        }
                        Some(SurfaceKind::Toast) => state.toast_sw.dispatch_event(ev),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlDataOffer, ()> for WaylandDrop {
    fn event(
        state: &mut Self,
        offer: &WlDataOffer,
        event: wl_data_offer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_offer::Event::Offer { mime_type } = event
            && let Some(entry) = state.dnd_offers.get_mut(&offer.id())
        {
            entry.mimes.push(mime_type);
        }
    }
}

impl Dispatch<WlDataDevice, ()> for WaylandDrop {
    fn event(
        state: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        conn: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::DataOffer { id } => {
                state.dnd_offers.insert(
                    id.id(),
                    PendingDndOffer {
                        offer: id,
                        mimes: Vec::new(),
                    },
                );
            }
            wl_data_device::Event::Enter {
                serial,
                surface,
                id: Some(offer),
                ..
            } => {
                let oid = offer.id();
                let entered_edge = state
                    .edge_win
                    .as_ref()
                    .is_some_and(|w| w.surface.id() == surface.id());
                let has_uri = state
                    .dnd_offers
                    .get(&oid)
                    .is_some_and(|o| o.mimes.iter().any(|m| m == "text/uri-list"));
                if has_uri {
                    offer.accept(serial, Some("text/uri-list".to_string()));
                    offer.set_actions(DndAction::Copy, DndAction::Copy);
                    state.active_dnd_offer = Some(oid);
                    state.dnd_hover = true;
                    if entered_edge {
                        state.edge_dnd_active = true;
                        state.pending_edge_open = Some(state.edge_sensor_edge);
                        state.set_edge_expanded(true);
                    }
                } else {
                    offer.accept(serial, None);
                    state.active_dnd_offer = None;
                    state.dnd_hover = false;
                }
            }
            wl_data_device::Event::Leave => {
                state.active_dnd_offer = None;
                state.dnd_hover = false;
                if state.edge_dnd_active {
                    state.edge_dnd_active = false;
                    state.pending_edge_close_if_idle = true;
                }
            }
            wl_data_device::Event::Drop => {
                state.dnd_hover = false;
                state.edge_dnd_active = false;
                let Some(oid) = state.active_dnd_offer.take() else {
                    return;
                };
                let Some(entry) = state.dnd_offers.remove(&oid) else {
                    return;
                };
                if let Ok((mut reader, writer)) = UnixStream::pair() {
                    let _ = reader.set_read_timeout(Some(Duration::from_millis(1000)));
                    entry
                        .offer
                        .receive("text/uri-list".to_string(), writer.as_fd());
                    drop(writer);
                    let _ = conn.flush();
                    let mut buf = Vec::new();
                    let _ = reader.read_to_end(&mut buf);
                    if let Ok(text) = std::str::from_utf8(&buf) {
                        state.dropped_paths.extend(parse_uri_list(text));
                    }
                }
                entry.offer.finish();
                entry.offer.destroy();
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(
        WaylandDrop,
        wl_data_device::WlDataDevice,
        [
            wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ())
        ]
    );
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

fn sync_ui_from_snapshot(
    sender_ui: &DropSenderOverlay,
    toast_ui: &DropReceiveToast,
    snap: &DropUiSnapshot,
    dnd_hover: bool,
    last_thumb_id: &mut Option<u64>,
) {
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
    sender_ui.set_dnd_hover(dnd_hover);

    if let Some(card) = snap.received_cards.first() {
        toast_ui.set_peer_name(SharedString::from(card.peer_name.as_str()));
        toast_ui.set_file_name(SharedString::from(card.file_name.as_str()));
        toast_ui.set_size_label(SharedString::from(card.size_label.as_str()));
        toast_ui.set_is_image(card.is_image);
        toast_ui.set_extra_count((snap.received_cards.len().saturating_sub(1)) as i32);
        if *last_thumb_id != Some(card.id) {
            *last_thumb_id = Some(card.id);
            if card.is_image
                && let Some(img) = load_thumbnail_image(&card.saved_path)
            {
                toast_ui.set_thumbnail(img);
                toast_ui.set_has_thumbnail(true);
            } else {
                toast_ui.set_has_thumbnail(false);
            }
        }
    } else {
        *last_thumb_id = None;
        toast_ui.set_has_thumbnail(false);
    }
}

pub fn run(ipc_override: Option<IpcEndpoint>, open_now: bool) {
    let conn = Connection::connect_to_env().unwrap_or_else(|err| {
        eprintln!("omniput-drop: failed to connect to Wayland display: {err}");
        std::process::exit(1);
    });
    let control = ControlServer::bind(control_socket_path()).unwrap_or_else(|err| {
        eprintln!("omniput-drop: failed to bind control socket: {err}");
        std::process::exit(1);
    });

    let windows_queue: Rc<RefCell<VecDeque<Rc<MinimalSoftwareWindow>>>> =
        Rc::new(RefCell::new(VecDeque::new()));
    slint::platform::set_platform(Box::new(MultiWindowPlatform {
        windows: Rc::clone(&windows_queue),
        start: Instant::now(),
    }))
    .expect("failed to install Slint platform");

    let resolved_theme = theme::resolve_system();
    let sender_ui = DropSenderOverlay::new().expect("create DropSenderOverlay");
    let sender_sw = windows_queue
        .borrow_mut()
        .pop_front()
        .expect("sender software window");
    theme::apply_to_window(&sender_ui, &resolved_theme);
    let _ = sender_ui.show();

    let toast_ui = DropReceiveToast::new().expect("create DropReceiveToast");
    let toast_sw = windows_queue
        .borrow_mut()
        .pop_front()
        .expect("toast software window");
    theme::apply_to_window(&toast_ui, &resolved_theme);
    let _ = toast_ui.show();

    let engine: EngineHandle = spawn_engine(ipc_override, || {
        let _ = send_control_command("refresh");
    });

    {
        let eng = engine.clone();
        sender_ui.on_close_requested(move || eng.send(EngineAction::CloseSender));
    }
    {
        sender_ui.on_pick_files_requested(|| {
            std::thread::spawn(|| {
                for p in picker::pick_files() {
                    let _ = send_control_command(&format!("send {}", p.display()));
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

    let mut event_queue: EventQueue<WaylandDrop> = conn.new_event_queue();
    let qh = event_queue.handle();
    let _registry = conn.display().get_registry(&qh, ());

    let mut state = WaylandDrop {
        compositor: None,
        shm: None,
        layer_shell: None,
        seat: None,
        pointer: None,
        data_device_mgr: None,
        data_device: None,
        sender_win: None,
        edge_win: None,
        edge_sensor_edge: DropEdge::Off,
        edge_expanded: false,
        edge_dnd_active: false,
        edge_buffer_dirty: false,
        pending_edge_open: None,
        pending_edge_close_if_idle: false,
        toast_win: None,
        sender_sw,
        toast_sw,
        hovered: None,
        pointer_x: 0.0,
        pointer_y: 0.0,
        dnd_offers: HashMap::new(),
        active_dnd_offer: None,
        dnd_hover: false,
        dropped_paths: Vec::new(),
        needs_redraw: true,
    };

    let _ = event_queue.roundtrip(&mut state);
    let _ = event_queue.roundtrip(&mut state);

    let mut last_thumb_id: Option<u64> = None;
    let mut should_quit = false;

    while !should_quit {
        slint::platform::update_timers_and_animations();

        let (cmds, _woke) = control.try_accept();
        for cmd in cmds {
            match cmd {
                DropCommand::Open => engine.send(EngineAction::OpenSender),
                DropCommand::Close => engine.send(EngineAction::CloseSender),
                DropCommand::SendPath(p) => {
                    engine.send(EngineAction::QueueFiles(vec![PathBuf::from(p)]));
                }
                DropCommand::PickAndSend => {
                    std::thread::spawn(|| {
                        for p in picker::pick_files() {
                            let _ = send_control_command(&format!("send {}", p.display()));
                        }
                    });
                }
                DropCommand::Quit => {
                    should_quit = true;
                }
            }
        }

        if let Some(edge) = state.pending_edge_open.take() {
            engine.send(EngineAction::OpenSenderAtEdge(edge));
        }
        if state.pending_edge_close_if_idle {
            state.pending_edge_close_if_idle = false;
            engine.send(EngineAction::CloseSenderIfIdle);
        }
        if !state.dropped_paths.is_empty() {
            let paths = std::mem::take(&mut state.dropped_paths);
            engine.send(EngineAction::QueueFiles(paths));
        }

        let snap = engine.snapshot();
        sync_ui_from_snapshot(
            &sender_ui,
            &toast_ui,
            &snap,
            state.dnd_hover,
            &mut last_thumb_id,
        );
        let centered_sender_open = snap.sender_open && snap.sender_anchor_edge.is_none();
        let active_edge = if snap.enabled && !centered_sender_open {
            snap.edge_trigger
        } else {
            DropEdge::Off
        };
        let edge_expanded =
            active_edge != DropEdge::Off && (snap.sender_open || state.edge_dnd_active);
        state.ensure_sender(&qh, centered_sender_open);
        state.ensure_edge(&qh, active_edge, edge_expanded);
        state.ensure_toast(&qh, !snap.received_cards.is_empty());
        state.render_windows(&qh);
        let _ = conn.flush();

        if let Some(guard) = event_queue.prepare_read() {
            let wl_fd = guard.connection_fd();
            let ctrl_fd = control.as_fd();
            let mut fds = [
                PollFd::new(&wl_fd, PollFlags::IN),
                PollFd::new(&ctrl_fd, PollFlags::IN),
            ];
            let timeout = Timespec {
                tv_sec: 0,
                tv_nsec: 100_000_000,
            };
            let _ = poll(&mut fds, Some(&timeout));
            if fds[0].revents().contains(PollFlags::IN) {
                let _ = guard.read();
            } else {
                drop(guard);
            }
        }
        let _ = event_queue.dispatch_pending(&mut state);
    }
}
