//! Native Linux Wayland overlay engine using `zwlr_layer_surface_v1` and
//! Slint's `MinimalSoftwareWindow` over safe `wl_shm` (`memfd`) buffers.
//!
//! Zero `unsafe` code: pixel buffers are written into anonymous `memfd` files
//! via standard `Seek` + `Write` calls and shared with the compositor through
//! `wl_shm::create_pool`.
//!
//! Manages two independent layer surfaces in a single event loop:
//! - **Popup surface**: `Layer::Overlay`, `KeyboardInteractivity::Exclusive`,
//!   cursor-positioned (Hyprland) or centered (other wlroots compositors),
//!   switching seamlessly between `RadialOverlay` and `GridOverlay`.
//! - **Pinned HUD surface**: `Layer::Top`, `KeyboardInteractivity::None`
//!   (never steals keyboard focus), `exclusive_zone(0)`, anchored to the
//!   configured screen edge/corner with margin.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::env;
use std::fs::{self, Permissions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use memfd::{Memfd, MemfdOptions};
use omniput_ipc::IpcEndpoint;
use rustix::event::{PollFd, PollFlags, Timespec};
use serde::Deserialize;
use slint::platform::software_renderer::{
    MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType,
};
use slint::platform::{Platform, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, PhysicalSize};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1::{self, Shape as CursorShape},
    wp_cursor_shape_manager_v1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{self, Layer},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity},
};

use crate::config::{OverlayConfig, OverlayStyle, PinnedAnchor};
use crate::grid::{
    GridLayout, clamp_rect_origin, clamp_top_left_origin, compute_grid_layout,
    compute_pinned_grid_layout, compute_pinned_origin,
};
use crate::radial::{RadialGeometry, RadialSession, SessionOutcome};
use crate::state::{self, PinnedPosition};
use crate::{GridOverlay, OverlayController, RadialOverlay, ipc, sync_grid_ui};

const HYPRLAND_IPC_TIMEOUT: Duration = Duration::from_millis(200);
const TOGGLE_IO_TIMEOUT: Duration = Duration::from_millis(50);
const POPUP_LAYER_NAMESPACE: &str = "omniput-overlay";
const PINNED_LAYER_NAMESPACE: &str = "omniput-overlay-pinned";
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const KEY_ESC: u32 = 1;
const DRAG_THRESHOLD_PX: f32 = 4.0;
const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(400);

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

/// Returns the monitor's usable work area `(left, top, right, bottom)` in
/// monitor-local logical pixels, accounting for `reserved` bar insets.
fn monitor_work_area_local(mon: &HyprlandMonitor) -> (i32, i32, i32, i32) {
    let (lw, lh) = mon.logical_size();
    let left_res = mon.reserved[0].max(0);
    let top_res = mon.reserved[1].max(0);
    let right_res = mon.reserved[2].max(0);
    let bottom_res = mon.reserved[3].max(0);
    (
        left_res,
        top_res,
        (lw - right_res).max(left_res),
        (lh - bottom_res).max(top_res),
    )
}

/// Computes `(left_margin, top_margin)` in monitor-local logical pixels for a
/// rectangular `width x height` layer surface anchored to `TOP | LEFT`,
/// centered on `cursor` and clamped inside the monitor's usable work area.
pub fn compute_layer_margins_rect(
    cursor: (i32, i32),
    monitors: &[HyprlandMonitor],
    width: i32,
    height: i32,
) -> Option<(i32, i32)> {
    let mon = monitors
        .iter()
        .find(|m| m.contains(cursor.0, cursor.1))
        .or_else(|| monitors.iter().find(|m| m.focused))
        .or_else(|| monitors.first())?;

    let local_cursor = (cursor.0 - mon.x, cursor.1 - mon.y);
    let work_area = monitor_work_area_local(mon);
    Some(clamp_rect_origin(local_cursor, width, height, work_area))
}

/// Computes `(left_margin, top_margin)` for a square `size x size` layer surface.
#[cfg(test)]
pub fn compute_layer_margins(
    cursor: (i32, i32),
    monitors: &[HyprlandMonitor],
    size: i32,
) -> Option<(i32, i32)> {
    compute_layer_margins_rect(cursor, monitors, size, size)
}

/// Maps a [`PinnedAnchor`] and logical margin to `(Anchor, (top, right, bottom, left))`
/// for `zwlr_layer_surface_v1`.
#[cfg(test)]
pub fn pinned_layer_anchor_and_margins(
    anchor: PinnedAnchor,
    margin: u32,
) -> (Anchor, (i32, i32, i32, i32)) {
    let m = i32::try_from(margin).unwrap_or(0);
    match anchor {
        PinnedAnchor::TopLeft => (Anchor::Top | Anchor::Left, (m, 0, 0, m)),
        PinnedAnchor::TopRight => (Anchor::Top | Anchor::Right, (m, m, 0, 0)),
        PinnedAnchor::BottomLeft => (Anchor::Bottom | Anchor::Left, (0, 0, m, m)),
        PinnedAnchor::BottomRight => (Anchor::Bottom | Anchor::Right, (0, m, m, 0)),
        PinnedAnchor::Top => (Anchor::Top, (m, 0, 0, 0)),
        PinnedAnchor::Bottom => (Anchor::Bottom, (0, 0, m, 0)),
        PinnedAnchor::Left => (Anchor::Left, (0, 0, 0, m)),
        PinnedAnchor::Right => (Anchor::Right, (0, m, 0, 0)),
    }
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
/// returning `(left_margin, top_margin)` for a `width x height` layer surface.
fn query_hyprland_margins(width: i32, height: i32) -> Option<(i32, i32)> {
    let socket = hyprland_socket_path()?;
    let cursor_raw = hyprland_request(&socket, "j/cursorpos")?;
    let cursor = parse_hyprland_cursorpos(&cursor_raw)?;
    let monitors_raw = hyprland_request(&socket, "j/monitors")?;
    let monitors = parse_hyprland_monitors(&monitors_raw)?;
    compute_layer_margins_rect(cursor, &monitors, width, height)
}

/// Queries Hyprland for the focused monitor's usable work area in
/// monitor-local logical pixels `(left, top, right, bottom)`.
fn query_hyprland_focused_work_area() -> Option<(i32, i32, i32, i32)> {
    let socket = hyprland_socket_path()?;
    let monitors_raw = hyprland_request(&socket, "j/monitors")?;
    let monitors = parse_hyprland_monitors(&monitors_raw)?;
    let mon = monitors
        .iter()
        .find(|m| m.focused)
        .or_else(|| monitors.first())?;
    Some(monitor_work_area_local(mon))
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
// Local Unix Control Socket (--toggle & internal wakeups)
// ---------------------------------------------------------------------------

/// Command received over the local overlay control Unix socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToggleCommand {
    Toggle,
    Open,
    Close,
    Press,
    Release,
    Reload,
    Refresh,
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

/// Sends a control command (`"toggle"`, `"open"`, `"close"`, `"press"`,
/// `"release"`, `"reload"`, or `"refresh"`) to `socket_path`.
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
                            "reload" => cmds.push(ToggleCommand::Reload),
                            "refresh" => cmds.push(ToggleCommand::Refresh),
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
// Slint Custom Platform (Multi-Window MinimalSoftwareWindow)
// ---------------------------------------------------------------------------

struct WaylandPlatform {
    windows: RefCell<VecDeque<Rc<MinimalSoftwareWindow>>>,
    start_time: Instant,
}

impl WaylandPlatform {
    fn new(windows: Vec<Rc<MinimalSoftwareWindow>>) -> Self {
        Self {
            windows: RefCell::new(VecDeque::from(windows)),
            start_time: Instant::now(),
        }
    }
}

impl Platform for WaylandPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        self.windows
            .borrow_mut()
            .pop_front()
            .map(|w| w as Rc<dyn WindowAdapter>)
            .ok_or_else(|| {
                slint::PlatformError::Other("WaylandPlatform window queue exhausted".into())
            })
    }

    fn duration_since_start(&self) -> Duration {
        self.start_time.elapsed()
    }
}

