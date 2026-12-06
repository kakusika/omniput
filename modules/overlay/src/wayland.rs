//! Native Linux Wayland radial overlay using `zwlr_layer_surface_v1` and
//! Slint's `MinimalSoftwareWindow` over safe `wl_shm` (`memfd`) buffers.
//!
//! Zero `unsafe` code: pixel buffers are written into anonymous `memfd` files
//! via standard `Seek` + `Write` calls and shared with the compositor through
//! `wl_shm::create_pool`.
//!
//! Positioning queries Hyprland's UNIX IPC socket (`j/cursorpos` and
//! `j/monitors`) when available to place the 360x360 layer surface centered
//! around the cursor and clamped within the active monitor's work area,
//! falling back to screen-centered placement on other wlroots compositors.

use std::cell::RefCell;
use std::env;
use std::fs::{self, Permissions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use memfd::Memfd;
use memfd::MemfdOptions;
use omniput_ipc::IpcEndpoint;
use rustix::event::{PollFd, PollFlags, Timespec};
use serde::Deserialize;
use slint::platform::software_renderer::{
    MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType,
};
use slint::platform::{Platform, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, PhysicalSize};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool,
    wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{self, Layer},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity},
};

use crate::config::OverlayConfig;
use crate::radial::{RadialGeometry, RadialSession, SessionOutcome, clamp_window_origin};
use crate::{OverlayController, RadialOverlay, ipc};

const HYPRLAND_IPC_TIMEOUT: Duration = Duration::from_millis(200);
const TOGGLE_IO_TIMEOUT: Duration = Duration::from_millis(50);
const LAYER_NAMESPACE: &str = "omniput-overlay";
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const KEY_ESC: u32 = 1;

// ---------------------------------------------------------------------------
// Hyprland IPC & Monitor Margin Calculation
// ---------------------------------------------------------------------------

/// Monitor geometry parsed from Hyprland's `j/monitors` IPC response.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct HyprlandMonitor {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    #[serde(default = "default_scale")]
    pub scale: f64,
    #[serde(default)]
    pub transform: i32,
    #[serde(default)]
    pub reserved: [i32; 4],
    #[serde(default)]
    pub focused: bool,
}

const fn default_scale() -> f64 {
    1.0
}

impl HyprlandMonitor {
    /// Returns the monitor dimensions in logical pixels, accounting for scale
    /// and 90/270-degree rotation transforms.
    pub fn logical_size(&self) -> (i32, i32) {
        let scale = if self.scale > 0.0 { self.scale } else { 1.0 };
        let (phys_w, phys_h) = if self.transform % 2 != 0 {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        };
        let lw = ((phys_w as f64) / scale).round().max(1.0) as i32;
        let lh = ((phys_h as f64) / scale).round().max(1.0) as i32;
        (lw, lh)
    }

    /// Returns whether the global logical point `(px, py)` lies within this monitor.
    pub fn contains(&self, px: i32, py: i32) -> bool {
        let (lw, lh) = self.logical_size();
        px >= self.x && px < self.x + lw && py >= self.y && py < self.y + lh
    }
}

#[derive(Deserialize)]
struct CursorPosJson {
    x: f64,
    y: f64,
}

/// Parses Hyprland cursor coordinates from either `j/cursorpos` JSON
/// (`{"x": 123, "y": 456}`) or plain-text `cursorpos` (`123, 456`).
pub fn parse_hyprland_cursorpos(raw: &str) -> Option<(i32, i32)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{') {
        let parsed: CursorPosJson = serde_json::from_str(trimmed).ok()?;
        if !parsed.x.is_finite() || !parsed.y.is_finite() {
            return None;
        }
        return Some((parsed.x.round() as i32, parsed.y.round() as i32));
    }
    let (xs, ys) = trimmed.split_once(',')?;
    let x = xs.trim().parse::<f64>().ok()?;
    let y = ys.trim().parse::<f64>().ok()?;
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    Some((x.round() as i32, y.round() as i32))
}

/// Parses Hyprland's `j/monitors` JSON array.
pub fn parse_hyprland_monitors(raw: &str) -> Option<Vec<HyprlandMonitor>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    serde_json::from_str(trimmed).ok()
}

/// Computes `(left_margin, top_margin)` in monitor-local logical pixels for a
/// square `size x size` layer surface anchored to `TOP | LEFT`, centered on
/// `cursor` and clamped inside the monitor's usable work area.
pub fn compute_layer_margins(
    cursor: (i32, i32),
    monitors: &[HyprlandMonitor],
    size: i32,
) -> Option<(i32, i32)> {
    let mon = monitors
        .iter()
        .find(|m| m.contains(cursor.0, cursor.1))
        .or_else(|| monitors.iter().find(|m| m.focused))
        .or_else(|| monitors.first())?;

    let (lw, lh) = mon.logical_size();
    let local_cursor = (cursor.0 - mon.x, cursor.1 - mon.y);
    let left_res = mon.reserved[0].max(0);
    let top_res = mon.reserved[1].max(0);
    let right_res = mon.reserved[2].max(0);
    let bottom_res = mon.reserved[3].max(0);
    let work_area = (
        left_res,
        top_res,
        (lw - right_res).max(left_res),
        (lh - bottom_res).max(top_res),
    );
    let half = size / 2;
    let (origin, _center) = clamp_window_origin(local_cursor, half, size, work_area);
    Some(origin)
}