// ---------------------------------------------------------------------------
// Double-Buffered Safe wl_shm Pool
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SurfaceKind {
    Popup,
    Pinned,
}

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
        kind: SurfaceKind,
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
            let buffer = pool.create_buffer(
                0,
                w,
                h,
                stride,
                wl_shm::Format::Argb8888,
                qh,
                (kind, idx),
            );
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
// Wayland Layer-Shell State & Dispatch (Popup + Pinned)
// ---------------------------------------------------------------------------

enum PendingEvent {
    Configured {
        kind: SurfaceKind,
        width: u32,
        height: u32,
    },
    SurfaceClosed(SurfaceKind),
    PointerMoved {
        kind: SurfaceKind,
        x: f32,
        y: f32,
    },
    PointerExited(SurfaceKind),
    PointerButton {
        kind: SurfaceKind,
        pressed: bool,
        right_click: bool,
    },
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
    pixel_buf: Vec<PremultipliedRgbaColor>,
    argb_bytes: Vec<u8>,
}

impl ActiveSurface {
    fn ensure_buffer_size(
        &mut self,
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<WaylandState>,
        kind: SurfaceKind,
        width: u32,
        height: u32,
    ) {
        let w = width.max(1);
        let h = height.max(1);
        self.width = w;
        self.height = h;
        let expected_len = (w * h) as usize;
        if self.pixel_buf.len() != expected_len {
            self.pixel_buf
                .resize(expected_len, PremultipliedRgbaColor::default());
            self.argb_bytes.resize(expected_len * 4, 0);
            if let Ok(new_ring) = ShmRing::new(shm, qh, kind, w, h) {
                let old_ring = std::mem::replace(&mut self.shm, new_ring);
                old_ring.destroy();
            }
        }
    }

    fn render_and_present(&mut self, sw_window: &Rc<MinimalSoftwareWindow>) {
        if !self.configured {
            return;
        }
        let stride_px = self.width as usize;
        let mut rendered = false;
        sw_window.draw_if_needed(|renderer| {
            renderer.render(&mut self.pixel_buf, stride_px);
            rendered = true;
        });
        if rendered {
            premultiplied_to_argb8888_bytes(&self.pixel_buf, &mut self.argb_bytes);
            if let Err(err) = self.shm.present(&self.wl_surface, &self.argb_bytes) {
                eprintln!("omniput-overlay: failed to present wl_shm frame: {err}");
            }
        }
    }

    fn destroy(self) {
        self.layer_surface.destroy();
        self.wl_surface.destroy();
        self.shm.destroy();
    }
}

/// Tracks an active drag of the Wayland pinned HUD `wl_subsurface` inside its
/// fixed fullscreen parent layer surface.
///
/// Because the parent surface never moves, `wl_pointer::Motion` coordinates
/// `(sx, sy)` are fixed monitor-local coordinates — yielding exact 1:1 tracking
/// with zero coordinate feedback, zero IPC, and zero slipping.
#[derive(Debug, Clone, Copy, PartialEq)]
struct PinnedDragSession {
    start_origin: (i32, i32),
    current_origin: (i32, i32),
    start_parent_cursor: (f32, f32),
    work_area: (i32, i32, i32, i32),
    surface_size: (i32, i32),
    moved_past_threshold: bool,
}

impl PinnedDragSession {
    fn new(
        start_parent_cursor: (f32, f32),
        start_origin: (i32, i32),
        work_area: (i32, i32, i32, i32),
        surface_size: (i32, i32),
    ) -> Self {
        Self {
            start_origin,
            current_origin: start_origin,
            start_parent_cursor,
            work_area,
            surface_size,
            moved_past_threshold: false,
        }
    }

    fn step_parent_motion(&mut self, parent_x: f32, parent_y: f32) -> Option<(i32, i32)> {
        let dx = parent_x - self.start_parent_cursor.0;
        let dy = parent_y - self.start_parent_cursor.1;
        if !self.moved_past_threshold {
            if dx.abs() < DRAG_THRESHOLD_PX && dy.abs() < DRAG_THRESHOLD_PX {
                return None;
            }
            self.moved_past_threshold = true;
        }
        let raw = (
            self.start_origin.0 + dx.round() as i32,
            self.start_origin.1 + dy.round() as i32,
        );
        let clamped =
            clamp_top_left_origin(raw, self.surface_size.0, self.surface_size.1, self.work_area);
        if clamped != self.current_origin {
            self.current_origin = clamped;
            Some(clamped)
        } else {
            None
        }
    }
}

/// Persistent pinned HUD hosted as a `wl_subsurface` inside a fixed fullscreen
/// transparent `zwlr_layer_surface_v1` (1x1 transparent `wl_shm` buffer scaled
/// via `wp_viewporter`).
///
/// The parent surface's `input_region` is restricted to the HUD rectangle so
/// clicks outside the HUD pass straight through, while the child subsurface has
/// an empty `input_region`. Because the parent surface never moves, pointer
/// coordinates remain fixed monitor-local coordinates during drag.
struct PinnedSubsurfaceHost {
    parent_surface: wl_surface::WlSurface,
    layer_surface: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    parent_viewport: wp_viewport::WpViewport,
    _parent_memfd: Memfd,
    parent_buffer: wl_buffer::WlBuffer,
    child_surface: wl_surface::WlSurface,
    subsurface: wl_subsurface::WlSubsurface,
    shm: ShmRing,
    configured: bool,
    output_width: u32,
    output_height: u32,
    hud_width: u32,
    hud_height: u32,
    hud_x: i32,
    hud_y: i32,
    anchor: PinnedAnchor,
    margin: u32,
    saved_pos: Option<PinnedPosition>,
    pointer_inside: bool,
    /// Pointer position in fixed parent (monitor-local) coordinates.
    parent_pointer_pos: (f32, f32),
    /// Pointer position in HUD-local coordinates for Slint.
    hud_pointer_pos: (f32, f32),
    pixel_buf: Vec<PremultipliedRgbaColor>,
    argb_bytes: Vec<u8>,
}

impl PinnedSubsurfaceHost {
    fn work_area(&self) -> (i32, i32, i32, i32) {
        query_hyprland_focused_work_area()
            .unwrap_or((0, 0, self.output_width as i32, self.output_height as i32))
    }

    fn resolve_origin(&self) -> (i32, i32) {
        let wa = self.work_area();
        let w = self.hud_width as i32;
        let h = self.hud_height as i32;
        if let Some(pos) = self.saved_pos {
            clamp_top_left_origin((pos.x, pos.y), w, h, wa)
        } else {
            compute_pinned_origin(wa, w, h, self.anchor, self.margin as i32)
        }
    }

    fn apply_input_region(
        &self,
        compositor: &wl_compositor::WlCompositor,
        qh: &QueueHandle<WaylandState>,
    ) {
        let region = compositor.create_region(qh, ());
        region.add(
            self.hud_x,
            self.hud_y,
            self.hud_width as i32,
            self.hud_height as i32,
        );
        self.parent_surface.set_input_region(Some(&region));
        region.destroy();
    }

    fn ensure_hud_buffer_size(
        &mut self,
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<WaylandState>,
        width: u32,
        height: u32,
    ) {
        let w = width.max(1);
        let h = height.max(1);
        self.hud_width = w;
        self.hud_height = h;
        let expected_len = (w * h) as usize;
        if self.pixel_buf.len() != expected_len {
            self.pixel_buf
                .resize(expected_len, PremultipliedRgbaColor::default());
            self.argb_bytes.resize(expected_len * 4, 0);
            if let Ok(new_ring) = ShmRing::new(shm, qh, SurfaceKind::Pinned, w, h) {
                let old_ring = std::mem::replace(&mut self.shm, new_ring);
                old_ring.destroy();
            }
        }
    }