fn hyprland_socket_path() -> Option<PathBuf> {
    let runtime_dir = env::var_os("XDG_RUNTIME_DIR")?;
    let sig = env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
    if runtime_dir.is_empty() || sig.is_empty() {
        return None;
    }
    let path = PathBuf::from(runtime_dir)
        .join("hypr")
        .join(sig)
        .join(".socket.sock");
    path.exists().then_some(path)
}

fn hyprland_request(socket: &Path, command: &str) -> Option<String> {
    let mut stream = UnixStream::connect(socket).ok()?;
    let _ = stream.set_read_timeout(Some(HYPRLAND_IPC_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HYPRLAND_IPC_TIMEOUT));
    stream.write_all(command.as_bytes()).ok()?;
    stream.flush().ok()?;
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    Some(response)
}

/// Queries Hyprland for the cursor position and active monitor work area,
/// returning `(left_margin, top_margin)` for a `size x size` layer surface.
/// Returns `None` when not running on Hyprland or if IPC fails.
fn query_hyprland_margins(size: i32) -> Option<(i32, i32)> {
    let socket = hyprland_socket_path()?;
    let cursor_raw = hyprland_request(&socket, "j/cursorpos")?;
    let cursor = parse_hyprland_cursorpos(&cursor_raw)?;
    let monitors_raw = hyprland_request(&socket, "j/monitors")?;
    let monitors = parse_hyprland_monitors(&monitors_raw)?;
    compute_layer_margins(cursor, &monitors, size)
}

// ---------------------------------------------------------------------------
// Pixel Conversion (Slint PremultipliedRgbaColor -> wl_shm Argb8888)
// ---------------------------------------------------------------------------

/// Converts Slint premultiplied RGBA pixels into Wayland `wl_shm::Format::Argb8888`
/// bytes (native-endian `0xAARRGGBB`, i.e. `[B, G, R, A]` on little-endian hosts).
pub fn premultiplied_to_argb8888_bytes(pixels: &[PremultipliedRgbaColor], out: &mut [u8]) {
    let (chunks, _) = out.as_chunks_mut::<4>();
    for (px, dst) in pixels.iter().zip(chunks) {
        let word = (u32::from(px.alpha) << 24)
            | (u32::from(px.red) << 16)
            | (u32::from(px.green) << 8)
            | u32::from(px.blue);
        *dst = word.to_ne_bytes();
    }
}

// ---------------------------------------------------------------------------
// Local Unix Control Socket (--toggle)
// ---------------------------------------------------------------------------

/// Command received over the local overlay control Unix socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToggleCommand {
    Toggle,
    Open,
    Close,
    Press,
    Release,
}

/// Resolves the per-user Unix socket path for `--toggle` control.
pub fn toggle_socket_path() -> PathBuf {
    if let Some(dir) = env::var_os("XDG_RUNTIME_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir).join("omniput-overlay.sock");
    }
    let uid = rustix::process::getuid().as_raw();
    PathBuf::from(format!("/tmp/omniput-overlay-{uid}.sock"))
}