    fn render_and_present(&mut self, sw_window: &Rc<MinimalSoftwareWindow>) {
        if !self.configured {
            return;
        }
        let stride_px = self.hud_width as usize;
        let mut rendered = false;
        sw_window.draw_if_needed(|renderer| {
            renderer.render(&mut self.pixel_buf, stride_px);
            rendered = true;
        });
        if rendered {
            premultiplied_to_argb8888_bytes(&self.pixel_buf, &mut self.argb_bytes);
            if let Err(err) = self.shm.present(&self.child_surface, &self.argb_bytes) {
                eprintln!("omniput-overlay: failed to present pinned wl_shm frame: {err}");
            } else {
                self.parent_surface.commit();
            }
        }
    }

    fn destroy(self) {
        self.subsurface.destroy();
        self.child_surface.destroy();
        self.shm.destroy();
        self.parent_viewport.destroy();
        self.layer_surface.destroy();
        self.parent_surface.destroy();
        self.parent_buffer.destroy();
    }
}

struct WaylandState {
    compositor: Option<wl_compositor::WlCompositor>,
    subcompositor: Option<wl_subcompositor::WlSubcompositor>,
    viewporter: Option<wp_viewporter::WpViewporter>,
    shm: Option<wl_shm::WlShm>,
    seat: Option<wl_seat::WlSeat>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    cursor_shape_mgr: Option<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1>,
    pointer: Option<wl_pointer::WlPointer>,
    cursor_shape_device: Option<wp_cursor_shape_device_v1::WpCursorShapeDeviceV1>,
    pointer_enter_serial: Option<u32>,
    last_cursor_shape: Option<CursorShape>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    popup: Option<ActiveSurface>,
    pinned: Option<PinnedSubsurfaceHost>,
    pinned_drag: Option<PinnedDragSession>,
    pending: Vec<PendingEvent>,
}

impl WaylandState {
    fn new() -> Self {
        Self {
            compositor: None,
            subcompositor: None,
            viewporter: None,
            shm: None,
            seat: None,
            layer_shell: None,
            cursor_shape_mgr: None,
            pointer: None,
            cursor_shape_device: None,
            pointer_enter_serial: None,
            last_cursor_shape: None,
            keyboard: None,
            popup: None,
            pinned: None,
            pinned_drag: None,
            pending: Vec::new(),
        }
    }

    fn ensure_pointer_extensions(&mut self, qh: &QueueHandle<Self>) {
        let Some(ptr) = self.pointer.as_ref() else {
            return;
        };
        if self.cursor_shape_device.is_none()
            && let Some(mgr) = self.cursor_shape_mgr.as_ref()
        {
            self.cursor_shape_device = Some(mgr.get_pointer(ptr, qh, ()));
        }
    }

    fn set_cursor_shape(&mut self, shape: CursorShape) {
        if self.last_cursor_shape == Some(shape) {
            return;
        }
        if let (Some(dev), Some(serial)) =
            (self.cursor_shape_device.as_ref(), self.pointer_enter_serial)
        {
            dev.set_shape(serial, shape);
            self.last_cursor_shape = Some(shape);
        }
    }

    fn open_popup_surface(
        &mut self,
        qh: &QueueHandle<Self>,
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        if self.popup.is_some() {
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

        let w = width.max(1);
        let h = height.max(1);
        let wl_surface = compositor.create_surface(qh, ());
        let layer_surface = layer_shell.get_layer_surface(
            &wl_surface,
            None,
            Layer::Overlay,
            POPUP_LAYER_NAMESPACE.to_string(),
            qh,
            SurfaceKind::Popup,
        );

        layer_surface.set_size(w, h);
        layer_surface.set_exclusive_zone(-1);
        layer_surface.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);

        if let Some((left, top)) = query_hyprland_margins(w as i32, h as i32) {
            layer_surface.set_anchor(Anchor::Top | Anchor::Left);
            layer_surface.set_margin(top, 0, 0, left);
        } else {
            // Non-Hyprland fallback (e.g. Sway): center the layer surface.
            layer_surface.set_anchor(Anchor::empty());
            layer_surface.set_margin(0, 0, 0, 0);
        }

        // Initial bufferless commit required by zwlr_layer_surface_v1 before configure.
        wl_surface.commit();

        let ring = ShmRing::new(shm, qh, SurfaceKind::Popup, w, h)
            .map_err(|err| format!("failed to allocate popup wl_shm ring: {err}"))?;
        let pixel_len = (w * h) as usize;

        self.popup = Some(ActiveSurface {
            wl_surface,
            layer_surface,
            shm: ring,
            configured: false,
            width: w,
            height: h,
            pointer_inside: false,
            pointer_pos: (w as f32 * 0.5, h as f32 * 0.5),
            pixel_buf: vec![PremultipliedRgbaColor::default(); pixel_len],
            argb_bytes: vec![0u8; pixel_len * 4],
        });
        Ok(())
    }

    fn close_popup_surface(&mut self) {
        if let Some(active) = self.popup.take() {
            active.destroy();
        }
    }

    /// Opens a persistent pinned HUD hosted as a `wl_subsurface` inside a fixed
    /// fullscreen transparent `Layer::Top` surface (`KeyboardInteractivity::None`).
    fn open_pinned_surface(
        &mut self,
        qh: &QueueHandle<Self>,
        width: u32,
        height: u32,
        anchor: PinnedAnchor,
        margin: u32,
        saved_pos: Option<PinnedPosition>,
    ) -> Result<(), String> {
        self.close_pinned_surface();
        let compositor = self
            .compositor
            .as_ref()
            .ok_or("missing Wayland wl_compositor global")?;
        let subcompositor = self
            .subcompositor
            .as_ref()
            .ok_or("missing Wayland wl_subcompositor global")?;
        let viewporter = self
            .viewporter
            .as_ref()
            .ok_or("missing Wayland wp_viewporter global")?;
        let shm = self
            .shm
            .as_ref()
            .ok_or("missing Wayland wl_shm global")?;
        let layer_shell = self
            .layer_shell
            .as_ref()
            .ok_or("missing Wayland zwlr_layer_shell_v1 global")?;

        let w = width.max(1);
        let h = height.max(1);

        // 1x1 fully transparent ARGB8888 buffer (4 bytes) scaled via wp_viewporter.
        let parent_memfd = MemfdOptions::new()
            .create("omniput-overlay-pinned-parent")
            .map_err(|err| format!("failed to allocate parent memfd: {err}"))?;
        parent_memfd
            .as_file()
            .set_len(4)
            .map_err(|err| format!("failed to size parent memfd: {err}"))?;
        {
            let mut f = parent_memfd.as_file();
            f.write_all(&[0u8; 4])
                .map_err(|err| format!("failed to zero parent memfd: {err}"))?;
        }
        let parent_pool = shm.create_pool(parent_memfd.as_file().as_fd(), 4, qh, ());
        let parent_buffer = parent_pool.create_buffer(
            0,
            1,
            1,
            4,
            wl_shm::Format::Argb8888,
            qh,
            (SurfaceKind::Pinned, usize::MAX),
        );
        parent_pool.destroy();

        let parent_surface = compositor.create_surface(qh, ());
        let parent_viewport = viewporter.get_viewport(&parent_surface, qh, ());
        let layer_surface = layer_shell.get_layer_surface(
            &parent_surface,
            None,
            Layer::Top,
            PINNED_LAYER_NAMESPACE.to_string(),
            qh,
            SurfaceKind::Pinned,
        );

        layer_surface.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
        layer_surface.set_size(0, 0);
        layer_surface.set_exclusive_zone(-1);
        // Critical: pinned HUD must never steal keyboard focus.
        layer_surface.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer_surface.set_margin(0, 0, 0, 0);

        let child_surface = compositor.create_surface(qh, ());
        // Empty input region on child so all pointer events stay on the fixed parent.
        let empty_region = compositor.create_region(qh, ());
        child_surface.set_input_region(Some(&empty_region));
        empty_region.destroy();

        let subsurface = subcompositor.get_subsurface(&child_surface, &parent_surface, qh, ());
        subsurface.set_sync();

        parent_surface.commit();

        let ring = ShmRing::new(shm, qh, SurfaceKind::Pinned, w, h)
            .map_err(|err| format!("failed to allocate pinned wl_shm ring: {err}"))?;
        let pixel_len = (w * h) as usize;

        self.pinned = Some(PinnedSubsurfaceHost {
            parent_surface,
            layer_surface,
            parent_viewport,
            _parent_memfd: parent_memfd,
            parent_buffer,
            child_surface,
            subsurface,
            shm: ring,
            configured: false,
            output_width: 1920,
            output_height: 1080,
            hud_width: w,
            hud_height: h,
            hud_x: 0,
            hud_y: 0,
            anchor,
            margin,
            saved_pos,
            pointer_inside: false,
            parent_pointer_pos: (0.0, 0.0),
            hud_pointer_pos: (w as f32 * 0.5, h as f32 * 0.5),
            pixel_buf: vec![PremultipliedRgbaColor::default(); pixel_len],
            argb_bytes: vec![0u8; pixel_len * 4],
        });
        Ok(())
    }

    fn begin_pinned_drag(&mut self, session: PinnedDragSession) {
        self.pinned_drag = Some(session);
        self.set_cursor_shape(CursorShape::Grabbing);
    }

    fn finish_pinned_input_region(&self, qh: &QueueHandle<Self>) {
        if let (Some(compositor), Some(pinned)) = (self.compositor.as_ref(), self.pinned.as_ref()) {
            pinned.apply_input_region(compositor, qh);
            pinned.parent_surface.commit();
        }
    }

    fn close_pinned_surface(&mut self) {
        self.pinned_drag = None;
        if let Some(active) = self.pinned.take() {
            active.destroy();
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
                "wl_subcompositor" if state.subcompositor.is_none() => {
                    state.subcompositor =
                        Some(registry.bind::<wl_subcompositor::WlSubcompositor, _, _>(
                            name,
                            version.min(1),
                            qh,
                            (),
                        ));
                }
                "wp_viewporter" if state.viewporter.is_none() => {
                    state.viewporter = Some(registry.bind::<wp_viewporter::WpViewporter, _, _>(
                        name,
                        version.min(1),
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
                "wp_cursor_shape_manager_v1" if state.cursor_shape_mgr.is_none() => {
                    state.cursor_shape_mgr = Some(
                        registry.bind::<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1, _, _>(
                            name,
                            version.min(1),
                            qh,
                            (),
                        ),
                    );
                    state.ensure_pointer_extensions(qh);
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
                    state.ensure_pointer_extensions(qh);
                }
            } else {
                if let Some(dev) = state.cursor_shape_device.take() {
                    dev.destroy();
                }
                if let Some(ptr) = state.pointer.take() {
                    ptr.release();
                }
                state.pointer_enter_serial = None;
                state.last_cursor_shape = None;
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
                serial,
                surface,
                surface_x,
                surface_y,
            } => {
                state.pointer_enter_serial = Some(serial);
                state.last_cursor_shape = None;
                let x = surface_x as f32;
                let y = surface_y as f32;
                if let Some(popup) = state.popup.as_mut()
                    && popup.wl_surface == surface
                {
                    popup.pointer_inside = true;
                    popup.pointer_pos = (x, y);
                    if let Some(pinned) = state.pinned.as_mut() {
                        pinned.pointer_inside = false;
                    }
                    state.pending.push(PendingEvent::PointerMoved {
                        kind: SurfaceKind::Popup,
                        x,
                        y,
                    });
                } else if let Some(pinned) = state.pinned.as_mut()
                    && pinned.parent_surface == surface
                {
                    pinned.pointer_inside = true;
                    pinned.parent_pointer_pos = (x, y);
                    let lx = x - pinned.hud_x as f32;
                    let ly = y - pinned.hud_y as f32;
                    pinned.hud_pointer_pos = (lx, ly);
                    if let Some(popup) = state.popup.as_mut() {
                        popup.pointer_inside = false;
                    }
                    state.pending.push(PendingEvent::PointerMoved {
                        kind: SurfaceKind::Pinned,
                        x: lx,
                        y: ly,
                    });
                }
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                let x = surface_x as f32;
                let y = surface_y as f32;
                if let Some(popup) = state.popup.as_mut()
                    && popup.pointer_inside
                {
                    popup.pointer_pos = (x, y);
                    state.pending.push(PendingEvent::PointerMoved {
                        kind: SurfaceKind::Popup,
                        x,
                        y,
                    });
                } else if let Some(pinned) = state.pinned.as_mut()
                    && pinned.pointer_inside
                {
                    pinned.parent_pointer_pos = (x, y);
                    if let Some(drag) = state.pinned_drag.as_mut() {
                        if let Some((new_left, new_top)) = drag.step_parent_motion(x, y) {
                            pinned.hud_x = new_left;
                            pinned.hud_y = new_top;
                            pinned.subsurface.set_position(new_left, new_top);
                            pinned.parent_surface.commit();
                        }
                        pinned.hud_pointer_pos = (x - pinned.hud_x as f32, y - pinned.hud_y as f32);
                    } else {
                        let lx = x - pinned.hud_x as f32;
                        let ly = y - pinned.hud_y as f32;
                        pinned.hud_pointer_pos = (lx, ly);
                        state.pending.push(PendingEvent::PointerMoved {
                            kind: SurfaceKind::Pinned,
                            x: lx,
                            y: ly,
                        });
                    }
                }
            }
            wl_pointer::Event::Leave { surface, .. } => {
                state.pointer_enter_serial = None;
                state.last_cursor_shape = None;
                if let Some(popup) = state.popup.as_mut()
                    && popup.wl_surface == surface
                {
                    popup.pointer_inside = false;
                    state
                        .pending
                        .push(PendingEvent::PointerExited(SurfaceKind::Popup));
                } else if let Some(pinned) = state.pinned.as_mut()
                    && pinned.parent_surface == surface
                {
                    pinned.pointer_inside = false;
                    state
                        .pending
                        .push(PendingEvent::PointerExited(SurfaceKind::Pinned));
                }
            }
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(btn_state),
                ..
            } => {
                let target = if state.popup.as_ref().is_some_and(|p| p.pointer_inside) {
                    Some(SurfaceKind::Popup)
                } else if state.pinned.as_ref().is_some_and(|p| p.pointer_inside) {
                    Some(SurfaceKind::Pinned)
                } else {
                    None
                };
                if let Some(kind) = target {
                    let pressed = btn_state == wl_pointer::ButtonState::Pressed;
                    if button == BTN_LEFT {
                        state.pending.push(PendingEvent::PointerButton {
                            kind,
                            pressed,
                            right_click: false,
                        });
                    } else if button == BTN_RIGHT && pressed {
                        state.pending.push(PendingEvent::PointerButton {
                            kind,
                            pressed: true,
                            right_click: true,
                        });
                    }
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
            && state.popup.is_some()
        {
            state.pending.push(PendingEvent::EscapePressed);
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, SurfaceKind> for WaylandState {
    fn event(
        state: &mut Self,
        layer_surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        kind: &SurfaceKind,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer_surface.ack_configure(serial);
                match *kind {
                    SurfaceKind::Popup => {
                        let configured_size = state.popup.as_mut().map(|active| {
                            active.configured = true;
                            if width > 0 {
                                active.width = width;
                            }
                            if height > 0 {
                                active.height = height;
                            }
                            (active.width, active.height)
                        });
                        if let Some((w, h)) = configured_size {
                            state.pending.push(PendingEvent::Configured {
                                kind: SurfaceKind::Popup,
                                width: w,
                                height: h,
                            });
                        }
                    }
                    SurfaceKind::Pinned => {
                        let compositor = state.compositor.clone();
                        if let Some(pinned) = state.pinned.as_mut() {
                            pinned.configured = true;
                            if width > 0 {
                                pinned.output_width = width;
                            }
                            if height > 0 {
                                pinned.output_height = height;
                            }
                            let (hx, hy) = pinned.resolve_origin();
                            pinned.hud_x = hx;
                            pinned.hud_y = hy;
                            pinned.parent_viewport.set_destination(
                                pinned.output_width as i32,
                                pinned.output_height as i32,
                            );
                            pinned
                                .parent_surface
                                .attach(Some(&pinned.parent_buffer), 0, 0);
                            pinned.subsurface.set_position(hx, hy);
                            if let Some(comp) = compositor.as_ref() {
                                pinned.apply_input_region(comp, qh);
                            }
                            pinned.parent_surface.commit();
                            state.pending.push(PendingEvent::Configured {
                                kind: SurfaceKind::Pinned,
                                width: pinned.hud_width,
                                height: pinned.hud_height,
                            });
                        }
                    }
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                state.pending.push(PendingEvent::SurfaceClosed(*kind));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, (SurfaceKind, usize)> for WaylandState {
    fn event(
        state: &mut Self,
        _buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        data: &(SurfaceKind, usize),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            match data.0 {
                SurfaceKind::Popup => {
                    if let Some(active) = state.popup.as_mut() {
                        active.shm.mark_released(data.1);
                    }
                }
                SurfaceKind::Pinned => {
                    if data.1 != usize::MAX
                        && let Some(pinned) = state.pinned.as_mut()
                    {
                        pinned.shm.mark_released(data.1);
                    }
                }
            }
        }
    }
}

delegate_noop!(WaylandState: ignore wl_compositor::WlCompositor);
delegate_noop!(WaylandState: ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(WaylandState: ignore wl_subsurface::WlSubsurface);
delegate_noop!(WaylandState: ignore wl_region::WlRegion);
delegate_noop!(WaylandState: ignore wp_viewporter::WpViewporter);
delegate_noop!(WaylandState: ignore wp_viewport::WpViewport);
delegate_noop!(WaylandState: ignore wl_surface::WlSurface);
delegate_noop!(WaylandState: ignore wl_shm::WlShm);
delegate_noop!(WaylandState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(WaylandState: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(WaylandState: ignore wp_cursor_shape_manager_v1::WpCursorShapeManagerV1);
delegate_noop!(WaylandState: ignore wp_cursor_shape_device_v1::WpCursorShapeDeviceV1);

// ---------------------------------------------------------------------------
// Main Linux Wayland Event Loop
// ---------------------------------------------------------------------------

/// Desired visibility and initial session mode for the popup layer surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DesiredOpen {
    Closed,
    /// Summoned via `--toggle` / `"toggle"` / `"open"` / `--open-now` (`MenuMode::Toggle`).
    Toggle,
    /// Summoned via `"press"` from `omniput-inputd` (`MenuMode::Pending` hybrid hold/toggle).
    Hybrid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PinnedSurfaceSpec {
    style: OverlayStyle,
    anchor: PinnedAnchor,
    margin: u32,
    saved_pos: Option<PinnedPosition>,
    width: u32,
    height: u32,
}

#[derive(Debug, Clone, Copy)]
enum PinnedDragAction {
    Start,
    End,
}

fn is_point_on_tile(layout: &Option<GridLayout>, x: f32, y: f32) -> bool {
    layout.as_ref().is_some_and(|l| {
        l.tiles
            .iter()
            .any(|t| x >= t.x && x <= t.x + t.width && y >= t.y && y <= t.y + t.height)
    })
}

/// Runs the native Linux Wayland `zwlr_layer_surface_v1` overlay loop supporting
/// simultaneous popup (radial / grid / sectioned_grid) and non-focus-stealing
/// pinned HUD surfaces.
pub fn run(ipc_override: Option<IpcEndpoint>, open_now: bool, pin_now: bool) {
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
    let radial_size = geom.window_size.round() as u32;

    let popup_radial_sw = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    popup_radial_sw.set_size(PhysicalSize::new(radial_size, radial_size));
    let popup_grid_sw = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    popup_grid_sw.set_size(PhysicalSize::new(240, 160));
    let pinned_grid_sw = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    pinned_grid_sw.set_size(PhysicalSize::new(240, 160));

    slint::platform::set_platform(Box::new(WaylandPlatform::new(vec![
        Rc::clone(&popup_radial_sw),
        Rc::clone(&popup_grid_sw),
        Rc::clone(&pinned_grid_sw),
    ])))
    .expect("failed to install Slint Wayland software platform");

    let popup_radial_ui = RadialOverlay::new().expect("failed to create RadialOverlay");
    let popup_grid_ui = GridOverlay::new().expect("failed to create popup GridOverlay");
    let pinned_grid_ui = GridOverlay::new().expect("failed to create pinned GridOverlay");

    let resolved_theme = crate::theme::resolve_system();
    crate::theme::apply_to_window(&popup_radial_ui, &resolved_theme);
    crate::theme::apply_to_window(&popup_grid_ui, &resolved_theme);
    crate::theme::apply_to_window(&pinned_grid_ui, &resolved_theme);

    let sock_path = toggle_socket_path();
    let toggle_server = ToggleServer::bind(sock_path.clone()).unwrap_or_else(|err| {
        eprintln!(
            "omniput-overlay: failed to bind control socket {}: {err}",
            sock_path.display()
        );
        std::process::exit(1);
    });

    let shared_config = Arc::new(Mutex::new(OverlayConfig::default()));
    {
        let cfg_arc = Arc::clone(&shared_config);
        let wake_sock = sock_path.clone();
        ipc::spawn_module_worker(ipc_override.clone(), move |cfg, _spec| {
            if let Ok(mut guard) = cfg_arc.lock() {
                *guard = cfg;
            }
            let _ = send_control_command(&wake_sock, "reload");
        });
    }

    let controller = Rc::new(RefCell::new(OverlayController::new(ipc_override.clone())));
    let popup_grid_layout: Rc<RefCell<Option<GridLayout>>> = Rc::new(RefCell::new(None));
    let pinned_grid_layout: Rc<RefCell<Option<GridLayout>>> = Rc::new(RefCell::new(None));
    let desired_open = Rc::new(RefCell::new(if open_now {
        DesiredOpen::Toggle
    } else {
        DesiredOpen::Closed
    }));

    // Radial popup callbacks.
    {
        let ctrl = Rc::clone(&controller);
        let weak = popup_radial_ui.as_weak();
        popup_radial_ui.on_pointer_moved(move |dx, dy| {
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
        let weak = popup_radial_ui.as_weak();
        let desired = Rc::clone(&desired_open);
        let wake_sock = sock_path.clone();
        popup_radial_ui.on_pointer_clicked(move |dx, dy| {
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
                        let sock = wake_sock.clone();
                        ipc::execute_action_with_callback(c.ipc_override.clone(), action, move || {
                            let _ = send_control_command(&sock, "refresh");
                        });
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
        popup_radial_ui.on_cancel_requested(move || {
            let mut c = ctrl.borrow_mut();
            c.session = None;
            c.opened_at = None;
            *desired.borrow_mut() = DesiredOpen::Closed;
        });
    }

    {
        let desired = Rc::clone(&desired_open);
        popup_radial_ui.on_toggle_requested(move || {
            let mut d = desired.borrow_mut();
            *d = if *d == DesiredOpen::Closed {
                DesiredOpen::Toggle
            } else {
                DesiredOpen::Closed
            };
        });
    }

    // Grid popup callbacks.
    {
        let layout_rc = Rc::clone(&popup_grid_layout);
        let desired = Rc::clone(&desired_open);
        let ipc_ov = ipc_override.clone();
        let wake_sock = sock_path.clone();
        popup_grid_ui.on_tile_clicked(move |idx| {
            let action = layout_rc
                .borrow()
                .as_ref()
                .and_then(|l| usize::try_from(idx).ok().and_then(|i| l.action_at(i)));
            *desired.borrow_mut() = DesiredOpen::Closed;
            if let Some(action) = action {
                let sock = wake_sock.clone();
                ipc::execute_action_with_callback(ipc_ov.clone(), action, move || {
                    let _ = send_control_command(&sock, "refresh");
                });
            }
        });
    }

    {
        let desired = Rc::clone(&desired_open);
        popup_grid_ui.on_cancel_requested(move || {
            *desired.borrow_mut() = DesiredOpen::Closed;
        });
    }

    // Pinned HUD callbacks: execute action without closing and refresh live state.
    {
        let layout_rc = Rc::clone(&pinned_grid_layout);
        let ipc_ov = ipc_override.clone();
        let wake_sock = sock_path.clone();
        pinned_grid_ui.on_tile_clicked(move |idx| {
            let action = layout_rc
                .borrow()
                .as_ref()
                .and_then(|l| usize::try_from(idx).ok().and_then(|i| l.action_at(i)));
            if let Some(action) = action {
                let sock = wake_sock.clone();
                ipc::execute_action_with_callback(ipc_ov.clone(), action, move || {
                    let _ = send_control_command(&sock, "refresh");
                });
            }
        });
    }

    // Pinned HUD drag callbacks (grip bar and non-tile background).
    let pinned_drag_actions: Rc<RefCell<Vec<PinnedDragAction>>> = Rc::new(RefCell::new(Vec::new()));
    {
        let actions = Rc::clone(&pinned_drag_actions);
        pinned_grid_ui.on_drag_started(move |_x, _y| {
            actions.borrow_mut().push(PinnedDragAction::Start);
        });
    }
    {
        let actions = Rc::clone(&pinned_drag_actions);
        pinned_grid_ui.on_drag_ended(move || {
            actions.borrow_mut().push(PinnedDragAction::End);
        });
    }

    let mut current_cfg = OverlayConfig::default();
    let mut popup_active_style: Option<OverlayStyle> = None;
    let mut pinned_spec: Option<PinnedSurfaceSpec> = None;
    let mut saved_pinned_pos: Option<PinnedPosition> = state::load_pinned_position();
    let mut last_grip_click: Option<Instant> = None;
    let mut pinned_needs_refresh = true;

    loop {
        slint::platform::update_timers_and_animations();

        // 1. Handle control commands received over the local Unix socket.
        for cmd in toggle_server.try_accept_commands() {
            match cmd {
                ToggleCommand::Toggle => {
                    if current_cfg.enabled || state.popup.is_some() {
                        let mut d = desired_open.borrow_mut();
                        *d = if *d == DesiredOpen::Closed {
                            DesiredOpen::Toggle
                        } else {
                            DesiredOpen::Closed
                        };
                    }
                }
                ToggleCommand::Open => {
                    if current_cfg.enabled && *desired_open.borrow() == DesiredOpen::Closed {
                        *desired_open.borrow_mut() = DesiredOpen::Toggle;
                    }
                }
                ToggleCommand::Close => {
                    *desired_open.borrow_mut() = DesiredOpen::Closed;
                }
                ToggleCommand::Press => {
                    if *desired_open.borrow() != DesiredOpen::Closed || state.popup.is_some() {
                        *desired_open.borrow_mut() = DesiredOpen::Closed;
                    } else if current_cfg.enabled {
                        *desired_open.borrow_mut() = DesiredOpen::Hybrid;
                    }
                }
                ToggleCommand::Release => {
                    if popup_active_style == Some(OverlayStyle::Radial) {
                        let result = controller.borrow_mut().on_hotkey_released();
                        if let Some((outcome, action)) = result {
                            match outcome {
                                SessionOutcome::StayOpen => {
                                    controller.borrow().sync_ui(&popup_radial_ui);
                                    popup_radial_sw.request_redraw();
                                }
                                SessionOutcome::Confirm(_) => {
                                    *desired_open.borrow_mut() = DesiredOpen::Closed;
                                    if let Some(action) = action {
                                        let ipc_ov = controller.borrow().ipc_override.clone();
                                        let sock = sock_path.clone();
                                        ipc::execute_action_with_callback(ipc_ov, action, move || {
                                            let _ = send_control_command(&sock, "refresh");
                                        });
                                    }
                                }
                                SessionOutcome::Cancel => {
                                    *desired_open.borrow_mut() = DesiredOpen::Closed;
                                }
                            }
                        }
                    }
                }
                ToggleCommand::Reload => {
                    if let Ok(guard) = shared_config.lock() {
                        current_cfg = guard.clone();
                    }
                    if !current_cfg.enabled {
                        *desired_open.borrow_mut() = DesiredOpen::Closed;
                    }
                    pinned_needs_refresh = true;
                }
                ToggleCommand::Refresh => {
                    pinned_needs_refresh = true;
                }
            }

            // Reconcile immediately after each command so a rapid Press+Release
            // pair arriving in the same poll batch initializes the Pending
            // session before Release transitions it to Toggle.
            reconcile_popup_surface(
                &mut state,
                &qh,
                &popup_radial_sw,
                &popup_radial_ui,
                &popup_grid_sw,
                &popup_grid_ui,
                &controller,
                &popup_grid_layout,
                &mut popup_active_style,
                *desired_open.borrow(),
                &current_cfg,
                radial_size,
            );
        }

        // 2. Reconcile popup and pinned layer surfaces.
        reconcile_popup_surface(
            &mut state,
            &qh,
            &popup_radial_sw,
            &popup_radial_ui,
            &popup_grid_sw,
            &popup_grid_ui,
            &controller,
            &popup_grid_layout,
            &mut popup_active_style,
            *desired_open.borrow(),
            &current_cfg,
            radial_size,
        );

        if pinned_needs_refresh && state.pinned_drag.is_none() {
            pinned_needs_refresh = false;
            reconcile_pinned_surface(
                &mut state,
                &qh,
                &pinned_grid_sw,
                &pinned_grid_ui,
                &pinned_grid_layout,
                &mut pinned_spec,
                &current_cfg,
                saved_pinned_pos,
                pin_now,
                ipc_override.as_ref(),
            );
        }

        // 3. Process queued Wayland events into Slint and overlay state.
        let pending = std::mem::take(&mut state.pending);
        for ev in pending {
            match ev {
                PendingEvent::Configured {
                    kind,
                    width,
                    height,
                } => {
                    let w = width.max(1);
                    let h = height.max(1);
                    match kind {
                        SurfaceKind::Popup => {
                            if let Some(shm) = state.shm.clone()
                                && let Some(active) = state.popup.as_mut()
                            {
                                active.ensure_buffer_size(&shm, &qh, SurfaceKind::Popup, w, h);
                            }
                            match popup_active_style {
                                Some(OverlayStyle::Radial) => {
                                    popup_radial_sw.set_size(PhysicalSize::new(w, h));
                                    popup_radial_sw.request_redraw();
                                }
                                Some(OverlayStyle::Grid | OverlayStyle::SectionedGrid) => {
                                    popup_grid_sw.set_size(PhysicalSize::new(w, h));
                                    popup_grid_sw.request_redraw();
                                }
                                None => {}
                            }
                        }
                        SurfaceKind::Pinned => {
                            if let Some(shm) = state.shm.clone()
                                && let Some(pinned) = state.pinned.as_mut()
                            {
                                pinned.ensure_hud_buffer_size(&shm, &qh, w, h);
                            }
                            pinned_grid_sw.set_size(PhysicalSize::new(w, h));
                            pinned_grid_sw.request_redraw();
                        }
                    }
                }
                PendingEvent::SurfaceClosed(SurfaceKind::Popup) | PendingEvent::EscapePressed => {
                    let mut c = controller.borrow_mut();
                    c.session = None;
                    c.opened_at = None;
                    *popup_grid_layout.borrow_mut() = None;
                    *desired_open.borrow_mut() = DesiredOpen::Closed;
                }
                PendingEvent::SurfaceClosed(SurfaceKind::Pinned) => {
                    let _ = pinned_grid_ui.hide();
                    state.close_pinned_surface();
                    *pinned_grid_layout.borrow_mut() = None;
                    pinned_spec = None;
                }
                PendingEvent::PointerMoved { kind, x, y } => match kind {
                    SurfaceKind::Popup => {
                        state.set_cursor_shape(CursorShape::Pointer);
                        match popup_active_style {
                            Some(OverlayStyle::Radial) => {
                                {
                                    let mut c = controller.borrow_mut();
                                    let half = c.geom.half();
                                    c.on_pointer_moved(x - half, y - half);
                                    c.sync_ui(&popup_radial_ui);
                                }
                                popup_radial_sw.dispatch_event(WindowEvent::PointerMoved {
                                    position: LogicalPosition::new(x, y),
                                });
                            }
                            Some(OverlayStyle::Grid | OverlayStyle::SectionedGrid) => {
                                popup_grid_sw.dispatch_event(WindowEvent::PointerMoved {
                                    position: LogicalPosition::new(x, y),
                                });
                            }
                            None => {}
                        }
                    }
                    SurfaceKind::Pinned => {
                        let shape = if state.pinned_drag.is_some() {
                            CursorShape::Grabbing
                        } else if is_point_on_tile(&pinned_grid_layout.borrow(), x, y) {
                            CursorShape::Pointer
                        } else {
                            CursorShape::Grab
                        };
                        state.set_cursor_shape(shape);
                        pinned_grid_sw.dispatch_event(WindowEvent::PointerMoved {
                            position: LogicalPosition::new(x, y),
                        });
                    }
                },
                PendingEvent::PointerExited(kind) => match kind {
                    SurfaceKind::Popup => match popup_active_style {
                        Some(OverlayStyle::Radial) => {
                            popup_radial_sw.dispatch_event(WindowEvent::PointerExited);
                        }
                        Some(OverlayStyle::Grid | OverlayStyle::SectionedGrid) => {
                            popup_grid_sw.dispatch_event(WindowEvent::PointerExited);
                        }
                        None => {}
                    },
                    SurfaceKind::Pinned => {
                        pinned_grid_sw.dispatch_event(WindowEvent::PointerExited);
                    }
                },
                PendingEvent::PointerButton {
                    kind,
                    pressed,
                    right_click,
                } => match kind {
                    SurfaceKind::Popup => {
                        if right_click {
                            let mut c = controller.borrow_mut();
                            c.session = None;
                            c.opened_at = None;
                            *popup_grid_layout.borrow_mut() = None;
                            *desired_open.borrow_mut() = DesiredOpen::Closed;
                        } else if let Some(active) = state.popup.as_ref() {
                            let pos =
                                LogicalPosition::new(active.pointer_pos.0, active.pointer_pos.1);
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
                            match popup_active_style {
                                Some(OverlayStyle::Radial) => {
                                    popup_radial_sw.dispatch_event(event);
                                }
                                Some(OverlayStyle::Grid | OverlayStyle::SectionedGrid) => {
                                    popup_grid_sw.dispatch_event(event);
                                }
                                None => {}
                            }
                        }
                    }
                    SurfaceKind::Pinned => {
                        if !right_click
                            && let Some(pinned) = state.pinned.as_ref()
                        {
                            let pos = LogicalPosition::new(
                                pinned.hud_pointer_pos.0,
                                pinned.hud_pointer_pos.1,
                            );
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
                            pinned_grid_sw.dispatch_event(event);
                        }
                    }
                },
            }

            // Drain Slint TouchArea drag callbacks immediately.
            let drag_actions: Vec<PinnedDragAction> =
                std::mem::take(&mut *pinned_drag_actions.borrow_mut());
            for action in drag_actions {
                match action {
                    PinnedDragAction::Start => {
                        if let Some(pinned) = state.pinned.as_ref() {
                            let session = PinnedDragSession::new(
                                pinned.parent_pointer_pos,
                                (pinned.hud_x, pinned.hud_y),
                                pinned.work_area(),
                                (pinned.hud_width as i32, pinned.hud_height as i32),
                            );
                            state.begin_pinned_drag(session);
                        }
                    }
                    PinnedDragAction::End => {
                        if let Some(drag) = state.pinned_drag.take() {
                            if drag.moved_past_threshold {
                                let pos = PinnedPosition {
                                    x: drag.current_origin.0,
                                    y: drag.current_origin.1,
                                };
                                saved_pinned_pos = Some(pos);
                                if let Some(pinned) = state.pinned.as_mut() {
                                    pinned.saved_pos = Some(pos);
                                }
                                state::save_pinned_position(Some(pos));
                                if let Some(spec) = pinned_spec.as_mut() {
                                    spec.saved_pos = Some(pos);
                                }
                                state.finish_pinned_input_region(&qh);
                                last_grip_click = None;
                            } else if last_grip_click
                                .is_some_and(|t| t.elapsed() <= DOUBLE_CLICK_WINDOW)
                            {
                                last_grip_click = None;
                                if saved_pinned_pos.is_some() {
                                    saved_pinned_pos = None;
                                    state::save_pinned_position(None);
                                    pinned_needs_refresh = true;
                                }
                            } else {
                                last_grip_click = Some(Instant::now());
                            }
                            if let Some(pinned) = state.pinned.as_ref() {
                                let (px, py) = pinned.hud_pointer_pos;
                                let shape = if is_point_on_tile(&pinned_grid_layout.borrow(), px, py)
                                {
                                    CursorShape::Pointer
                                } else {
                                    CursorShape::Grab
                                };
                                state.set_cursor_shape(shape);
                            }
                        }
                    }
                }
            }
        }

        // Reconcile popup again in case a pointer click or Esc closed it.
        reconcile_popup_surface(
            &mut state,
            &qh,
            &popup_radial_sw,
            &popup_radial_ui,
            &popup_grid_sw,
            &popup_grid_ui,
            &controller,
            &popup_grid_layout,
            &mut popup_active_style,
            *desired_open.borrow(),
            &current_cfg,
            radial_size,
        );

        // 4. Render Slint software buffers into wl_shm for any open & configured surfaces.
        if let Some(popup) = state.popup.as_mut() {
            match popup_active_style {
                Some(OverlayStyle::Radial) => popup.render_and_present(&popup_radial_sw),
                Some(OverlayStyle::Grid | OverlayStyle::SectionedGrid) => {
                    popup.render_and_present(&popup_grid_sw);
                }
                None => {}
            }
        }
        if let Some(pinned) = state.pinned.as_mut() {
            pinned.render_and_present(&pinned_grid_sw);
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

    state.close_popup_surface();
    state.close_pinned_surface();
    let _ = event_queue.flush();
}

#[allow(clippy::too_many_arguments)]
fn reconcile_popup_surface(
    state: &mut WaylandState,
    qh: &QueueHandle<WaylandState>,
    popup_radial_sw: &Rc<MinimalSoftwareWindow>,
    popup_radial_ui: &RadialOverlay,
    popup_grid_sw: &Rc<MinimalSoftwareWindow>,
    popup_grid_ui: &GridOverlay,
    controller: &Rc<RefCell<OverlayController>>,
    popup_grid_layout: &Rc<RefCell<Option<GridLayout>>>,
    popup_active_style: &mut Option<OverlayStyle>,
    desired: DesiredOpen,
    cfg: &OverlayConfig,
    radial_size: u32,
) {
    let want_open = desired != DesiredOpen::Closed;
    if want_open && state.popup.is_none() {
        let resolved_theme = crate::theme::resolve_system();
        crate::theme::apply_to_window(popup_radial_ui, &resolved_theme);
        crate::theme::apply_to_window(popup_grid_ui, &resolved_theme);
        match cfg.style {
            OverlayStyle::Radial => {
                let mut c = controller.borrow_mut();
                let items = ipc::load_menu_items(c.ipc_override.as_ref(), cfg);
                let half = (radial_size / 2) as i32;
                let session = match desired {
                    DesiredOpen::Hybrid => RadialSession::open(items, (half, half)),
                    DesiredOpen::Toggle | DesiredOpen::Closed => {
                        RadialSession::open_toggle(items, (half, half))
                    }
                };
                c.session = Some(session);
                c.opened_at = Some(Instant::now());
                c.sync_ui(popup_radial_ui);
                drop(c);

                if let Err(err) = state.open_popup_surface(qh, radial_size, radial_size) {
                    eprintln!("omniput-overlay: failed to open Wayland popup surface: {err}");
                    let mut c = controller.borrow_mut();
                    c.session = None;
                    c.opened_at = None;
                    return;
                }
                *popup_active_style = Some(OverlayStyle::Radial);
                popup_radial_sw.set_size(PhysicalSize::new(radial_size, radial_size));
                let _ = popup_radial_ui.show();
                popup_radial_sw.request_redraw();
            }
            OverlayStyle::Grid | OverlayStyle::SectionedGrid => {
                let ipc_ov = controller.borrow().ipc_override.clone();
                let sections = ipc::load_overlay_sections(ipc_ov.as_ref(), cfg);
                let layout = compute_grid_layout(&sections, cfg.style, cfg.columns);
                let (w, h) = layout.size_u32();
                sync_grid_ui(popup_grid_ui, &layout, false);
                *popup_grid_layout.borrow_mut() = Some(layout);

                if let Err(err) = state.open_popup_surface(qh, w, h) {
                    eprintln!("omniput-overlay: failed to open Wayland grid popup surface: {err}");
                    *popup_grid_layout.borrow_mut() = None;
                    return;
                }
                *popup_active_style = Some(cfg.style);
                popup_grid_sw.set_size(PhysicalSize::new(w, h));
                let _ = popup_grid_ui.show();
                popup_grid_sw.request_redraw();
            }
        }
    } else if !want_open && state.popup.is_some() {
        match *popup_active_style {
            Some(OverlayStyle::Radial) => {
                let _ = popup_radial_ui.hide();
            }
            Some(OverlayStyle::Grid | OverlayStyle::SectionedGrid) => {
                let _ = popup_grid_ui.hide();
            }
            None => {}
        }
        state.close_popup_surface();
        let mut c = controller.borrow_mut();
        c.session = None;
        c.opened_at = None;
        *popup_grid_layout.borrow_mut() = None;
        *popup_active_style = None;
    }
}

#[allow(clippy::too_many_arguments)]
fn reconcile_pinned_surface(
    state: &mut WaylandState,
    qh: &QueueHandle<WaylandState>,
    pinned_grid_sw: &Rc<MinimalSoftwareWindow>,
    pinned_grid_ui: &GridOverlay,
    pinned_grid_layout: &Rc<RefCell<Option<GridLayout>>>,
    pinned_spec: &mut Option<PinnedSurfaceSpec>,
    cfg: &OverlayConfig,
    saved_pos: Option<PinnedPosition>,
    pin_now: bool,
    ipc_override: Option<&IpcEndpoint>,
) {
    let want_pinned = (cfg.enabled && cfg.pinned.enabled) || pin_now;
    if !want_pinned {
        if state.pinned.is_some() {
            let _ = pinned_grid_ui.hide();
            state.close_pinned_surface();
        }
        *pinned_grid_layout.borrow_mut() = None;
        *pinned_spec = None;
        return;
    }

    let style = match cfg.pinned.style {
        OverlayStyle::Radial => OverlayStyle::SectionedGrid,
        other => other,
    };
    let sections = ipc::load_overlay_sections(ipc_override, cfg);
    let layout = compute_pinned_grid_layout(&sections, style, cfg.pinned.columns);
    let (w, h) = layout.size_u32();
    let desired_spec = PinnedSurfaceSpec {
        style,
        anchor: cfg.pinned.anchor,
        margin: cfg.pinned.margin,
        saved_pos,
        width: w,
        height: h,
    };

    sync_grid_ui(pinned_grid_ui, &layout, true);
    *pinned_grid_layout.borrow_mut() = Some(layout);

    if state.pinned.is_none() || *pinned_spec != Some(desired_spec) {
        if let Err(err) = state.open_pinned_surface(
            qh,
            w,
            h,
            cfg.pinned.anchor,
            cfg.pinned.margin,
            saved_pos,
        ) {
            eprintln!("omniput-overlay: failed to open Wayland pinned HUD surface: {err}");
            *pinned_grid_layout.borrow_mut() = None;
            *pinned_spec = None;
            return;
        }
        *pinned_spec = Some(desired_spec);
        pinned_grid_sw.set_size(PhysicalSize::new(w, h));
        let _ = pinned_grid_ui.show();
    }
    pinned_grid_sw.request_redraw();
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
    fn pinned_layer_anchor_maps_all_eight_positions() {
        assert_eq!(
            pinned_layer_anchor_and_margins(PinnedAnchor::TopLeft, 16),
            (Anchor::Top | Anchor::Left, (16, 0, 0, 16))
        );
        assert_eq!(
            pinned_layer_anchor_and_margins(PinnedAnchor::TopRight, 16),
            (Anchor::Top | Anchor::Right, (16, 16, 0, 0))
        );
        assert_eq!(
            pinned_layer_anchor_and_margins(PinnedAnchor::BottomLeft, 16),
            (Anchor::Bottom | Anchor::Left, (0, 0, 16, 16))
        );
        assert_eq!(
            pinned_layer_anchor_and_margins(PinnedAnchor::BottomRight, 16),
            (Anchor::Bottom | Anchor::Right, (0, 16, 16, 0))
        );
        assert_eq!(
            pinned_layer_anchor_and_margins(PinnedAnchor::Top, 12),
            (Anchor::Top, (12, 0, 0, 0))
        );
        assert_eq!(
            pinned_layer_anchor_and_margins(PinnedAnchor::Bottom, 12),
            (Anchor::Bottom, (0, 0, 12, 0))
        );
        assert_eq!(
            pinned_layer_anchor_and_margins(PinnedAnchor::Left, 12),
            (Anchor::Left, (0, 0, 0, 12))
        );
        assert_eq!(
            pinned_layer_anchor_and_margins(PinnedAnchor::Right, 12),
            (Anchor::Right, (0, 12, 0, 0))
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
        send_control_command(&path, "reload").expect("send reload command");
        send_control_command(&path, "refresh").expect("send refresh command");
        send_control_command(&path, "close").expect("send close command");

        let cmds = server.try_accept_commands();
        assert_eq!(
            cmds,
            vec![
                ToggleCommand::Toggle,
                ToggleCommand::Press,
                ToggleCommand::Release,
                ToggleCommand::Reload,
                ToggleCommand::Refresh,
                ToggleCommand::Close,
            ]
        );

        drop(server);
        assert!(!path.exists(), "socket file should be removed on drop");
    }

    #[test]
    fn hybrid_session_flow_confirms_wedge_or_transitions_to_toggle() {
        use crate::config::OverlayAction;
        use crate::radial::{MenuItem, MenuMode};

        let sample_items = || {
            vec![
                MenuItem {
                    label: "Home".to_string(),
                    subtitle: String::new(),
                    action: OverlayAction::ReturnHome,
                },
                MenuItem {
                    label: "Peer A".to_string(),
                    subtitle: String::new(),
                    action: OverlayAction::GoToPeer("peer-a".to_string()),
                },
                MenuItem {
                    label: "Peer B".to_string(),
                    subtitle: String::new(),
                    action: OverlayAction::GoToPeer("peer-b".to_string()),
                },
                MenuItem {
                    label: "Peer C".to_string(),
                    subtitle: String::new(),
                    action: OverlayAction::GoToPeer("peer-c".to_string()),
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
                Some(OverlayAction::GoToPeer("peer-a".to_string()))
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

    #[test]
    fn pinned_drag_session_applies_threshold_and_clamps_to_work_area() {
        let mut drag = PinnedDragSession::new(
            (150.0, 110.0),
            (100, 100),
            (45, 0, 1920, 1080),
            (240, 160),
        );

        // Motion within 4px threshold does not initiate dragging.
        assert_eq!(drag.step_parent_motion(152.0, 112.0), None);
        assert!(!drag.moved_past_threshold);

        // Crossing 4px moves 1:1 from start_origin in fixed parent coordinates.
        assert_eq!(drag.step_parent_motion(160.0, 115.0), Some((110, 105)));
        assert!(drag.moved_past_threshold);

        // Further motion tracks exact cursor delta with zero feedback.
        assert_eq!(drag.step_parent_motion(200.0, 140.0), Some((150, 130)));

        // Moving far off top-left clamps to work area (45, 0).
        assert_eq!(drag.step_parent_motion(-500.0, -500.0), Some((45, 0)));

        // Moving far off bottom-right clamps to (1920 - 240, 1080 - 160).
        assert_eq!(drag.step_parent_motion(5000.0, 5000.0), Some((1680, 920)));
    }
}