/// Sends a control command (`"toggle"`, `"open"`, `"close"`, `"press"`, or
/// `"release"`) to `socket_path`.
pub fn send_control_command(socket_path: &Path, command: &str) -> io::Result<()> {
    let mut stream = UnixStream::connect(socket_path)?;
    let _ = stream.set_write_timeout(Some(TOGGLE_IO_TIMEOUT));
    stream.write_all(command.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()
}

/// Sends `"toggle"` to the running `omniput-overlay` instance on the default socket.
pub fn send_toggle_to_running_instance() -> io::Result<()> {
    let path = toggle_socket_path();
    send_control_command(&path, "toggle")
}

/// Non-blocking Unix domain socket listener for `--toggle` control.
///
/// Removes the socket file cleanly on [`Drop`].
pub struct ToggleServer {
    path: PathBuf,
    listener: UnixListener,
}

impl ToggleServer {
    /// Binds a user-only (`0600`) Unix listener at `path`, safely replacing any
    /// stale socket left behind by a crashed process.
    pub fn bind(path: PathBuf) -> io::Result<Self> {
        if path.exists() {
            if UnixStream::connect(&path).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!(
                        "another omniput-overlay instance is already listening on {}",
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

    /// Borrows the underlying socket descriptor for `poll()`.
    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.listener.as_fd()
    }

    /// Drains all pending client connections and returns parsed commands.
    pub fn try_accept_commands(&self) -> Vec<ToggleCommand> {
        let mut cmds = Vec::new();
        loop {
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(TOGGLE_IO_TIMEOUT));
                    let mut buf = [0u8; 64];
                    if let Ok(n) = stream.read(&mut buf)
                        && let Ok(text) = std::str::from_utf8(&buf[..n])
                    {
                        match text.trim().to_ascii_lowercase().as_str() {
                            "toggle" => cmds.push(ToggleCommand::Toggle),
                            "open" => cmds.push(ToggleCommand::Open),
                            "close" => cmds.push(ToggleCommand::Close),
                            "press" => cmds.push(ToggleCommand::Press),
                            "release" => cmds.push(ToggleCommand::Release),
                            _ => {}
                        }
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        cmds
    }
}

impl Drop for ToggleServer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

// ---------------------------------------------------------------------------
// Slint Custom Platform (MinimalSoftwareWindow)
// ---------------------------------------------------------------------------

struct WaylandPlatform {
    window: Rc<MinimalSoftwareWindow>,
    start_time: Instant,
}

impl WaylandPlatform {
    fn new(window: Rc<MinimalSoftwareWindow>) -> Self {
        Self {
            window,
            start_time: Instant::now(),
        }
    }
}

impl Platform for WaylandPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.window.clone())
    }

    fn duration_since_start(&self) -> Duration {
        self.start_time.elapsed()
    }
}

// ---------------------------------------------------------------------------
// Double-Buffered Safe wl_shm Pool
// ---------------------------------------------------------------------------

struct ShmSlot {
    memfd: Memfd,
    buffer: wl_buffer::WlBuffer,
    busy: bool,
}

struct ShmRing {
    slots: [ShmSlot; 2],
    width: i32,
    height: i32,
}

impl ShmRing {
    fn new(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<WaylandState>,
        width: u32,
        height: u32,
    ) -> io::Result<Self> {
        let w = i32::try_from(width.max(1)).unwrap_or(1);
        let h = i32::try_from(height.max(1)).unwrap_or(1);
        let stride = w.saturating_mul(4);
        let byte_len = stride.saturating_mul(h);

        let create_slot = |idx: usize| -> io::Result<ShmSlot> {
            let mfd = MemfdOptions::new()
                .create("omniput-overlay-shm")
                .map_err(io::Error::other)?;
            mfd.as_file().set_len(byte_len as u64)?;
            let pool = shm.create_pool(mfd.as_file().as_fd(), byte_len, qh, ());
            let buffer = pool.create_buffer(0, w, h, stride, wl_shm::Format::Argb8888, qh, idx);
            pool.destroy();
            Ok(ShmSlot {
                memfd: mfd,
                buffer,
                busy: false,
            })
        };

        let slot0 = create_slot(0)?;
        let slot1 = create_slot(1)?;
        Ok(Self {
            slots: [slot0, slot1],
            width: w,
            height: h,
        })
    }

    fn mark_released(&mut self, slot_idx: usize) {
        if let Some(slot) = self.slots.get_mut(slot_idx) {
            slot.busy = false;
        }
    }

    fn present(
        &mut self,
        surface: &wl_surface::WlSurface,
        argb_bytes: &[u8],
    ) -> io::Result<()> {
        let idx = if !self.slots[0].busy {
            0
        } else if !self.slots[1].busy {
            1
        } else {
            0
        };
        let slot = &mut self.slots[idx];
        let mut file = slot.memfd.as_file();
        file.seek(SeekFrom::Start(0))?;
        file.write_all(argb_bytes)?;
        slot.busy = true;
        surface.attach(Some(&slot.buffer), 0, 0);
        surface.damage_buffer(0, 0, self.width, self.height);
        surface.commit();
        Ok(())
    }

    fn destroy(self) {
        for slot in self.slots {
            slot.buffer.destroy();
        }
    }
}

// ---------------------------------------------------------------------------
// Wayland Layer-Shell State & Dispatch
// ---------------------------------------------------------------------------

enum PendingEvent {
    Configured { width: u32, height: u32 },
    SurfaceClosed,
    PointerMoved(f32, f32),
    PointerExited,
    PointerButton { pressed: bool, right_click: bool },
    EscapePressed,
}

struct ActiveSurface {
    wl_surface: wl_surface::WlSurface,
    layer_surface: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    shm: ShmRing,
    configured: bool,
    width: u32,
    height: u32,
    pointer_inside: bool,
    pointer_pos: (f32, f32),
}

struct WaylandState {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    seat: Option<wl_seat::WlSeat>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    active: Option<ActiveSurface>,
    pending: Vec<PendingEvent>,
}

impl WaylandState {
    fn new() -> Self {
        Self {
            compositor: None,
            shm: None,
            seat: None,
            layer_shell: None,
            pointer: None,
            keyboard: None,
            active: None,
            pending: Vec::new(),
        }
    }

    fn open_surface(&mut self, qh: &QueueHandle<Self>, size: u32) -> Result<(), String> {
        if self.active.is_some() {
            return Ok(());
        }
        let compositor = self
            .compositor
            .as_ref()
            .ok_or("missing Wayland wl_compositor global")?;
        let shm = self
            .shm
            .as_ref()
            .ok_or("missing Wayland wl_shm global")?;
        let layer_shell = self
            .layer_shell
            .as_ref()
            .ok_or("missing Wayland zwlr_layer_shell_v1 global")?;

        let wl_surface = compositor.create_surface(qh, ());
        let layer_surface = layer_shell.get_layer_surface(
            &wl_surface,
            None,
            Layer::Overlay,
            LAYER_NAMESPACE.to_string(),
            qh,
            (),
        );

        layer_surface.set_size(size, size);
        layer_surface.set_exclusive_zone(-1);
        layer_surface.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);

        if let Some((left, top)) = query_hyprland_margins(size as i32) {
            layer_surface.set_anchor(Anchor::Top | Anchor::Left);
            layer_surface.set_margin(top, 0, 0, left);
        } else {
            // Non-Hyprland fallback (e.g. Sway): center the layer surface.
            layer_surface.set_anchor(Anchor::empty());
            layer_surface.set_margin(0, 0, 0, 0);
        }

        // Initial bufferless commit required by zwlr_layer_surface_v1 before configure.
        wl_surface.commit();

        let ring = ShmRing::new(shm, qh, size, size)
            .map_err(|err| format!("failed to allocate wl_shm ring: {err}"))?;

        self.active = Some(ActiveSurface {
            wl_surface,
            layer_surface,
            shm: ring,
            configured: false,
            width: size,
            height: size,
            pointer_inside: false,
            pointer_pos: (size as f32 * 0.5, size as f32 * 0.5),
        });
        Ok(())
    }

    fn close_surface(&mut self) {
        if let Some(active) = self.active.take() {
            active.layer_surface.destroy();
            active.wl_surface.destroy();
            active.shm.destroy();
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" if state.compositor.is_none() => {
                    state.compositor = Some(registry.bind::<wl_compositor::WlCompositor, _, _>(
                        name,
                        version.min(6),
                        qh,
                        (),
                    ));
                }
                "wl_shm" if state.shm.is_none() => {
                    state.shm = Some(registry.bind::<wl_shm::WlShm, _, _>(
                        name,
                        version.min(1),
                        qh,
                        (),
                    ));
                }
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind::<wl_seat::WlSeat, _, _>(
                        name,
                        version.min(7),
                        qh,
                        (),
                    ));
                }
                "zwlr_layer_shell_v1" if state.layer_shell.is_none() => {
                    state.layer_shell =
                        Some(registry.bind::<zwlr_layer_shell_v1::ZwlrLayerShellV1, _, _>(
                            name,
                            version.min(4),
                            qh,
                            (),
                        ));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WaylandState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Pointer) {
                if state.pointer.is_none() {
                    state.pointer = Some(seat.get_pointer(qh, ()));
                }
            } else if let Some(ptr) = state.pointer.take() {
                ptr.release();
            }

            if caps.contains(wl_seat::Capability::Keyboard) {
                if state.keyboard.is_none() {
                    state.keyboard = Some(seat.get_keyboard(qh, ()));
                }
            } else if let Some(kb) = state.keyboard.take() {
                kb.release();
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _pointer: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface,
                surface_x,
                surface_y,
                ..
            } => {
                if let Some(active) = state.active.as_mut()
                    && active.wl_surface == surface
                {
                    let x = surface_x as f32;
                    let y = surface_y as f32;
                    active.pointer_inside = true;
                    active.pointer_pos = (x, y);
                    state.pending.push(PendingEvent::PointerMoved(x, y));
                }
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                if let Some(active) = state.active.as_mut()
                    && active.pointer_inside
                {
                    let x = surface_x as f32;
                    let y = surface_y as f32;
                    active.pointer_pos = (x, y);
                    state.pending.push(PendingEvent::PointerMoved(x, y));
                }
            }
            wl_pointer::Event::Leave { surface, .. } => {
                if let Some(active) = state.active.as_mut()
                    && active.wl_surface == surface
                {
                    active.pointer_inside = false;
                    state.pending.push(PendingEvent::PointerExited);
                }
            }
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(btn_state),
                ..
            } if state.active.as_ref().is_some_and(|a| a.pointer_inside) => {
                let pressed = btn_state == wl_pointer::ButtonState::Pressed;
                if button == BTN_LEFT {
                    state.pending.push(PendingEvent::PointerButton {
                        pressed,
                        right_click: false,
                    });
                } else if button == BTN_RIGHT && pressed {
                    state.pending.push(PendingEvent::PointerButton {
                        pressed: true,
                        right_click: true,
                    });
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _keyboard: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // Safety: never log which keys the user presses.
        if let wl_keyboard::Event::Key {
            key,
            state: WEnum::Value(wl_keyboard::KeyState::Pressed),
            ..
        } = event
            && key == KEY_ESC
            && state.active.is_some()
        {
            state.pending.push(PendingEvent::EscapePressed);
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        layer_surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer_surface.ack_configure(serial);
                if let Some(active) = state.active.as_mut() {
                    active.configured = true;
                    if width > 0 {
                        active.width = width;
                    }
                    if height > 0 {
                        active.height = height;
                    }
                    state.pending.push(PendingEvent::Configured {
                        width: active.width,
                        height: active.height,
                    });
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                state.pending.push(PendingEvent::SurfaceClosed);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, usize> for WaylandState {
    fn event(
        state: &mut Self,
        _buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        slot_idx: &usize,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event
            && let Some(active) = state.active.as_mut()
        {
            active.shm.mark_released(*slot_idx);
        }
    }
}

delegate_noop!(WaylandState: ignore wl_compositor::WlCompositor);
delegate_noop!(WaylandState: ignore wl_surface::WlSurface);
delegate_noop!(WaylandState: ignore wl_shm::WlShm);
delegate_noop!(WaylandState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(WaylandState: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);

// ---------------------------------------------------------------------------
// Main Linux Wayland Event Loop
// ---------------------------------------------------------------------------

/// Desired visibility and initial session mode for the layer surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DesiredOpen {
    Closed,
    /// Summoned via `--toggle` / `"toggle"` / `"open"` / `--open-now` (`MenuMode::Toggle`).
    Toggle,
    /// Summoned via `"press"` from `omniput-inputd` (`MenuMode::Pending` hybrid hold/toggle).
    Hybrid,
}

/// Runs the native Linux Wayland `zwlr_layer_surface_v1` overlay loop.
pub fn run(ipc_override: Option<IpcEndpoint>, open_now: bool) {
    let conn = Connection::connect_to_env().expect("failed to connect to Wayland display");
    let mut event_queue: EventQueue<WaylandState> = conn.new_event_queue();
    let qh = event_queue.handle();
    let mut state = WaylandState::new();

    conn.display().get_registry(&qh, ());
    event_queue
        .roundtrip(&mut state)
        .expect("Wayland initial roundtrip failed");
    // Second roundtrip to receive wl_seat capabilities.
    event_queue
        .roundtrip(&mut state)
        .expect("Wayland seat capabilities roundtrip failed");

    if state.layer_shell.is_none() {
        eprintln!("omniput-overlay: compositor does not advertise zwlr_layer_shell_v1");
        std::process::exit(1);
    }

    let geom = RadialGeometry::default();
    let surface_size = geom.window_size.round() as u32;

    let sw_window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    sw_window.set_size(PhysicalSize::new(surface_size, surface_size));
    slint::platform::set_platform(Box::new(WaylandPlatform::new(Rc::clone(&sw_window))))
        .expect("failed to install Slint Wayland software platform");

    let ui = RadialOverlay::new().expect("failed to create RadialOverlay");
    let controller = Rc::new(RefCell::new(OverlayController::new(ipc_override.clone())));

    // Track whether the Slint callbacks or control socket want the layer surface
    // open (and in which initial mode) or closed.
    let desired_open = Rc::new(RefCell::new(if open_now {
        DesiredOpen::Toggle
    } else {
        DesiredOpen::Closed
    }));

    {
        let ctrl = Rc::clone(&controller);
        let weak = ui.as_weak();
        ui.on_pointer_moved(move |dx, dy| {
            let Some(w) = weak.upgrade() else {
                return;
            };
            let mut c = ctrl.borrow_mut();
            c.on_pointer_moved(dx, dy);
            c.sync_ui(&w);
        });
    }

    {
        let ctrl = Rc::clone(&controller);
        let weak = ui.as_weak();
        let desired = Rc::clone(&desired_open);
        ui.on_pointer_clicked(move |dx, dy| {
            let Some(w) = weak.upgrade() else {
                return;
            };
            let mut c = ctrl.borrow_mut();
            let geom = c.geom;
            let outcome = c
                .session
                .as_mut()
                .map(|s| s.on_click(dx, dy, &geom))
                .unwrap_or(SessionOutcome::Cancel);
            match outcome {
                SessionOutcome::StayOpen => c.sync_ui(&w),
                SessionOutcome::Confirm(idx) => {
                    let action = c
                        .session
                        .as_ref()
                        .and_then(|s| s.items.get(idx))
                        .map(|item| item.action.clone());
                    c.session = None;
                    c.opened_at = None;
                    *desired.borrow_mut() = DesiredOpen::Closed;
                    if let Some(action) = action {
                        ipc::execute_action(c.ipc_override.clone(), action);
                    }
                }
                SessionOutcome::Cancel => {
                    c.session = None;
                    c.opened_at = None;
                    *desired.borrow_mut() = DesiredOpen::Closed;
                }
            }
        });
    }

    {
        let ctrl = Rc::clone(&controller);
        let desired = Rc::clone(&desired_open);
        ui.on_cancel_requested(move || {
            let mut c = ctrl.borrow_mut();
            c.session = None;
            c.opened_at = None;
            *desired.borrow_mut() = DesiredOpen::Closed;
        });
    }

    {
        let desired = Rc::clone(&desired_open);
        ui.on_toggle_requested(move || {
            let mut d = desired.borrow_mut();
            *d = if *d == DesiredOpen::Closed {
                DesiredOpen::Toggle
            } else {
                DesiredOpen::Closed
            };
        });
    }

    let sock_path = toggle_socket_path();
    let toggle_server = ToggleServer::bind(sock_path.clone()).unwrap_or_else(|err| {
        eprintln!(
            "omniput-overlay: failed to bind control socket {}: {err}",
            sock_path.display()
        );
        std::process::exit(1);
    });

    let enabled_flag = Arc::new(AtomicBool::new(OverlayConfig::default().enabled));
    {
        let enabled = Arc::clone(&enabled_flag);
        let wake_sock = sock_path.clone();
        ipc::spawn_module_worker(ipc_override, move |cfg, _spec| {
            enabled.store(cfg.enabled, Ordering::Release);
            if !cfg.enabled {
                let _ = send_control_command(&wake_sock, "close");
            }
        });
    }

    let mut pixel_buf = vec![PremultipliedRgbaColor::default(); (surface_size * surface_size) as usize];
    let mut argb_bytes = vec![0u8; pixel_buf.len() * 4];

    loop {
        slint::platform::update_timers_and_animations();

        // 1. Handle control commands received over the local Unix socket.
        for cmd in toggle_server.try_accept_commands() {
            match cmd {
                ToggleCommand::Toggle => {
                    if enabled_flag.load(Ordering::Acquire) || state.active.is_some() {
                        let mut d = desired_open.borrow_mut();
                        *d = if *d == DesiredOpen::Closed {
                            DesiredOpen::Toggle
                        } else {
                            DesiredOpen::Closed
                        };
                    }
                }
                ToggleCommand::Open => {
                    if enabled_flag.load(Ordering::Acquire)
                        && *desired_open.borrow() == DesiredOpen::Closed
                    {
                        *desired_open.borrow_mut() = DesiredOpen::Toggle;
                    }
                }
                ToggleCommand::Close => {
                    *desired_open.borrow_mut() = DesiredOpen::Closed;
                }
                ToggleCommand::Press => {
                    if *desired_open.borrow() != DesiredOpen::Closed || state.active.is_some() {
                        *desired_open.borrow_mut() = DesiredOpen::Closed;
                    } else if enabled_flag.load(Ordering::Acquire) {
                        *desired_open.borrow_mut() = DesiredOpen::Hybrid;
                    }
                }
                ToggleCommand::Release => {
                    let result = controller.borrow_mut().on_hotkey_released();
                    if let Some((outcome, action)) = result {
                        match outcome {
                            SessionOutcome::StayOpen => {
                                controller.borrow().sync_ui(&ui);
                                sw_window.request_redraw();
                            }
                            SessionOutcome::Confirm(_) => {
                                *desired_open.borrow_mut() = DesiredOpen::Closed;
                                if let Some(action) = action {
                                    let ipc_ov = controller.borrow().ipc_override.clone();
                                    ipc::execute_action(ipc_ov, action);
                                }
                            }
                            SessionOutcome::Cancel => {
                                *desired_open.borrow_mut() = DesiredOpen::Closed;
                            }
                        }
                    }
                }
            }

            // Reconcile immediately after each command so a rapid Press+Release
            // pair arriving in the same poll batch initializes the Pending
            // session before Release transitions it to Toggle.
            reconcile_surface_state(
                &mut state,
                &qh,
                &sw_window,
                &ui,
                &controller,
                *desired_open.borrow(),
                surface_size,
                &mut pixel_buf,
            );
        }

        // 2. Apply open/close transitions requested by CLI, socket, or Slint callbacks.
        reconcile_surface_state(
            &mut state,
            &qh,
            &sw_window,
            &ui,
            &controller,
            *desired_open.borrow(),
            surface_size,
            &mut pixel_buf,
        );

        // 3. Process queued Wayland events into Slint and overlay state.
        let pending = std::mem::take(&mut state.pending);
        for ev in pending {
            match ev {
                PendingEvent::Configured { width, height } => {
                    let w = width.max(1);
                    let h = height.max(1);
                    if pixel_buf.len() != (w * h) as usize {
                        pixel_buf.resize((w * h) as usize, PremultipliedRgbaColor::default());
                        argb_bytes.resize(pixel_buf.len() * 4, 0);
                        if let (Some(shm), Some(active)) =
                            (state.shm.as_ref(), state.active.as_mut())
                            && let Ok(new_ring) = ShmRing::new(shm, &qh, w, h)
                        {
                            let old_ring = std::mem::replace(&mut active.shm, new_ring);
                            old_ring.destroy();
                        }
                    }
                    sw_window.set_size(PhysicalSize::new(w, h));
                    sw_window.request_redraw();
                }
                PendingEvent::SurfaceClosed | PendingEvent::EscapePressed => {
                    let mut c = controller.borrow_mut();
                    c.session = None;
                    c.opened_at = None;
                    *desired_open.borrow_mut() = DesiredOpen::Closed;
                }
                PendingEvent::PointerMoved(x, y) => {
                    // Directly update the radial session on both wl_pointer::Enter
                    // and wl_pointer::Motion so Pending -> Hold transitions occur
                    // reliably even before the first Slint frame renders.
                    {
                        let mut c = controller.borrow_mut();
                        let half = c.geom.half();
                        c.on_pointer_moved(x - half, y - half);
                        c.sync_ui(&ui);
                    }
                    sw_window.dispatch_event(WindowEvent::PointerMoved {
                        position: LogicalPosition::new(x, y),
                    });
                }
                PendingEvent::PointerExited => {
                    sw_window.dispatch_event(WindowEvent::PointerExited);
                }
                PendingEvent::PointerButton {
                    pressed,
                    right_click,
                } => {
                    if right_click {
                        let mut c = controller.borrow_mut();
                        c.session = None;
                        c.opened_at = None;
                        *desired_open.borrow_mut() = DesiredOpen::Closed;
                    } else if let Some(active) = state.active.as_ref() {
                        let pos = LogicalPosition::new(active.pointer_pos.0, active.pointer_pos.1);
                        let event = if pressed {
                            WindowEvent::PointerPressed {
                                position: pos,
                                button: PointerEventButton::Left,
                            }
                        } else {
                            WindowEvent::PointerReleased {
                                position: pos,
                                button: PointerEventButton::Left,
                            }
                        };
                        sw_window.dispatch_event(event);
                    }
                }
            }
        }

        // Reconcile again in case a pointer click or Esc closed the overlay.
        reconcile_surface_state(
            &mut state,
            &qh,
            &sw_window,
            &ui,
            &controller,
            *desired_open.borrow(),
            surface_size,
            &mut pixel_buf,
        );

        // 4. Render Slint software buffer into wl_shm if open and configured.
        if let Some(active) = state.active.as_mut()
            && active.configured
        {
            let stride_px = active.width as usize;
            let mut rendered = false;
            sw_window.draw_if_needed(|renderer| {
                renderer.render(&mut pixel_buf, stride_px);
                rendered = true;
            });
            if rendered {
                premultiplied_to_argb8888_bytes(&pixel_buf, &mut argb_bytes);
                if let Err(err) = active.shm.present(&active.wl_surface, &argb_bytes) {
                    eprintln!("omniput-overlay: failed to present wl_shm frame: {err}");
                }
            }
        }

        // 5. Flush outgoing Wayland requests and sleep in poll() until either
        //    the Wayland socket or the --toggle Unix listener becomes readable.
        if let Err(err) = event_queue.flush() {
            eprintln!("omniput-overlay: Wayland flush error: {err}");
            break;
        }

        if let Err(err) = poll_wayland_and_toggle(&mut event_queue, &mut state, &toggle_server) {
            eprintln!("omniput-overlay: Wayland event loop error: {err}");
            break;
        }
    }

    state.close_surface();
    let _ = event_queue.flush();
}

#[allow(clippy::too_many_arguments)]
fn reconcile_surface_state(
    state: &mut WaylandState,
    qh: &QueueHandle<WaylandState>,
    sw_window: &Rc<MinimalSoftwareWindow>,
    ui: &RadialOverlay,
    controller: &Rc<RefCell<OverlayController>>,
    desired: DesiredOpen,
    surface_size: u32,
    pixel_buf: &mut [PremultipliedRgbaColor],
) {
    let want_open = desired != DesiredOpen::Closed;
    if want_open && state.active.is_none() {
        let mut c = controller.borrow_mut();
        let items = ipc::load_menu_items(c.ipc_override.as_ref());
        let half = (surface_size / 2) as i32;
        let session = match desired {
            DesiredOpen::Hybrid => RadialSession::open(items, (half, half)),
            DesiredOpen::Toggle | DesiredOpen::Closed => {
                RadialSession::open_toggle(items, (half, half))
            }
        };
        c.session = Some(session);
        c.opened_at = Some(Instant::now());
        c.sync_ui(ui);
        drop(c);

        if let Err(err) = state.open_surface(qh, surface_size) {
            eprintln!("omniput-overlay: failed to open Wayland layer surface: {err}");
            let mut c = controller.borrow_mut();
            c.session = None;
            c.opened_at = None;
            return;
        }
        pixel_buf.fill(PremultipliedRgbaColor::default());
        let _ = ui.show();
        sw_window.request_redraw();
    } else if !want_open && state.active.is_some() {
        let _ = ui.hide();
        state.close_surface();
        let mut c = controller.borrow_mut();
        c.session = None;
        c.opened_at = None;
    }
}

fn poll_wayland_and_toggle(
    event_queue: &mut EventQueue<WaylandState>,
    state: &mut WaylandState,
    toggle_server: &ToggleServer,
) -> Result<(), String> {
    event_queue
        .dispatch_pending(state)
        .map_err(|err| format!("dispatch_pending failed: {err}"))?;
    if !state.pending.is_empty() {
        return Ok(());
    }

    event_queue
        .flush()
        .map_err(|err| format!("flush failed: {err}"))?;

    let timeout = slint::platform::duration_until_next_timer_update()
        .and_then(|d| Timespec::try_from(d).ok());

    if let Some(guard) = event_queue.prepare_read() {
        let wl_fd = guard.connection_fd();
        let toggle_fd = toggle_server.as_fd();
        let mut fds = [
            PollFd::new(&wl_fd, PollFlags::IN | PollFlags::ERR),
            PollFd::new(&toggle_fd, PollFlags::IN),
        ];

        loop {
            match rustix::event::poll(&mut fds, timeout.as_ref()) {
                Ok(_) => break,
                Err(rustix::io::Errno::INTR) => continue,
                Err(err) => {
                    drop(guard);
                    return Err(format!("poll failed: {err}"));
                }
            }
        }

        let wl_ready = fds[0]
            .revents()
            .intersects(PollFlags::IN | PollFlags::ERR | PollFlags::HUP);
        if wl_ready {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(io_err))
                    if io_err.kind() == io::ErrorKind::WouldBlock => {}
                Err(err) => return Err(format!("Wayland read failed: {err}")),
            }
            event_queue
                .dispatch_pending(state)
                .map_err(|err| format!("dispatch_pending failed: {err}"))?;
        } else {
            drop(guard);
        }
    } else {
        event_queue
            .dispatch_pending(state)
            .map_err(|err| format!("dispatch_pending failed: {err}"))?;
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn parse_hyprland_cursorpos_supports_json_and_text() {
        assert_eq!(
            parse_hyprland_cursorpos(r#"{"x": 960, "y": 540}"#),
            Some((960, 540))
        );
        assert_eq!(
            parse_hyprland_cursorpos(r#"{"x": 123.6, "y": -45.2}"#),
            Some((124, -45))
        );
        assert_eq!(parse_hyprland_cursorpos("1280, 720\n"), Some((1280, 720)));
        assert_eq!(parse_hyprland_cursorpos(""), None);
        assert_eq!(parse_hyprland_cursorpos("invalid"), None);
    }

    #[test]
    fn parse_hyprland_monitors_and_compute_clamped_margins() {
        let json = r#"[
            {
                "id": 0,
                "name": "DP-1",
                "x": 0,
                "y": 0,
                "width": 3840,
                "height": 2160,
                "scale": 2.0,
                "transform": 0,
                "reserved": [0, 32, 0, 0],
                "focused": false
            },
            {
                "id": 1,
                "name": "DP-2",
                "x": 1920,
                "y": 0,
                "width": 2560,
                "height": 1440,
                "scale": 1.0,
                "transform": 0,
                "reserved": [0, 40, 0, 0],
                "focused": true
            }
        ]"#;

        let monitors = parse_hyprland_monitors(json).expect("valid j/monitors json");
        assert_eq!(monitors.len(), 2);
        assert_eq!(monitors[0].logical_size(), (1920, 1080));
        assert_eq!(monitors[1].logical_size(), (2560, 1440));

        // Cursor near top-left of DP-1 (below 32px top bar): clamped to (0, 32).
        assert_eq!(
            compute_layer_margins((50, 50), &monitors, 360),
            Some((0, 32))
        );

        // Cursor centered on DP-2 (global x=3200 -> local x=1280, y=720):
        // origin = (1280 - 180, 720 - 180) = (1100, 540).
        assert_eq!(
            compute_layer_margins((3200, 720), &monitors, 360),
            Some((1100, 540))
        );

        // Cursor near bottom-right of DP-2: clamped to (2560 - 360, 1440 - 360).
        assert_eq!(
            compute_layer_margins((1920 + 2550, 1430), &monitors, 360),
            Some((2200, 1080))
        );
    }

    #[test]
    fn premultiplied_to_argb8888_bytes_matches_wayland_format() {
        let pixels = [
            PremultipliedRgbaColor {
                alpha: 0x00,
                red: 0x00,
                green: 0x00,
                blue: 0x00,
            },
            PremultipliedRgbaColor {
                alpha: 0x80,
                red: 0x10,
                green: 0x20,
                blue: 0x40,
            },
            PremultipliedRgbaColor {
                alpha: 0xff,
                red: 0xaa,
                green: 0xbb,
                blue: 0xcc,
            },
        ];
        let mut out = vec![0u8; pixels.len() * 4];
        premultiplied_to_argb8888_bytes(&pixels, &mut out);

        let expected0 = 0x0000_0000u32.to_ne_bytes();
        let expected1 = 0x8010_2040u32.to_ne_bytes();
        let expected2 = 0xffaa_bbccu32.to_ne_bytes();

        assert_eq!(&out[0..4], &expected0);
        assert_eq!(&out[4..8], &expected1);
        assert_eq!(&out[8..12], &expected2);
    }

    #[test]
    fn toggle_socket_round_trip() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = env::temp_dir().join(format!(
            "omniput-overlay-test-{}-{stamp}.sock",
            std::process::id()
        ));

        let server = ToggleServer::bind(path.clone()).expect("bind temp toggle socket");
        send_control_command(&path, "toggle").expect("send toggle command");
        send_control_command(&path, "press").expect("send press command");
        send_control_command(&path, "release").expect("send release command");
        send_control_command(&path, "close").expect("send close command");

        let cmds = server.try_accept_commands();
        assert_eq!(
            cmds,
            vec![
                ToggleCommand::Toggle,
                ToggleCommand::Press,
                ToggleCommand::Release,
                ToggleCommand::Close,
            ]
        );

        drop(server);
        assert!(!path.exists(), "socket file should be removed on drop");
    }

    #[test]
    fn hybrid_session_flow_confirms_wedge_or_transitions_to_toggle() {
        use crate::radial::{MenuItem, MenuMode, RadialAction};

        let sample_items = || {
            vec![
                MenuItem {
                    label: "Home".to_string(),
                    subtitle: String::new(),
                    action: RadialAction::ReturnHome,
                },
                MenuItem {
                    label: "Peer A".to_string(),
                    subtitle: String::new(),
                    action: RadialAction::GoToPeer("peer-a".to_string()),
                },
                MenuItem {
                    label: "Peer B".to_string(),
                    subtitle: String::new(),
                    action: RadialAction::GoToPeer("peer-b".to_string()),
                },
                MenuItem {
                    label: "Peer C".to_string(),
                    subtitle: String::new(),
                    action: RadialAction::GoToPeer("peer-c".to_string()),
                },
            ]
        };

        // 1. Hold-to-select: open() -> move onto right wedge (index 1) -> release confirms index 1.
        let mut ctrl = OverlayController::new(None);
        ctrl.session = Some(RadialSession::open(sample_items(), (180, 180)));
        assert_eq!(ctrl.session.as_ref().unwrap().mode, MenuMode::Pending);

        ctrl.on_pointer_moved(100.0, 0.0);
        assert_eq!(ctrl.session.as_ref().unwrap().mode, MenuMode::Hold);
        assert_eq!(ctrl.session.as_ref().unwrap().selected, Some(1));

        let res = ctrl.on_hotkey_released();
        assert_eq!(
            res,
            Some((
                SessionOutcome::Confirm(1),
                Some(RadialAction::GoToPeer("peer-a".to_string()))
            ))
        );
        assert!(ctrl.session.is_none());

        // 2. Tap-to-toggle: open() -> release inside center transitions to Toggle and stays open.
        let mut ctrl2 = OverlayController::new(None);
        ctrl2.session = Some(RadialSession::open(sample_items(), (180, 180)));
        ctrl2.on_pointer_moved(10.0, -5.0);
        assert_eq!(ctrl2.session.as_ref().unwrap().mode, MenuMode::Pending);

        let res2 = ctrl2.on_hotkey_released();
        assert_eq!(res2, Some((SessionOutcome::StayOpen, None)));
        assert_eq!(ctrl2.session.as_ref().unwrap().mode, MenuMode::Toggle);

        // 3. Hold then return to center: open() -> move onto wedge -> move back to center -> release cancels.
        let mut ctrl3 = OverlayController::new(None);
        ctrl3.session = Some(RadialSession::open(sample_items(), (180, 180)));
        ctrl3.on_pointer_moved(0.0, -100.0);
        assert_eq!(ctrl3.session.as_ref().unwrap().mode, MenuMode::Hold);
        ctrl3.on_pointer_moved(0.0, 0.0);
        assert_eq!(ctrl3.session.as_ref().unwrap().selected, None);

        let res3 = ctrl3.on_hotkey_released();
        assert_eq!(res3, Some((SessionOutcome::Cancel, None)));
        assert!(ctrl3.session.is_none());
    }
}
