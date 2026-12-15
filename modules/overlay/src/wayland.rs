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
use std::collections::{BTreeMap, HashSet, VecDeque};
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

use crate::config::{
    GridOverlayConfig, GridResizeMode, MIN_GRID_TILE_HEIGHT, OverlayAction, OverlayConfig,
    OverlayEntryConfig, OverlayMode, OverlayStyle, PinnedAnchor,
};
use crate::grid::{
    GridLayout, GridLayoutRequest, OUTER_PADDING, OverlaySection, PINNED_BAR_GAP,
    PINNED_BAR_HEIGHT, ResizeEdge, anchor_resized_origin, clamp_rect_origin, clamp_top_left_origin,
    compute_grid_layout_for_request, compute_pinned_origin, compute_resized_rect,
    hit_test_pinned_resize_edge, is_point_on_pinned_chrome_buttons,
};
use crate::radial::{
    PieGeometry, PopupPolarGeometry, RadialGeometry, RadialSession, SessionOutcome,
    pie_geometry_from_config, radial_geometry_from_config,
};
use crate::state::{self, OverlayState, PinnedPosition, PinnedSize};
use crate::{GridOverlay, OverlayController, PieOverlay, RadialOverlay, ipc, sync_grid_ui};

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

/// Computes physical buffer dimensions `(phys_w, phys_h)` from logical surface
/// dimensions `(logical_w, logical_h)` and a HiDPI `scale_factor` clamped to
/// `1.0..=4.0`.
pub fn logical_to_physical_size(logical_w: u32, logical_h: u32, scale_factor: f32) -> (u32, u32) {
    let scale = if scale_factor.is_finite() {
        scale_factor.clamp(1.0, 4.0)
    } else {
        1.0
    };
    let phys_w = ((logical_w.max(1) as f32) * scale).round().max(1.0) as u32;
    let phys_h = ((logical_h.max(1) as f32) * scale).round().max(1.0) as u32;
    (phys_w, phys_h)
}

/// Selects the active monitor's scale factor from `monitors` (preferring the
/// monitor containing `cursor`, then the focused monitor, then the first),
/// clamped to `1.0..=4.0`. Defaults to `1.0` if unavailable or invalid.
fn active_monitor_scale(monitors: &[HyprlandMonitor], cursor: Option<(i32, i32)>) -> f32 {
    let mon = cursor
        .and_then(|(cx, cy)| monitors.iter().find(|m| m.contains(cx, cy)))
        .or_else(|| monitors.iter().find(|m| m.focused))
        .or_else(|| monitors.first());
    match mon {
        Some(m) if m.scale.is_finite() && m.scale >= 1.0 => (m.scale as f32).clamp(1.0, 4.0),
        _ => 1.0,
    }
}

/// Queries Hyprland for the active/focused monitor's scale factor, clamped to
/// `1.0..=4.0`. Defaults to `1.0` when Hyprland IPC is unavailable.
fn query_hyprland_scale_factor() -> f32 {
    let Some(socket) = hyprland_socket_path() else {
        return 1.0;
    };
    let Some(monitors_raw) = hyprland_request(&socket, "j/monitors") else {
        return 1.0;
    };
    let Some(monitors) = parse_hyprland_monitors(&monitors_raw) else {
        return 1.0;
    };
    let cursor = hyprland_request(&socket, "j/cursorpos")
        .and_then(|raw| parse_hyprland_cursorpos(&raw));
    active_monitor_scale(&monitors, cursor)
}

/// Updates a Slint `MinimalSoftwareWindow`'s scale factor and physical buffer
/// dimensions for `(logical_w, logical_h)` at `scale_factor`.
fn configure_sw_window_size(
    sw_window: &Rc<MinimalSoftwareWindow>,
    logical_w: u32,
    logical_h: u32,
    scale_factor: f32,
) {
    let (phys_w, phys_h) = logical_to_physical_size(logical_w, logical_h, scale_factor);
    sw_window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
    sw_window.set_size(PhysicalSize::new(phys_w, phys_h));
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
pub use crate::control::ControlCommand as ToggleCommand;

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

/// Sends a control command (`"toggle [id]"`, `"open [id]"`, `"close"`, `"press [id]"`,
/// `"release [id]"`, `"reload"`, or `"refresh"`) to `socket_path`.
pub fn send_control_command(socket_path: &Path, command: &str) -> io::Result<()> {
    let mut stream = UnixStream::connect(socket_path)?;
    let _ = stream.set_write_timeout(Some(TOGGLE_IO_TIMEOUT));
    stream.write_all(command.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()
}

/// Sends `"toggle"` (or `"toggle <id>"` when `overlay_id` is `Some`) to the
/// running `omniput-overlay` instance on the default socket.
pub fn send_toggle_to_running_instance(overlay_id: Option<&str>) -> io::Result<()> {
    let path = toggle_socket_path();
    match overlay_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => send_control_command(&path, &format!("toggle {id}")),
        None => send_control_command(&path, "toggle"),
    }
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
                    let mut buf = [0u8; 256];
                    if let Ok(n) = stream.read(&mut buf)
                        && let Ok(text) = std::str::from_utf8(&buf[..n])
                        && let Some(cmd) = crate::control::parse_control_command(text)
                    {
                        cmds.push(cmd);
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
    windows: Rc<RefCell<VecDeque<Rc<MinimalSoftwareWindow>>>>,
    start_time: Instant,
}

impl WaylandPlatform {
    fn new(windows: Rc<RefCell<VecDeque<Rc<MinimalSoftwareWindow>>>>) -> Self {
        Self {
            windows,
            start_time: Instant::now(),
        }
    }
}

impl Platform for WaylandPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        let sw = self
            .windows
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer));
        Ok(sw as Rc<dyn WindowAdapter>)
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
    Pinned(u64),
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
            let buffer =
                pool.create_buffer(0, w, h, stride, wl_shm::Format::Argb8888, qh, (kind, idx));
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

    fn present(&mut self, surface: &wl_surface::WlSurface, argb_bytes: &[u8]) -> io::Result<()> {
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
    PinnedResizeStep {
        overlay_id: String,
        width: i32,
        height: i32,
    },
    EscapePressed,
}

struct ActiveSurface {
    wl_surface: wl_surface::WlSurface,
    viewport: Option<wp_viewport::WpViewport>,
    layer_surface: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    shm: ShmRing,
    configured: bool,
    width: u32,
    height: u32,
    scale_factor: f32,
    phys_width: u32,
    phys_height: u32,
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
        if let Some(vp) = self.viewport.as_ref() {
            vp.set_destination(w as i32, h as i32);
        }
        let (phys_w, phys_h) = logical_to_physical_size(w, h, self.scale_factor);
        self.phys_width = phys_w;
        self.phys_height = phys_h;
        let expected_len = (phys_w * phys_h) as usize;
        if self.shm.width != phys_w as i32
            || self.shm.height != phys_h as i32
            || self.pixel_buf.len() != expected_len
        {
            self.pixel_buf
                .resize(expected_len, PremultipliedRgbaColor::default());
            self.argb_bytes.resize(expected_len * 4, 0);
            if let Ok(new_ring) = ShmRing::new(shm, qh, kind, phys_w, phys_h) {
                let old_ring = std::mem::replace(&mut self.shm, new_ring);
                old_ring.destroy();
            }
        }
    }

    fn render_and_present(&mut self, sw_window: &Rc<MinimalSoftwareWindow>) {
        if !self.configured {
            return;
        }
        let stride_px = self.phys_width as usize;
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
        if let Some(vp) = self.viewport {
            vp.destroy();
        }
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
#[derive(Debug, Clone, PartialEq)]
struct PinnedDragSession {
    overlay_id: String,
    start_origin: (i32, i32),
    current_origin: (i32, i32),
    start_parent_cursor: (f32, f32),
    work_area: (i32, i32, i32, i32),
    surface_size: (i32, i32),
    moved_past_threshold: bool,
}

impl PinnedDragSession {
    fn new(
        overlay_id: String,
        start_parent_cursor: (f32, f32),
        start_origin: (i32, i32),
        work_area: (i32, i32, i32, i32),
        surface_size: (i32, i32),
    ) -> Self {
        Self {
            overlay_id,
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
        let clamped = clamp_top_left_origin(
            raw,
            self.surface_size.0,
            self.surface_size.1,
            self.work_area,
        );
        if clamped != self.current_origin {
            self.current_origin = clamped;
            Some(clamped)
        } else {
            None
        }
    }
}

/// Tracks an active 8-edge/corner resize session of a Wayland pinned HUD.
#[derive(Debug, Clone, PartialEq)]
struct PinnedResizeSession {
    overlay_id: String,
    edge: ResizeEdge,
    start_rect: (i32, i32, i32, i32),
    current_rect: (i32, i32, i32, i32),
    start_parent_cursor: (f32, f32),
    min_size: (i32, i32),
    max_size: (i32, i32),
    work_area: (i32, i32, i32, i32),
    resized: bool,
}

impl PinnedResizeSession {
    #[allow(clippy::too_many_arguments)]
    fn new(
        overlay_id: String,
        edge: ResizeEdge,
        start_parent_cursor: (f32, f32),
        start_rect: (i32, i32, i32, i32),
        min_size: (i32, i32),
        max_size: (i32, i32),
        work_area: (i32, i32, i32, i32),
    ) -> Self {
        Self {
            overlay_id,
            edge,
            start_rect,
            current_rect: start_rect,
            start_parent_cursor,
            min_size,
            max_size,
            work_area,
            resized: false,
        }
    }

    fn step_parent_motion(&mut self, parent_x: f32, parent_y: f32) -> Option<(i32, i32, i32, i32)> {
        let dx = (parent_x - self.start_parent_cursor.0).round() as i32;
        let dy = (parent_y - self.start_parent_cursor.1).round() as i32;
        let next = compute_resized_rect(
            self.start_rect,
            self.edge,
            dx,
            dy,
            self.min_size,
            self.max_size,
            self.work_area,
        );
        if next != self.current_rect {
            self.current_rect = next;
            self.resized = true;
            Some(next)
        } else {
            None
        }
    }
}

/// Active pointer interaction (move or resize) on a Wayland pinned HUD.
#[derive(Debug, Clone, PartialEq)]
enum PinnedInteraction {
    Move(PinnedDragSession),
    Resize(PinnedResizeSession),
}

impl PinnedInteraction {
    fn overlay_id(&self) -> &str {
        match self {
            Self::Move(d) => &d.overlay_id,
            Self::Resize(r) => &r.overlay_id,
        }
    }
}

/// Maps a [`ResizeEdge`] to its corresponding Wayland `wp_cursor_shape_device_v1::Shape`.
pub(crate) fn cursor_shape_for_resize_edge(edge: ResizeEdge) -> CursorShape {
    match edge {
        ResizeEdge::N | ResizeEdge::S => CursorShape::NsResize,
        ResizeEdge::E | ResizeEdge::W => CursorShape::EwResize,
        ResizeEdge::NW | ResizeEdge::SE => CursorShape::NwseResize,
        ResizeEdge::NE | ResizeEdge::SW => CursorShape::NeswResize,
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
    instance_id: u64,
    parent_surface: wl_surface::WlSurface,
    layer_surface: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    parent_viewport: wp_viewport::WpViewport,
    _parent_memfd: Memfd,
    parent_buffer: wl_buffer::WlBuffer,
    child_surface: wl_surface::WlSurface,
    child_viewport: wp_viewport::WpViewport,
    subsurface: wl_subsurface::WlSubsurface,
    shm: ShmRing,
    configured: bool,
    output_width: u32,
    output_height: u32,
    hud_width: u32,
    hud_height: u32,
    scale_factor: f32,
    phys_width: u32,
    phys_height: u32,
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
        query_hyprland_focused_work_area().unwrap_or((
            0,
            0,
            self.output_width as i32,
            self.output_height as i32,
        ))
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
        self.child_viewport.set_destination(w as i32, h as i32);
        let (phys_w, phys_h) = logical_to_physical_size(w, h, self.scale_factor);
        self.phys_width = phys_w;
        self.phys_height = phys_h;
        let expected_len = (phys_w * phys_h) as usize;
        if self.shm.width != phys_w as i32
            || self.shm.height != phys_h as i32
            || self.pixel_buf.len() != expected_len
        {
            self.pixel_buf
                .resize(expected_len, PremultipliedRgbaColor::default());
            self.argb_bytes.resize(expected_len * 4, 0);
            if let Ok(new_ring) =
                ShmRing::new(shm, qh, SurfaceKind::Pinned(self.instance_id), phys_w, phys_h)
            {
                let old_ring = std::mem::replace(&mut self.shm, new_ring);
                old_ring.destroy();
            }
        }
    }

    fn render_and_present(&mut self, sw_window: &Rc<MinimalSoftwareWindow>) {
        if !self.configured {
            return;
        }
        let stride_px = self.phys_width as usize;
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
        self.child_viewport.destroy();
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
    pinned: BTreeMap<String, PinnedSubsurfaceHost>,
    next_pinned_instance_id: u64,
    pinned_interaction: Option<PinnedInteraction>,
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
            pinned: BTreeMap::new(),
            next_pinned_instance_id: 1,
            pinned_interaction: None,
            pending: Vec::new(),
        }
    }

    fn pinned_id_for_instance(&self, instance_id: u64) -> Option<String> {
        self.pinned
            .iter()
            .find(|(_, host)| host.instance_id == instance_id)
            .map(|(id, _)| id.clone())
    }

    fn pinned_by_instance(&self, instance_id: u64) -> Option<&PinnedSubsurfaceHost> {
        self.pinned
            .values()
            .find(|host| host.instance_id == instance_id)
    }

    fn pinned_by_instance_mut(&mut self, instance_id: u64) -> Option<&mut PinnedSubsurfaceHost> {
        self.pinned
            .values_mut()
            .find(|host| host.instance_id == instance_id)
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

    fn effective_scale_factor(&self) -> f32 {
        if self.viewporter.is_some() {
            query_hyprland_scale_factor()
        } else {
            1.0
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
        let scale_factor = self.effective_scale_factor();
        let compositor = self
            .compositor
            .as_ref()
            .ok_or("missing Wayland wl_compositor global")?;
        let shm = self.shm.as_ref().ok_or("missing Wayland wl_shm global")?;
        let layer_shell = self
            .layer_shell
            .as_ref()
            .ok_or("missing Wayland zwlr_layer_shell_v1 global")?;

        let w = width.max(1);
        let h = height.max(1);
        let (phys_w, phys_h) = logical_to_physical_size(w, h, scale_factor);
        let wl_surface = compositor.create_surface(qh, ());
        let viewport = self.viewporter.as_ref().map(|vp| {
            let v = vp.get_viewport(&wl_surface, qh, ());
            v.set_destination(w as i32, h as i32);
            v
        });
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

        let ring = ShmRing::new(shm, qh, SurfaceKind::Popup, phys_w, phys_h)
            .map_err(|err| format!("failed to allocate popup wl_shm ring: {err}"))?;
        let pixel_len = (phys_w * phys_h) as usize;

        self.popup = Some(ActiveSurface {
            wl_surface,
            viewport,
            layer_surface,
            shm: ring,
            configured: false,
            width: w,
            height: h,
            scale_factor,
            phys_width: phys_w,
            phys_height: phys_h,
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
    #[allow(clippy::too_many_arguments)]
    fn open_pinned_surface(
        &mut self,
        qh: &QueueHandle<Self>,
        overlay_id: &str,
        width: u32,
        height: u32,
        anchor: PinnedAnchor,
        margin: u32,
        saved_pos: Option<PinnedPosition>,
    ) -> Result<u64, String> {
        self.close_pinned_surface(overlay_id);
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
        let shm = self.shm.as_ref().ok_or("missing Wayland wl_shm global")?;
        let layer_shell = self
            .layer_shell
            .as_ref()
            .ok_or("missing Wayland zwlr_layer_shell_v1 global")?;

        let instance_id = self.next_pinned_instance_id;
        self.next_pinned_instance_id = self.next_pinned_instance_id.wrapping_add(1);
        let surface_kind = SurfaceKind::Pinned(instance_id);

        let w = width.max(1);
        let h = height.max(1);
        let scale_factor = query_hyprland_scale_factor();
        let (phys_w, phys_h) = logical_to_physical_size(w, h, scale_factor);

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
            (surface_kind, usize::MAX),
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
            surface_kind,
        );

        layer_surface.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
        layer_surface.set_size(0, 0);
        layer_surface.set_exclusive_zone(-1);
        // Critical: pinned HUD must never steal keyboard focus.
        layer_surface.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer_surface.set_margin(0, 0, 0, 0);

        let child_surface = compositor.create_surface(qh, ());
        let child_viewport = viewporter.get_viewport(&child_surface, qh, ());
        child_viewport.set_destination(w as i32, h as i32);
        // Empty input region on child so all pointer events stay on the fixed parent.
        let empty_region = compositor.create_region(qh, ());
        child_surface.set_input_region(Some(&empty_region));
        empty_region.destroy();

        let subsurface = subcompositor.get_subsurface(&child_surface, &parent_surface, qh, ());
        subsurface.set_sync();

        parent_surface.commit();

        let ring = ShmRing::new(shm, qh, surface_kind, phys_w, phys_h)
            .map_err(|err| format!("failed to allocate pinned wl_shm ring: {err}"))?;
        let pixel_len = (phys_w * phys_h) as usize;

        self.pinned.insert(
            overlay_id.to_string(),
            PinnedSubsurfaceHost {
                instance_id,
                parent_surface,
                layer_surface,
                parent_viewport,
                _parent_memfd: parent_memfd,
                parent_buffer,
                child_surface,
                child_viewport,
                subsurface,
                shm: ring,
                configured: false,
                output_width: 1920,
                output_height: 1080,
                hud_width: w,
                hud_height: h,
                scale_factor,
                phys_width: phys_w,
                phys_height: phys_h,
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
            },
        );
        Ok(instance_id)
    }

    fn begin_pinned_drag(&mut self, session: PinnedDragSession) {
        self.pinned_interaction = Some(PinnedInteraction::Move(session));
        self.set_cursor_shape(CursorShape::Grabbing);
    }

    fn begin_pinned_resize(&mut self, session: PinnedResizeSession) {
        let shape = cursor_shape_for_resize_edge(session.edge);
        self.pinned_interaction = Some(PinnedInteraction::Resize(session));
        self.set_cursor_shape(shape);
    }

    fn cancel_pinned_interaction_for(&mut self, overlay_id: &str) -> bool {
        if self
            .pinned_interaction
            .as_ref()
            .is_some_and(|i| i.overlay_id() == overlay_id)
        {
            self.pinned_interaction = None;
            true
        } else {
            false
        }
    }

    fn finish_pinned_input_region(&self, overlay_id: &str, qh: &QueueHandle<Self>) {
        if let (Some(compositor), Some(pinned)) =
            (self.compositor.as_ref(), self.pinned.get(overlay_id))
        {
            pinned.apply_input_region(compositor, qh);
            pinned.parent_surface.commit();
        }
    }

    fn close_pinned_surface(&mut self, overlay_id: &str) {
        self.cancel_pinned_interaction_for(overlay_id);
        if let Some(active) = self.pinned.remove(overlay_id) {
            active.destroy();
        }
    }

    fn close_all_pinned_surfaces(&mut self) {
        self.pinned_interaction = None;
        for (_, active) in std::mem::take(&mut self.pinned) {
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
                    state.shm =
                        Some(registry.bind::<wl_shm::WlShm, _, _>(name, version.min(1), qh, ()));
                }
                "wl_seat" if state.seat.is_none() => {
                    state.seat =
                        Some(registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(7), qh, ()));
                }
                "zwlr_layer_shell_v1" if state.layer_shell.is_none() => {
                    state.layer_shell = Some(
                        registry.bind::<zwlr_layer_shell_v1::ZwlrLayerShellV1, _, _>(
                            name,
                            version.min(4),
                            qh,
                            (),
                        ),
                    );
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
                    for pinned in state.pinned.values_mut() {
                        pinned.pointer_inside = false;
                    }
                    state.pending.push(PendingEvent::PointerMoved {
                        kind: SurfaceKind::Popup,
                        x,
                        y,
                    });
                } else {
                    let mut entered: Option<(u64, f32, f32)> = None;
                    for pinned in state.pinned.values_mut() {
                        if pinned.parent_surface == surface {
                            pinned.pointer_inside = true;
                            pinned.parent_pointer_pos = (x, y);
                            let lx = x - pinned.hud_x as f32;
                            let ly = y - pinned.hud_y as f32;
                            pinned.hud_pointer_pos = (lx, ly);
                            entered = Some((pinned.instance_id, lx, ly));
                        } else {
                            pinned.pointer_inside = false;
                        }
                    }
                    if let Some((inst_id, lx, ly)) = entered {
                        if let Some(popup) = state.popup.as_mut() {
                            popup.pointer_inside = false;
                        }
                        state.pending.push(PendingEvent::PointerMoved {
                            kind: SurfaceKind::Pinned(inst_id),
                            x: lx,
                            y: ly,
                        });
                    }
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
                } else if let Some(interaction) = state.pinned_interaction.as_mut() {
                    match interaction {
                        PinnedInteraction::Move(drag) => {
                            if let Some(pinned) = state.pinned.get_mut(&drag.overlay_id) {
                                pinned.parent_pointer_pos = (x, y);
                                if let Some((new_left, new_top)) = drag.step_parent_motion(x, y) {
                                    pinned.hud_x = new_left;
                                    pinned.hud_y = new_top;
                                    pinned.subsurface.set_position(new_left, new_top);
                                    pinned.parent_surface.commit();
                                }
                                pinned.hud_pointer_pos =
                                    (x - pinned.hud_x as f32, y - pinned.hud_y as f32);
                            }
                        }
                        PinnedInteraction::Resize(resize) => {
                            if let Some(pinned) = state.pinned.get_mut(&resize.overlay_id) {
                                pinned.parent_pointer_pos = (x, y);
                                if let Some((_, _, new_w, new_h)) = resize.step_parent_motion(x, y)
                                {
                                    // Coalesce consecutive resize steps for smooth high-rate pointer motion.
                                    if let Some(PendingEvent::PinnedResizeStep {
                                        overlay_id,
                                        width,
                                        height,
                                    }) = state.pending.last_mut()
                                        && *overlay_id == resize.overlay_id
                                    {
                                        *width = new_w;
                                        *height = new_h;
                                    } else {
                                        state.pending.push(PendingEvent::PinnedResizeStep {
                                            overlay_id: resize.overlay_id.clone(),
                                            width: new_w,
                                            height: new_h,
                                        });
                                    }
                                }
                                pinned.hud_pointer_pos =
                                    (x - pinned.hud_x as f32, y - pinned.hud_y as f32);
                            }
                        }
                    }
                } else if let Some(pinned) = state.pinned.values_mut().find(|p| p.pointer_inside) {
                    pinned.parent_pointer_pos = (x, y);
                    let lx = x - pinned.hud_x as f32;
                    let ly = y - pinned.hud_y as f32;
                    pinned.hud_pointer_pos = (lx, ly);
                    state.pending.push(PendingEvent::PointerMoved {
                        kind: SurfaceKind::Pinned(pinned.instance_id),
                        x: lx,
                        y: ly,
                    });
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
                } else if let Some(pinned) = state
                    .pinned
                    .values_mut()
                    .find(|p| p.parent_surface == surface)
                {
                    pinned.pointer_inside = false;
                    state.pending.push(PendingEvent::PointerExited(
                        SurfaceKind::Pinned(pinned.instance_id),
                    ));
                }
            }
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(btn_state),
                ..
            } => {
                let target = if state.popup.as_ref().is_some_and(|p| p.pointer_inside) {
                    Some(SurfaceKind::Popup)
                } else if let Some(interaction) = state.pinned_interaction.as_ref()
                    && let Some(pinned) = state.pinned.get(interaction.overlay_id())
                {
                    Some(SurfaceKind::Pinned(pinned.instance_id))
                } else {
                    state
                        .pinned
                        .values()
                        .find(|p| p.pointer_inside)
                        .map(|p| SurfaceKind::Pinned(p.instance_id))
                };
                if let Some(kind) = target {
                    let pressed = btn_state == wl_pointer::ButtonState::Pressed;
                    if button == BTN_LEFT {
                        state.pending.push(PendingEvent::PointerButton {
                            kind,
                            pressed,
                            right_click: false,
                        });
                    } else if button == BTN_RIGHT {
                        state.pending.push(PendingEvent::PointerButton {
                            kind,
                            pressed,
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
                    SurfaceKind::Pinned(inst_id) => {
                        let compositor = state.compositor.clone();
                        if let Some(pinned) = state.pinned_by_instance_mut(inst_id) {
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
                            let hud_w = pinned.hud_width;
                            let hud_h = pinned.hud_height;
                            state.pending.push(PendingEvent::Configured {
                                kind: SurfaceKind::Pinned(inst_id),
                                width: hud_w,
                                height: hud_h,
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
                SurfaceKind::Pinned(inst_id) => {
                    if data.1 != usize::MAX
                        && let Some(pinned) = state.pinned_by_instance_mut(inst_id)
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
#[derive(Debug, Clone, PartialEq, Eq)]
enum DesiredOpen {
    Closed,
    /// Summoned via `--toggle` / `"toggle"` / `"open"` / `--open-now` (`MenuMode::Toggle`).
    Toggle(Option<String>),
    /// Summoned via `"press"` from `omniput-inputd` (`MenuMode::Pending` hybrid hold/toggle).
    Hybrid(Option<String>),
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

#[derive(Debug, Clone)]
enum PinnedUiAction {
    DragStart(String),
    DragEnd(String),
    ToggleLock(String),
    OpenSettings(String),
    ResetGeometry(String),
    Close(String),
}

struct PinnedOverlayUi {
    sw_window: Rc<MinimalSoftwareWindow>,
    ui: GridOverlay,
    layout: Rc<RefCell<Option<GridLayout>>>,
    sections: Vec<OverlaySection>,
    style: OverlayStyle,
    columns: u32,
    grid: GridOverlayConfig,
    anchor: PinnedAnchor,
    margin: u32,
    locked: bool,
    spec: Option<PinnedSurfaceSpec>,
    last_grip_click: Option<Instant>,
}

fn is_point_on_tile(layout: &Option<GridLayout>, x: f32, y: f32) -> bool {
    layout.as_ref().is_some_and(|l| {
        l.tiles
            .iter()
            .any(|t| x >= t.x && x <= t.x + t.width && y >= t.y && y <= t.y + t.height)
    })
}

/// Computes the appropriate Wayland cursor shape for pointer position `(x, y)`
/// inside a pinned HUD.
#[allow(clippy::too_many_arguments)]
fn pinned_cursor_shape(
    interaction: Option<&PinnedInteraction>,
    overlay_id: &str,
    locked: bool,
    layout: &Option<GridLayout>,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
) -> CursorShape {
    if let Some(active) = interaction
        && active.overlay_id() == overlay_id
    {
        return match active {
            PinnedInteraction::Move(_) => CursorShape::Grabbing,
            PinnedInteraction::Resize(r) => cursor_shape_for_resize_edge(r.edge),
        };
    }
    if is_point_on_pinned_chrome_buttons(x, y, width, locked) || is_point_on_tile(layout, x, y) {
        return CursorShape::Pointer;
    }
    if locked {
        return CursorShape::Default;
    }
    if let Some(edge) = hit_test_pinned_resize_edge(x, y, width, height, false) {
        return cursor_shape_for_resize_edge(edge);
    }
    CursorShape::Grab
}

fn resolve_popup_entry(
    cfg: &OverlayConfig,
    requested_id: Option<&str>,
) -> Option<OverlayEntryConfig> {
    let mut popups = cfg
        .resolved_overlays()
        .into_iter()
        .filter(|e| e.enabled && e.mode == OverlayMode::Popup);
    if let Some(id) = requested_id {
        popups.find(|e| e.id == id)
    } else {
        popups.next()
    }
}

fn resolve_pinned_entry(
    cfg: &OverlayConfig,
    pin_now: bool,
    requested_id: &str,
) -> Option<OverlayEntryConfig> {
    let mut pinned: Vec<OverlayEntryConfig> = cfg
        .resolved_overlays()
        .into_iter()
        .filter(|e| e.enabled && e.mode == OverlayMode::Pinned)
        .collect();
    if pinned.is_empty() && pin_now {
        pinned.push(cfg.fallback_pinned_entry());
    }
    pinned.into_iter().find(|e| e.id == requested_id)
}

/// Applies a toggle or open command targeting `requested_id` if it matches a
/// configured pinned HUD. Returns `Some(changed)` when `requested_id` is a
/// pinned entry, or `None` when it is not (so the caller can fall through to
/// popup resolution).
fn apply_pinned_toggle_command(
    cfg: &OverlayConfig,
    pin_now: bool,
    overlay_state: &mut OverlayState,
    requested_id: &str,
    open_only: bool,
) -> Option<bool> {
    resolve_pinned_entry(cfg, pin_now, requested_id)?;
    let was_hidden = overlay_state.is_pinned_hidden(requested_id);
    if open_only {
        if was_hidden {
            overlay_state.set_hidden(requested_id, false);
            Some(true)
        } else {
            Some(false)
        }
    } else {
        overlay_state.set_hidden(requested_id, !was_hidden);
        Some(true)
    }
}

fn dispatch_overlay_action(
    action: OverlayAction,
    ipc_override: Option<IpcEndpoint>,
    sock_path: PathBuf,
    pending_overlay_toggles: &Rc<RefCell<Vec<String>>>,
) {
    match action {
        OverlayAction::ToggleOverlay(target_id) => {
            pending_overlay_toggles.borrow_mut().push(target_id);
        }
        other => {
            ipc::execute_action_with_callback(ipc_override, other, move || {
                let _ = send_control_command(&sock_path, "refresh");
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn create_pinned_overlay_ui(
    platform_queue: &Rc<RefCell<VecDeque<Rc<MinimalSoftwareWindow>>>>,
    overlay_id: &str,
    width: u32,
    height: u32,
    ipc_override: Option<IpcEndpoint>,
    sock_path: PathBuf,
    pinned_ui_actions: &Rc<RefCell<Vec<PinnedUiAction>>>,
    pending_overlay_toggles: &Rc<RefCell<Vec<String>>>,
) -> Result<PinnedOverlayUi, slint::PlatformError> {
    let sw_window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    sw_window.set_size(PhysicalSize::new(width.max(1), height.max(1)));
    platform_queue.borrow_mut().push_back(Rc::clone(&sw_window));
    let ui = GridOverlay::new()?;
    let resolved_theme = crate::theme::resolve_system();
    crate::theme::apply_to_window(&ui, &resolved_theme);

    let layout: Rc<RefCell<Option<GridLayout>>> = Rc::new(RefCell::new(None));

    // Pinned HUD callbacks: execute action without closing and refresh live state.
    {
        let layout_rc = Rc::clone(&layout);
        let ipc_ov = ipc_override;
        let wake_sock = sock_path;
        let toggles = Rc::clone(pending_overlay_toggles);
        ui.on_tile_clicked(move |idx| {
            let action = layout_rc
                .borrow()
                .as_ref()
                .and_then(|l| usize::try_from(idx).ok().and_then(|i| l.action_at(i)));
            if let Some(action) = action {
                dispatch_overlay_action(action, ipc_ov.clone(), wake_sock.clone(), &toggles);
            }
        });
    }

    // Pinned HUD drag & chrome callbacks.
    {
        let actions = Rc::clone(pinned_ui_actions);
        let id = overlay_id.to_string();
        ui.on_drag_started(move |_x, _y| {
            actions
                .borrow_mut()
                .push(PinnedUiAction::DragStart(id.clone()));
        });
    }
    {
        let actions = Rc::clone(pinned_ui_actions);
        let id = overlay_id.to_string();
        ui.on_drag_ended(move || {
            actions
                .borrow_mut()
                .push(PinnedUiAction::DragEnd(id.clone()));
        });
    }
    {
        let actions = Rc::clone(pinned_ui_actions);
        let id = overlay_id.to_string();
        ui.on_toggle_lock_requested(move || {
            actions
                .borrow_mut()
                .push(PinnedUiAction::ToggleLock(id.clone()));
        });
    }
    {
        let actions = Rc::clone(pinned_ui_actions);
        let id = overlay_id.to_string();
        ui.on_open_settings_requested(move || {
            actions
                .borrow_mut()
                .push(PinnedUiAction::OpenSettings(id.clone()));
        });
    }
    {
        let actions = Rc::clone(pinned_ui_actions);
        let id = overlay_id.to_string();
        ui.on_reset_geometry_requested(move || {
            actions
                .borrow_mut()
                .push(PinnedUiAction::ResetGeometry(id.clone()));
        });
    }
    {
        let actions = Rc::clone(pinned_ui_actions);
        let id = overlay_id.to_string();
        ui.on_close_requested(move || {
            actions.borrow_mut().push(PinnedUiAction::Close(id.clone()));
        });
    }

    Ok(PinnedOverlayUi {
        sw_window,
        ui,
        layout,
        sections: Vec::new(),
        style: OverlayStyle::SectionedGrid,
        columns: 2,
        grid: GridOverlayConfig::default(),
        anchor: PinnedAnchor::BottomRight,
        margin: 16,
        locked: false,
        spec: None,
        last_grip_click: None,
    })
}

/// Runs the native Linux Wayland `zwlr_layer_surface_v1` overlay loop supporting
/// multiple popups (radial / grid / sectioned_grid) and multiple simultaneous
/// non-focus-stealing pinned HUD surfaces.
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
    let pie_geom = PieGeometry::default();
    let pie_w = pie_geom.canvas_width.round().max(1.0) as u32;
    let pie_h = pie_geom.canvas_height.round().max(1.0) as u32;

    let popup_radial_sw = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    popup_radial_sw.set_size(PhysicalSize::new(radial_size, radial_size));
    let popup_pie_sw = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    popup_pie_sw.set_size(PhysicalSize::new(pie_w, pie_h));
    let popup_grid_sw = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    popup_grid_sw.set_size(PhysicalSize::new(240, 160));

    let platform_queue: Rc<RefCell<VecDeque<Rc<MinimalSoftwareWindow>>>> = Rc::new(RefCell::new(
        VecDeque::from(vec![
            Rc::clone(&popup_radial_sw),
            Rc::clone(&popup_pie_sw),
            Rc::clone(&popup_grid_sw),
        ]),
    ));

    slint::platform::set_platform(Box::new(WaylandPlatform::new(Rc::clone(&platform_queue))))
        .expect("failed to install Slint Wayland software platform");

    let popup_radial_ui = RadialOverlay::new().expect("failed to create RadialOverlay");
    let popup_pie_ui = PieOverlay::new().expect("failed to create PieOverlay");
    let popup_grid_ui = GridOverlay::new().expect("failed to create popup GridOverlay");

    let resolved_theme = crate::theme::resolve_system();
    crate::theme::apply_to_window(&popup_radial_ui, &resolved_theme);
    crate::theme::apply_to_window(&popup_pie_ui, &resolved_theme);
    crate::theme::apply_to_window(&popup_grid_ui, &resolved_theme);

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
        ipc::spawn_module_worker(ipc_override.clone(), move |cfg, _hotkeys| {
            if let Ok(mut guard) = cfg_arc.lock() {
                *guard = cfg;
            }
            let _ = send_control_command(&wake_sock, "reload");
        });
    }

    let controller = Rc::new(RefCell::new(OverlayController::new(ipc_override.clone())));
    let popup_grid_layout: Rc<RefCell<Option<GridLayout>>> = Rc::new(RefCell::new(None));
    let pending_overlay_toggles: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let desired_open = Rc::new(RefCell::new(if open_now {
        DesiredOpen::Toggle(None)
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
            if c.on_pointer_moved(dx, dy) {
                c.sync_ui(&w);
            } else {
                c.sync_radial_arc(&w);
            }
        });
    }

    {
        let ctrl = Rc::clone(&controller);
        let weak = popup_radial_ui.as_weak();
        let desired = Rc::clone(&desired_open);
        let wake_sock = sock_path.clone();
        let toggles = Rc::clone(&pending_overlay_toggles);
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
                        dispatch_overlay_action(
                            action,
                            c.ipc_override.clone(),
                            wake_sock.clone(),
                            &toggles,
                        );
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
                DesiredOpen::Toggle(None)
            } else {
                DesiredOpen::Closed
            };
        });
    }

    // Pie popup callbacks.
    {
        let ctrl = Rc::clone(&controller);
        let weak = popup_pie_ui.as_weak();
        popup_pie_ui.on_pointer_moved(move |dx, dy| {
            let Some(w) = weak.upgrade() else {
                return;
            };
            let mut c = ctrl.borrow_mut();
            if c.on_pointer_moved(dx, dy) {
                c.sync_pie_ui(&w);
            } else {
                c.sync_pie_arc(&w);
            }
        });
    }

    {
        let ctrl = Rc::clone(&controller);
        let weak = popup_pie_ui.as_weak();
        let desired = Rc::clone(&desired_open);
        let wake_sock = sock_path.clone();
        let toggles = Rc::clone(&pending_overlay_toggles);
        popup_pie_ui.on_pointer_clicked(move |dx, dy| {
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
                SessionOutcome::StayOpen => c.sync_pie_ui(&w),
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
                        dispatch_overlay_action(
                            action,
                            c.ipc_override.clone(),
                            wake_sock.clone(),
                            &toggles,
                        );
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
        popup_pie_ui.on_cancel_requested(move || {
            let mut c = ctrl.borrow_mut();
            c.session = None;
            c.opened_at = None;
            *desired.borrow_mut() = DesiredOpen::Closed;
        });
    }

    // Grid popup callbacks.
    {
        let layout_rc = Rc::clone(&popup_grid_layout);
        let desired = Rc::clone(&desired_open);
        let ipc_ov = ipc_override.clone();
        let wake_sock = sock_path.clone();
        let toggles = Rc::clone(&pending_overlay_toggles);
        popup_grid_ui.on_tile_clicked(move |idx| {
            let action = layout_rc
                .borrow()
                .as_ref()
                .and_then(|l| usize::try_from(idx).ok().and_then(|i| l.action_at(i)));
            *desired.borrow_mut() = DesiredOpen::Closed;
            if let Some(action) = action {
                dispatch_overlay_action(action, ipc_ov.clone(), wake_sock.clone(), &toggles);
            }
        });
    }

    {
        let desired = Rc::clone(&desired_open);
        popup_grid_ui.on_cancel_requested(move || {
            *desired.borrow_mut() = DesiredOpen::Closed;
        });
    }

    let pinned_ui_actions: Rc<RefCell<Vec<PinnedUiAction>>> = Rc::new(RefCell::new(Vec::new()));
    let mut pinned_uis: BTreeMap<String, PinnedOverlayUi> = BTreeMap::new();
    let mut overlay_state: OverlayState = state::load_overlay_state();
    let mut hovered_pinned_id: Option<String> = None;

    let mut current_cfg = OverlayConfig::default();
    let mut active_popup_id: Option<String> = None;
    let mut popup_active_style: Option<OverlayStyle> = None;
    let mut pinned_needs_refresh = true;

    loop {
        slint::platform::update_timers_and_animations();

        // 1. Handle control commands received over the local Unix socket.
        for cmd in toggle_server.try_accept_commands() {
            match cmd {
                ToggleCommand::Toggle(req_id) => {
                    if let Some(id) = req_id.as_deref()
                        && let Some(changed) = apply_pinned_toggle_command(
                            &current_cfg,
                            pin_now,
                            &mut overlay_state,
                            id,
                            false,
                        )
                    {
                        if changed {
                            state::save_overlay_state(&overlay_state);
                            pinned_needs_refresh = true;
                        }
                    } else {
                        let target_id =
                            resolve_popup_entry(&current_cfg, req_id.as_deref()).map(|e| e.id);
                        let mut d = desired_open.borrow_mut();
                        let currently_open = *d != DesiredOpen::Closed || state.popup.is_some();
                        if currently_open
                            && (req_id.is_none()
                                || active_popup_id.as_deref() == target_id.as_deref())
                        {
                            *d = DesiredOpen::Closed;
                        } else if let Some(id) = target_id {
                            *d = DesiredOpen::Toggle(Some(id));
                        }
                    }
                }
                ToggleCommand::Open(req_id) => {
                    if let Some(id) = req_id.as_deref()
                        && let Some(changed) = apply_pinned_toggle_command(
                            &current_cfg,
                            pin_now,
                            &mut overlay_state,
                            id,
                            true,
                        )
                    {
                        if changed {
                            state::save_overlay_state(&overlay_state);
                            pinned_needs_refresh = true;
                        }
                    } else if let Some(entry) = resolve_popup_entry(&current_cfg, req_id.as_deref())
                    {
                        *desired_open.borrow_mut() = DesiredOpen::Toggle(Some(entry.id));
                    }
                }
                ToggleCommand::Show(req_id) => {
                    if crate::control::apply_pinned_set_hidden(
                        &current_cfg,
                        pin_now,
                        &mut overlay_state,
                        &req_id,
                        false,
                    ) == Some(true)
                    {
                        state::save_overlay_state(&overlay_state);
                        pinned_needs_refresh = true;
                    }
                }
                ToggleCommand::Hide(req_id) => {
                    if crate::control::apply_pinned_set_hidden(
                        &current_cfg,
                        pin_now,
                        &mut overlay_state,
                        &req_id,
                        true,
                    ) == Some(true)
                    {
                        state::save_overlay_state(&overlay_state);
                        pinned_needs_refresh = true;
                    }
                }
                ToggleCommand::ShowAllPinned => {
                    if crate::control::apply_pinned_set_all_hidden(
                        &current_cfg,
                        pin_now,
                        &mut overlay_state,
                        false,
                    ) {
                        state::save_overlay_state(&overlay_state);
                        pinned_needs_refresh = true;
                    }
                }
                ToggleCommand::HideAllPinned => {
                    if crate::control::apply_pinned_set_all_hidden(
                        &current_cfg,
                        pin_now,
                        &mut overlay_state,
                        true,
                    ) {
                        state::save_overlay_state(&overlay_state);
                        pinned_needs_refresh = true;
                    }
                }
                ToggleCommand::ToggleAllPinned => {
                    if crate::control::apply_pinned_toggle_all(
                        &current_cfg,
                        pin_now,
                        &mut overlay_state,
                    ) {
                        state::save_overlay_state(&overlay_state);
                        pinned_needs_refresh = true;
                    }
                }
                ToggleCommand::Close => {
                    *desired_open.borrow_mut() = DesiredOpen::Closed;
                }
                ToggleCommand::Press(req_id) => {
                    let target_id =
                        resolve_popup_entry(&current_cfg, req_id.as_deref()).map(|e| e.id);
                    let mut d = desired_open.borrow_mut();
                    let currently_open = *d != DesiredOpen::Closed || state.popup.is_some();
                    if currently_open
                        && (req_id.is_none() || active_popup_id.as_deref() == target_id.as_deref())
                    {
                        *d = DesiredOpen::Closed;
                    } else if let Some(id) = target_id {
                        *d = DesiredOpen::Hybrid(Some(id));
                    }
                }
                ToggleCommand::Release(req_id) => {
                    let matches_active = req_id.is_none()
                        || active_popup_id.as_deref() == req_id.as_deref();
                    if matches_active
                        && matches!(
                            popup_active_style,
                            Some(OverlayStyle::Radial | OverlayStyle::Pie)
                        )
                    {
                        let result = controller.borrow_mut().on_hotkey_released();
                        if let Some((outcome, action)) = result {
                            match outcome {
                                SessionOutcome::StayOpen => match popup_active_style {
                                    Some(OverlayStyle::Pie) => {
                                        controller.borrow().sync_pie_ui(&popup_pie_ui);
                                        popup_pie_sw.request_redraw();
                                    }
                                    _ => {
                                        controller.borrow().sync_ui(&popup_radial_ui);
                                        popup_radial_sw.request_redraw();
                                    }
                                },
                                SessionOutcome::Confirm(_) => {
                                    *desired_open.borrow_mut() = DesiredOpen::Closed;
                                    if let Some(action) = action {
                                        let ipc_ov = controller.borrow().ipc_override.clone();
                                        dispatch_overlay_action(
                                            action,
                                            ipc_ov,
                                            sock_path.clone(),
                                            &pending_overlay_toggles,
                                        );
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
            let desired_snapshot = desired_open.borrow().clone();
            reconcile_popup_surface(
                &mut state,
                &qh,
                &popup_radial_sw,
                &popup_radial_ui,
                &popup_pie_sw,
                &popup_pie_ui,
                &popup_grid_sw,
                &popup_grid_ui,
                &controller,
                &popup_grid_layout,
                &mut active_popup_id,
                &mut popup_active_style,
                &desired_snapshot,
                &current_cfg,
            );
        }

        // 2. Reconcile popup and pinned layer surfaces.
        let desired_snapshot = desired_open.borrow().clone();
        reconcile_popup_surface(
            &mut state,
            &qh,
            &popup_radial_sw,
            &popup_radial_ui,
            &popup_pie_sw,
            &popup_pie_ui,
            &popup_grid_sw,
            &popup_grid_ui,
            &controller,
            &popup_grid_layout,
            &mut active_popup_id,
            &mut popup_active_style,
            &desired_snapshot,
            &current_cfg,
        );

        if pinned_needs_refresh {
            pinned_needs_refresh = false;
            sync_pinned_overlays(
                &mut state,
                &qh,
                &platform_queue,
                &mut pinned_uis,
                &current_cfg,
                &overlay_state,
                pin_now,
                ipc_override.as_ref(),
                &sock_path,
                &pinned_ui_actions,
                &pending_overlay_toggles,
                &mut hovered_pinned_id,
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
                            let scale = if let Some(shm) = state.shm.clone()
                                && let Some(active) = state.popup.as_mut()
                            {
                                active.ensure_buffer_size(&shm, &qh, SurfaceKind::Popup, w, h);
                                active.scale_factor
                            } else {
                                state.popup.as_ref().map_or(1.0, |p| p.scale_factor)
                            };
                            match popup_active_style {
                                Some(OverlayStyle::Radial) => {
                                    configure_sw_window_size(&popup_radial_sw, w, h, scale);
                                    popup_radial_sw.request_redraw();
                                }
                                Some(OverlayStyle::Pie) => {
                                    configure_sw_window_size(&popup_pie_sw, w, h, scale);
                                    popup_pie_sw.request_redraw();
                                }
                                Some(OverlayStyle::Grid | OverlayStyle::SectionedGrid) => {
                                    configure_sw_window_size(&popup_grid_sw, w, h, scale);
                                    popup_grid_sw.request_redraw();
                                }
                                None => {}
                            }
                        }
                        SurfaceKind::Pinned(inst_id) => {
                            let overlay_id = state.pinned_id_for_instance(inst_id);
                            let scale = if let Some(shm) = state.shm.clone()
                                && let Some(pinned) = state.pinned_by_instance_mut(inst_id)
                            {
                                pinned.ensure_hud_buffer_size(&shm, &qh, w, h);
                                pinned.scale_factor
                            } else {
                                state
                                    .pinned_by_instance(inst_id)
                                    .map_or(1.0, |p| p.scale_factor)
                            };
                            if let Some(id) = overlay_id
                                && let Some(pui) = pinned_uis.get(&id)
                            {
                                configure_sw_window_size(&pui.sw_window, w, h, scale);
                                pui.sw_window.request_redraw();
                            }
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
                PendingEvent::SurfaceClosed(SurfaceKind::Pinned(inst_id)) => {
                    if let Some(id) = state.pinned_id_for_instance(inst_id) {
                        if hovered_pinned_id.as_deref() == Some(id.as_str()) {
                            hovered_pinned_id = None;
                        }
                        if let Some(pui) = pinned_uis.get_mut(&id) {
                            pui.ui.set_panel_hovered(false);
                            pui.ui.set_interacting(false);
                            let _ = pui.ui.hide();
                            *pui.layout.borrow_mut() = None;
                            pui.spec = None;
                        }
                        state.close_pinned_surface(&id);
                    }
                }
                PendingEvent::PointerMoved { kind, x, y } => match kind {
                    SurfaceKind::Popup => {
                        if let Some(prev_id) = hovered_pinned_id.take()
                            && let Some(prev_ui) = pinned_uis.get(&prev_id)
                        {
                            prev_ui.ui.set_panel_hovered(false);
                        }
                        state.set_cursor_shape(CursorShape::Pointer);
                        match popup_active_style {
                            Some(OverlayStyle::Radial) => {
                                {
                                    let mut c = controller.borrow_mut();
                                    let count = c.session.as_ref().map_or(0, |s| s.items.len());
                                    let (cx, cy) = c.geom.center_for(count);
                                    if c.on_pointer_moved(x - cx, y - cy) {
                                        c.sync_ui(&popup_radial_ui);
                                    } else {
                                        c.sync_radial_arc(&popup_radial_ui);
                                    }
                                }
                                popup_radial_sw.dispatch_event(WindowEvent::PointerMoved {
                                    position: LogicalPosition::new(x, y),
                                });
                            }
                            Some(OverlayStyle::Pie) => {
                                {
                                    let mut c = controller.borrow_mut();
                                    let count = c.session.as_ref().map_or(0, |s| s.items.len());
                                    let (cx, cy) = c.geom.center_for(count);
                                    if c.on_pointer_moved(x - cx, y - cy) {
                                        c.sync_pie_ui(&popup_pie_ui);
                                    } else {
                                        c.sync_pie_arc(&popup_pie_ui);
                                    }
                                }
                                popup_pie_sw.dispatch_event(WindowEvent::PointerMoved {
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
                    SurfaceKind::Pinned(inst_id) => {
                        if let Some(id) = state.pinned_id_for_instance(inst_id)
                            && let Some(pinned) = state.pinned.get(&id)
                            && let Some(pui) = pinned_uis.get(&id)
                        {
                            if hovered_pinned_id.as_deref() != Some(id.as_str()) {
                                if let Some(prev_id) = hovered_pinned_id.take()
                                    && let Some(prev_ui) = pinned_uis.get(&prev_id)
                                {
                                    prev_ui.ui.set_panel_hovered(false);
                                }
                                pui.ui.set_panel_hovered(true);
                                hovered_pinned_id = Some(id.clone());
                            }
                            let shape = pinned_cursor_shape(
                                state.pinned_interaction.as_ref(),
                                &id,
                                pui.locked,
                                &pui.layout.borrow(),
                                x,
                                y,
                                pinned.hud_width as f32,
                                pinned.hud_height as f32,
                            );
                            state.set_cursor_shape(shape);
                            pui.sw_window.dispatch_event(WindowEvent::PointerMoved {
                                position: LogicalPosition::new(x, y),
                            });
                        }
                    }
                },
                PendingEvent::PointerExited(kind) => match kind {
                    SurfaceKind::Popup => match popup_active_style {
                        Some(OverlayStyle::Radial) => {
                            popup_radial_sw.dispatch_event(WindowEvent::PointerExited);
                        }
                        Some(OverlayStyle::Pie) => {
                            popup_pie_sw.dispatch_event(WindowEvent::PointerExited);
                        }
                        Some(OverlayStyle::Grid | OverlayStyle::SectionedGrid) => {
                            popup_grid_sw.dispatch_event(WindowEvent::PointerExited);
                        }
                        None => {}
                    },
                    SurfaceKind::Pinned(inst_id) => {
                        if let Some(id) = state.pinned_id_for_instance(inst_id)
                            && let Some(pui) = pinned_uis.get(&id)
                        {
                            pui.ui.set_panel_hovered(false);
                            if hovered_pinned_id.as_deref() == Some(id.as_str()) {
                                hovered_pinned_id = None;
                            }
                            pui.sw_window.dispatch_event(WindowEvent::PointerExited);
                        }
                    }
                },
                PendingEvent::PointerButton {
                    kind,
                    pressed,
                    right_click,
                } => match kind {
                    SurfaceKind::Popup => {
                        if right_click {
                            if pressed {
                                let mut c = controller.borrow_mut();
                                c.session = None;
                                c.opened_at = None;
                                *popup_grid_layout.borrow_mut() = None;
                                *desired_open.borrow_mut() = DesiredOpen::Closed;
                            }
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
                                Some(OverlayStyle::Pie) => {
                                    popup_pie_sw.dispatch_event(event);
                                }
                                Some(OverlayStyle::Grid | OverlayStyle::SectionedGrid) => {
                                    popup_grid_sw.dispatch_event(event);
                                }
                                None => {}
                            }
                        }
                    }
                    SurfaceKind::Pinned(inst_id) => {
                        if let Some(id) = state.pinned_id_for_instance(inst_id) {
                            if !right_click && pressed {
                                let start_resize = if let (Some(pinned), Some(pui)) =
                                    (state.pinned.get(&id), pinned_uis.get(&id))
                                {
                                    let (lx, ly) = pinned.hud_pointer_pos;
                                    hit_test_pinned_resize_edge(
                                        lx,
                                        ly,
                                        pinned.hud_width as f32,
                                        pinned.hud_height as f32,
                                        pui.locked,
                                    )
                                    .map(|edge| {
                                        let wa = pinned.work_area();
                                        let layout_guard = pui.layout.borrow();
                                        let min_w = layout_guard
                                            .as_ref()
                                            .map_or(68, |l| l.min_width.ceil() as i32);
                                        let min_h = match pui.grid.resize_mode {
                                            GridResizeMode::Reflow => (PINNED_BAR_HEIGHT
                                                + PINNED_BAR_GAP
                                                + OUTER_PADDING
                                                + MIN_GRID_TILE_HEIGHT as f32)
                                                .ceil()
                                                as i32,
                                            GridResizeMode::Scale => layout_guard
                                                .as_ref()
                                                .map_or(64, |l| l.min_height.ceil() as i32),
                                        };
                                        let max_w = (wa.2 - wa.0).max(min_w);
                                        let max_h = (wa.3 - wa.1).max(min_h);
                                        PinnedResizeSession::new(
                                            id.clone(),
                                            edge,
                                            pinned.parent_pointer_pos,
                                            (
                                                pinned.hud_x,
                                                pinned.hud_y,
                                                pinned.hud_width as i32,
                                                pinned.hud_height as i32,
                                            ),
                                            (min_w, min_h),
                                            (max_w, max_h),
                                            wa,
                                        )
                                    })
                                } else {
                                    None
                                };

                                if let Some(session) = start_resize {
                                    if let Some(pui) = pinned_uis.get(&id) {
                                        pui.ui.set_interacting(true);
                                    }
                                    state.begin_pinned_resize(session);
                                    continue;
                                }
                            } else if !right_click
                                && !pressed
                                && matches!(
                                    state.pinned_interaction.as_ref(),
                                    Some(PinnedInteraction::Resize(r)) if r.overlay_id == id
                                )
                            {
                                if let Some(PinnedInteraction::Resize(resize)) =
                                    state.pinned_interaction.take()
                                {
                                    if resize.resized {
                                        let (rx, ry, rw, rh) = resize.current_rect;
                                        let pos = PinnedPosition { x: rx, y: ry };
                                        let size = PinnedSize {
                                            width: rw.max(1) as u32,
                                            height: rh.max(1) as u32,
                                        };
                                        overlay_state.set_position(&id, pos);
                                        overlay_state.set_size(&id, size);
                                        state::save_overlay_state(&overlay_state);
                                        if let Some(pinned) = state.pinned.get_mut(&id) {
                                            pinned.saved_pos = Some(pos);
                                        }
                                        if let Some(pui) = pinned_uis.get_mut(&id) {
                                            if let Some(spec) = pui.spec.as_mut() {
                                                spec.saved_pos = Some(pos);
                                                spec.width = size.width;
                                                spec.height = size.height;
                                            }
                                            pui.last_grip_click = None;
                                        }
                                        state.finish_pinned_input_region(&id, &qh);
                                    }
                                    if let Some(pui) = pinned_uis.get(&id) {
                                        pui.ui.set_interacting(false);
                                        pui.sw_window.request_redraw();
                                    }
                                    refresh_pinned_cursor_shape(&mut state, &pinned_uis, &id);
                                }
                                continue;
                            }

                            if let (Some(pinned), Some(pui)) =
                                (state.pinned_by_instance(inst_id), pinned_uis.get(&id))
                            {
                                let pos = LogicalPosition::new(
                                    pinned.hud_pointer_pos.0,
                                    pinned.hud_pointer_pos.1,
                                );
                                let button = if right_click {
                                    PointerEventButton::Right
                                } else {
                                    PointerEventButton::Left
                                };
                                let event = if pressed {
                                    WindowEvent::PointerPressed {
                                        position: pos,
                                        button,
                                    }
                                } else {
                                    WindowEvent::PointerReleased {
                                        position: pos,
                                        button,
                                    }
                                };
                                pui.sw_window.dispatch_event(event);
                            }
                        }
                    }
                },
                PendingEvent::PinnedResizeStep {
                    overlay_id,
                    width,
                    height,
                } => {
                    let resize_meta = match state.pinned_interaction.as_ref() {
                        Some(PinnedInteraction::Resize(r)) if r.overlay_id == overlay_id => {
                            Some((r.start_rect, r.edge, r.work_area))
                        }
                        _ => None,
                    };
                    if let (
                        Some((start_rect, edge, work_area)),
                        Some(pui),
                        Some(shm),
                        Some(compositor),
                    ) = (
                        resize_meta,
                        pinned_uis.get_mut(&overlay_id),
                        state.shm.clone(),
                        state.compositor.clone(),
                    ) {
                        let layout = compute_grid_layout_for_request(
                            &pui.sections,
                            GridLayoutRequest {
                                style: pui.style,
                                columns: pui.columns,
                                grid: pui.grid,
                                pinned: true,
                                target_size: Some((width.max(1) as f32, height.max(1) as f32)),
                            },
                        );
                        let (actual_w, actual_h) = layout.size_u32();
                        let (actual_x, actual_y) = anchor_resized_origin(
                            start_rect,
                            edge,
                            actual_w as i32,
                            actual_h as i32,
                            work_area,
                        );
                        let mut scale = 1.0f32;
                        if let Some(pinned) = state.pinned.get_mut(&overlay_id) {
                            pinned.ensure_hud_buffer_size(&shm, &qh, actual_w, actual_h);
                            scale = pinned.scale_factor;
                            pinned.hud_x = actual_x;
                            pinned.hud_y = actual_y;
                            pinned.subsurface.set_position(actual_x, actual_y);
                            pinned.apply_input_region(&compositor, &qh);
                            pinned.parent_surface.commit();
                            pinned.hud_pointer_pos = (
                                pinned.parent_pointer_pos.0 - actual_x as f32,
                                pinned.parent_pointer_pos.1 - actual_y as f32,
                            );
                        }
                        if let Some(PinnedInteraction::Resize(r)) =
                            state.pinned_interaction.as_mut()
                            && r.overlay_id == overlay_id
                        {
                            r.current_rect = (actual_x, actual_y, actual_w as i32, actual_h as i32);
                        }
                        sync_grid_ui(&pui.ui, &layout, true, pui.locked);
                        *pui.layout.borrow_mut() = Some(layout);
                        if let Some(spec) = pui.spec.as_mut() {
                            spec.width = actual_w;
                            spec.height = actual_h;
                        }
                        configure_sw_window_size(&pui.sw_window, actual_w, actual_h, scale);
                        pui.sw_window.request_redraw();
                    }
                }
            }

            // Drain Slint pinned HUD drag & chrome callbacks immediately.
            let ui_actions: Vec<PinnedUiAction> =
                std::mem::take(&mut *pinned_ui_actions.borrow_mut());
            for action in ui_actions {
                match action {
                    PinnedUiAction::DragStart(overlay_id) => {
                        if let (Some(pinned), Some(pui)) =
                            (state.pinned.get(&overlay_id), pinned_uis.get(&overlay_id))
                            && !pui.locked
                        {
                            let session = PinnedDragSession::new(
                                overlay_id,
                                pinned.parent_pointer_pos,
                                (pinned.hud_x, pinned.hud_y),
                                pinned.work_area(),
                                (pinned.hud_width as i32, pinned.hud_height as i32),
                            );
                            pui.ui.set_interacting(true);
                            state.begin_pinned_drag(session);
                        }
                    }
                    PinnedUiAction::DragEnd(overlay_id) => {
                        let matching_drag = matches!(
                            state.pinned_interaction.as_ref(),
                            Some(PinnedInteraction::Move(d)) if d.overlay_id == overlay_id
                        );
                        if matching_drag
                            && let Some(PinnedInteraction::Move(drag)) =
                                state.pinned_interaction.take()
                        {
                            if let Some(pui) = pinned_uis.get(&overlay_id) {
                                pui.ui.set_interacting(false);
                            }
                            if drag.moved_past_threshold {
                                let pos = PinnedPosition {
                                    x: drag.current_origin.0,
                                    y: drag.current_origin.1,
                                };
                                overlay_state.set_position(&overlay_id, pos);
                                state::save_overlay_state(&overlay_state);
                                if let Some(pinned) = state.pinned.get_mut(&overlay_id) {
                                    pinned.saved_pos = Some(pos);
                                }
                                if let Some(pui) = pinned_uis.get_mut(&overlay_id) {
                                    if let Some(spec) = pui.spec.as_mut() {
                                        spec.saved_pos = Some(pos);
                                    }
                                    pui.last_grip_click = None;
                                }
                                state.finish_pinned_input_region(&overlay_id, &qh);
                            } else if let Some(pui) = pinned_uis.get_mut(&overlay_id) {
                                if pui
                                    .last_grip_click
                                    .is_some_and(|t| t.elapsed() <= DOUBLE_CLICK_WINDOW)
                                {
                                    pui.last_grip_click = None;
                                    if overlay_state.get_pinned_position(&overlay_id).is_some()
                                        || overlay_state.get_pinned_size(&overlay_id).is_some()
                                    {
                                        reset_pinned_geometry_in_place(
                                            &mut state,
                                            &qh,
                                            &mut pinned_uis,
                                            &mut overlay_state,
                                            &overlay_id,
                                        );
                                    }
                                } else {
                                    pui.last_grip_click = Some(Instant::now());
                                }
                            }
                            refresh_pinned_cursor_shape(&mut state, &pinned_uis, &overlay_id);
                        }
                    }
                    PinnedUiAction::ToggleLock(overlay_id) => {
                        if let Some(pui) = pinned_uis.get_mut(&overlay_id) {
                            let next_locked = !pui.locked;
                            pui.locked = next_locked;
                            overlay_state.set_locked(&overlay_id, next_locked);
                            state::save_overlay_state(&overlay_state);
                            pui.ui.set_locked(next_locked);
                            if next_locked && state.cancel_pinned_interaction_for(&overlay_id) {
                                pui.ui.set_interacting(false);
                            }
                            pui.sw_window.request_redraw();
                        }
                        refresh_pinned_cursor_shape(&mut state, &pinned_uis, &overlay_id);
                    }
                    PinnedUiAction::OpenSettings(overlay_id) => {
                        crate::open_overlay_settings(&overlay_id);
                    }
                    PinnedUiAction::ResetGeometry(overlay_id) => {
                        reset_pinned_geometry_in_place(
                            &mut state,
                            &qh,
                            &mut pinned_uis,
                            &mut overlay_state,
                            &overlay_id,
                        );
                    }
                    PinnedUiAction::Close(overlay_id) => {
                        overlay_state.set_hidden(&overlay_id, true);
                        state::save_overlay_state(&overlay_state);
                        if hovered_pinned_id.as_deref() == Some(overlay_id.as_str()) {
                            hovered_pinned_id = None;
                        }
                        if let Some(pui) = pinned_uis.remove(&overlay_id) {
                            pui.ui.set_panel_hovered(false);
                            pui.ui.set_interacting(false);
                            let _ = pui.ui.hide();
                        }
                        state.close_pinned_surface(&overlay_id);
                    }
                }
            }
        }

        // Drain any `OverlayAction::ToggleOverlay(id)` requests from popups or pinned HUDs.
        let overlay_toggles: Vec<String> =
            std::mem::take(&mut *pending_overlay_toggles.borrow_mut());
        for target_id in overlay_toggles {
            if let Some(changed) = apply_pinned_toggle_command(
                &current_cfg,
                pin_now,
                &mut overlay_state,
                &target_id,
                false,
            ) {
                if changed {
                    state::save_overlay_state(&overlay_state);
                    pinned_needs_refresh = true;
                }
            } else if let Some(entry) = resolve_popup_entry(&current_cfg, Some(&target_id)) {
                let mut d = desired_open.borrow_mut();
                let currently_open = *d != DesiredOpen::Closed || state.popup.is_some();
                if currently_open && active_popup_id.as_deref() == Some(entry.id.as_str()) {
                    *d = DesiredOpen::Closed;
                } else {
                    *d = DesiredOpen::Toggle(Some(entry.id));
                }
            }
        }

        // Reconcile popup and pinned surfaces again in case a click, Esc, or toggle changed them.
        let desired_snapshot = desired_open.borrow().clone();
        reconcile_popup_surface(
            &mut state,
            &qh,
            &popup_radial_sw,
            &popup_radial_ui,
            &popup_pie_sw,
            &popup_pie_ui,
            &popup_grid_sw,
            &popup_grid_ui,
            &controller,
            &popup_grid_layout,
            &mut active_popup_id,
            &mut popup_active_style,
            &desired_snapshot,
            &current_cfg,
        );
        if pinned_needs_refresh {
            pinned_needs_refresh = false;
            sync_pinned_overlays(
                &mut state,
                &qh,
                &platform_queue,
                &mut pinned_uis,
                &current_cfg,
                &overlay_state,
                pin_now,
                ipc_override.as_ref(),
                &sock_path,
                &pinned_ui_actions,
                &pending_overlay_toggles,
                &mut hovered_pinned_id,
            );
        }

        // 4. Render Slint software buffers into wl_shm for any open & configured surfaces.
        if let Some(popup) = state.popup.as_mut() {
            match popup_active_style {
                Some(OverlayStyle::Radial) => popup.render_and_present(&popup_radial_sw),
                Some(OverlayStyle::Pie) => popup.render_and_present(&popup_pie_sw),
                Some(OverlayStyle::Grid | OverlayStyle::SectionedGrid) => {
                    popup.render_and_present(&popup_grid_sw);
                }
                None => {}
            }
        }
        for (id, pinned) in &mut state.pinned {
            if let Some(pui) = pinned_uis.get(id) {
                pinned.render_and_present(&pui.sw_window);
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

    state.close_popup_surface();
    state.close_all_pinned_surfaces();
    let _ = event_queue.flush();
}

#[allow(clippy::too_many_arguments)]
fn reconcile_popup_surface(
    state: &mut WaylandState,
    qh: &QueueHandle<WaylandState>,
    popup_radial_sw: &Rc<MinimalSoftwareWindow>,
    popup_radial_ui: &RadialOverlay,
    popup_pie_sw: &Rc<MinimalSoftwareWindow>,
    popup_pie_ui: &PieOverlay,
    popup_grid_sw: &Rc<MinimalSoftwareWindow>,
    popup_grid_ui: &GridOverlay,
    controller: &Rc<RefCell<OverlayController>>,
    popup_grid_layout: &Rc<RefCell<Option<GridLayout>>>,
    active_popup_id: &mut Option<String>,
    popup_active_style: &mut Option<OverlayStyle>,
    desired: &DesiredOpen,
    cfg: &OverlayConfig,
) {
    let target_entry = match desired {
        DesiredOpen::Closed => None,
        DesiredOpen::Toggle(id) | DesiredOpen::Hybrid(id) => {
            resolve_popup_entry(cfg, id.as_deref())
        }
    };

    let should_close = state.popup.is_some()
        && match &target_entry {
            None => true,
            Some(entry) => active_popup_id.as_deref() != Some(entry.id.as_str()),
        };

    if should_close {
        match *popup_active_style {
            Some(OverlayStyle::Radial) => {
                let _ = popup_radial_ui.hide();
            }
            Some(OverlayStyle::Pie) => {
                let _ = popup_pie_ui.hide();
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
        *active_popup_id = None;
    }

    if let Some(entry) = target_entry
        && state.popup.is_none()
    {
        let resolved_theme = crate::theme::resolve_system();
        crate::theme::apply_to_window(popup_radial_ui, &resolved_theme);
        crate::theme::apply_to_window(popup_pie_ui, &resolved_theme);
        crate::theme::apply_to_window(popup_grid_ui, &resolved_theme);
        match entry.style {
            OverlayStyle::Radial => {
                let geom = radial_geometry_from_config(&entry.radial);
                let radial_size = geom.window_size.round().max(1.0) as u32;
                let mut c = controller.borrow_mut();
                c.set_geometry(PopupPolarGeometry::Radial(geom));
                let items = ipc::load_menu_items_for(c.ipc_override.as_ref(), &entry);
                let half = geom.half().round() as i32;
                let session = match desired {
                    DesiredOpen::Hybrid(_) => RadialSession::open(items, (half, half)),
                    DesiredOpen::Toggle(_) | DesiredOpen::Closed => {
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
                let scale = state.popup.as_ref().map_or(1.0, |p| p.scale_factor);
                *popup_active_style = Some(OverlayStyle::Radial);
                *active_popup_id = Some(entry.id);
                configure_sw_window_size(popup_radial_sw, radial_size, radial_size, scale);
                let _ = popup_radial_ui.show();
                popup_radial_sw.request_redraw();
            }
            OverlayStyle::Pie => {
                let geom = pie_geometry_from_config(&entry.pie);
                let mut c = controller.borrow_mut();
                let items = ipc::load_menu_items_for(c.ipc_override.as_ref(), &entry);
                let (cw, ch) = geom.canvas_size_for(items.len());
                let pie_w = cw.round().max(1.0) as u32;
                let pie_h = ch.round().max(1.0) as u32;
                let half_w = (cw * 0.5).round() as i32;
                let half_h = (ch * 0.5).round() as i32;
                c.set_geometry(PopupPolarGeometry::Pie(geom));
                let session = match desired {
                    DesiredOpen::Hybrid(_) => RadialSession::open(items, (half_w, half_h)),
                    DesiredOpen::Toggle(_) | DesiredOpen::Closed => {
                        RadialSession::open_toggle(items, (half_w, half_h))
                    }
                };
                c.session = Some(session);
                c.opened_at = Some(Instant::now());
                c.sync_pie_ui(popup_pie_ui);
                drop(c);

                if let Err(err) = state.open_popup_surface(qh, pie_w, pie_h) {
                    eprintln!("omniput-overlay: failed to open Wayland pie popup surface: {err}");
                    let mut c = controller.borrow_mut();
                    c.session = None;
                    c.opened_at = None;
                    return;
                }
                let scale = state.popup.as_ref().map_or(1.0, |p| p.scale_factor);
                *popup_active_style = Some(OverlayStyle::Pie);
                *active_popup_id = Some(entry.id);
                configure_sw_window_size(popup_pie_sw, pie_w, pie_h, scale);
                let _ = popup_pie_ui.show();
                popup_pie_sw.request_redraw();
            }
            OverlayStyle::Grid | OverlayStyle::SectionedGrid => {
                let ipc_ov = controller.borrow().ipc_override.clone();
                let sections = ipc::load_overlay_sections_for(ipc_ov.as_ref(), &entry);
                let layout = compute_grid_layout_for_request(
                    &sections,
                    GridLayoutRequest {
                        style: entry.style,
                        columns: entry.columns,
                        grid: entry.grid,
                        pinned: false,
                        target_size: None,
                    },
                );
                let (w, h) = layout.size_u32();
                sync_grid_ui(popup_grid_ui, &layout, false, false);
                *popup_grid_layout.borrow_mut() = Some(layout);

                if let Err(err) = state.open_popup_surface(qh, w, h) {
                    eprintln!("omniput-overlay: failed to open Wayland grid popup surface: {err}");
                    *popup_grid_layout.borrow_mut() = None;
                    return;
                }
                let scale = state.popup.as_ref().map_or(1.0, |p| p.scale_factor);
                *popup_active_style = Some(entry.style);
                *active_popup_id = Some(entry.id);
                configure_sw_window_size(popup_grid_sw, w, h, scale);
                let _ = popup_grid_ui.show();
                popup_grid_sw.request_redraw();
            }
        }
    }
}

fn refresh_pinned_cursor_shape(
    state: &mut WaylandState,
    pinned_uis: &BTreeMap<String, PinnedOverlayUi>,
    overlay_id: &str,
) {
    if let (Some(pinned), Some(pui)) = (state.pinned.get(overlay_id), pinned_uis.get(overlay_id))
        && pinned.pointer_inside
    {
        let (px, py) = pinned.hud_pointer_pos;
        let shape = pinned_cursor_shape(
            state.pinned_interaction.as_ref(),
            overlay_id,
            pui.locked,
            &pui.layout.borrow(),
            px,
            py,
            pinned.hud_width as f32,
            pinned.hud_height as f32,
        );
        state.set_cursor_shape(shape);
    }
}

fn reset_pinned_geometry_in_place(
    state: &mut WaylandState,
    qh: &QueueHandle<WaylandState>,
    pinned_uis: &mut BTreeMap<String, PinnedOverlayUi>,
    overlay_state: &mut OverlayState,
    overlay_id: &str,
) {
    state.cancel_pinned_interaction_for(overlay_id);
    overlay_state.reset_geometry(overlay_id);
    state::save_overlay_state(overlay_state);

    let Some(pui) = pinned_uis.get_mut(overlay_id) else {
        return;
    };
    pui.ui.set_interacting(false);
    pui.last_grip_click = None;

    let layout = compute_grid_layout_for_request(
        &pui.sections,
        GridLayoutRequest {
            style: pui.style,
            columns: pui.columns,
            grid: pui.grid,
            pinned: true,
            target_size: None,
        },
    );
    let (w, h) = layout.size_u32();
    sync_grid_ui(&pui.ui, &layout, true, pui.locked);
    *pui.layout.borrow_mut() = Some(layout);

    let mut scale = 1.0f32;
    if let (Some(pinned), Some(shm), Some(compositor)) = (
        state.pinned.get_mut(overlay_id),
        state.shm.clone(),
        state.compositor.clone(),
    ) {
        pinned.saved_pos = None;
        pinned.ensure_hud_buffer_size(&shm, qh, w, h);
        scale = pinned.scale_factor;
        let (hx, hy) = compute_pinned_origin(
            pinned.work_area(),
            w as i32,
            h as i32,
            pui.anchor,
            pui.margin as i32,
        );
        pinned.hud_x = hx;
        pinned.hud_y = hy;
        pinned.subsurface.set_position(hx, hy);
        pinned.apply_input_region(&compositor, qh);
        pinned.parent_surface.commit();
        pinned.hud_pointer_pos = (
            pinned.parent_pointer_pos.0 - hx as f32,
            pinned.parent_pointer_pos.1 - hy as f32,
        );
    }

    if let Some(spec) = pui.spec.as_mut() {
        spec.saved_pos = None;
        spec.width = w;
        spec.height = h;
    }
    configure_sw_window_size(&pui.sw_window, w, h, scale);
    pui.sw_window.request_redraw();
    refresh_pinned_cursor_shape(state, pinned_uis, overlay_id);
}

#[allow(clippy::too_many_arguments)]
fn sync_pinned_overlays(
    state: &mut WaylandState,
    qh: &QueueHandle<WaylandState>,
    platform_queue: &Rc<RefCell<VecDeque<Rc<MinimalSoftwareWindow>>>>,
    pinned_uis: &mut BTreeMap<String, PinnedOverlayUi>,
    cfg: &OverlayConfig,
    overlay_state: &OverlayState,
    pin_now: bool,
    ipc_override: Option<&IpcEndpoint>,
    sock_path: &Path,
    pinned_ui_actions: &Rc<RefCell<Vec<PinnedUiAction>>>,
    pending_overlay_toggles: &Rc<RefCell<Vec<String>>>,
    hovered_pinned_id: &mut Option<String>,
) {
    let mut configured_pinned: Vec<OverlayEntryConfig> = cfg
        .resolved_overlays()
        .into_iter()
        .filter(|e| e.enabled && e.mode == OverlayMode::Pinned)
        .collect();
    if configured_pinned.is_empty() && pin_now {
        configured_pinned.push(cfg.fallback_pinned_entry());
    }
    let desired_entries: Vec<OverlayEntryConfig> = configured_pinned
        .into_iter()
        .filter(|e| !overlay_state.is_pinned_hidden(&e.id))
        .collect();

    let desired_ids: HashSet<String> = desired_entries.iter().map(|e| e.id.clone()).collect();
    let stale_ids: Vec<String> = pinned_uis
        .keys()
        .filter(|id| !desired_ids.contains(*id))
        .cloned()
        .collect();
    for id in stale_ids {
        if hovered_pinned_id.as_deref() == Some(id.as_str()) {
            *hovered_pinned_id = None;
        }
        if let Some(pui) = pinned_uis.remove(&id) {
            pui.ui.set_panel_hovered(false);
            pui.ui.set_interacting(false);
            let _ = pui.ui.hide();
        }
        state.close_pinned_surface(&id);
    }

    if desired_entries.is_empty() {
        return;
    }

    let status = ipc::fetch_status(ipc_override);
    let resolved_theme = crate::theme::resolve_system();

    for entry in desired_entries {
        if state
            .pinned_interaction
            .as_ref()
            .is_some_and(|i| i.overlay_id() == entry.id)
        {
            continue;
        }

        let style = match entry.style {
            OverlayStyle::Radial | OverlayStyle::Pie => OverlayStyle::SectionedGrid,
            other => other,
        };
        let sections = ipc::build_overlay_sections(&entry, status.as_ref());
        let saved_size = overlay_state.get_pinned_size(&entry.id);
        let target_size = saved_size.map(|s| (s.width as f32, s.height as f32));
        let layout = compute_grid_layout_for_request(
            &sections,
            GridLayoutRequest {
                style,
                columns: entry.columns,
                grid: entry.grid,
                pinned: true,
                target_size,
            },
        );
        let (w, h) = layout.size_u32();
        let saved_pos = overlay_state.get_pinned_position(&entry.id);
        let desired_spec = PinnedSurfaceSpec {
            style,
            anchor: entry.anchor,
            margin: entry.margin,
            saved_pos,
            width: w,
            height: h,
        };

        if !pinned_uis.contains_key(&entry.id) {
            match create_pinned_overlay_ui(
                platform_queue,
                &entry.id,
                w,
                h,
                ipc_override.cloned(),
                sock_path.to_path_buf(),
                pinned_ui_actions,
                pending_overlay_toggles,
            ) {
                Ok(pui) => {
                    pinned_uis.insert(entry.id.clone(), pui);
                }
                Err(err) => {
                    eprintln!(
                        "omniput-overlay: failed to create pinned GridOverlay '{}': {err}",
                        entry.id
                    );
                    continue;
                }
            }
        }

        let Some(pui) = pinned_uis.get_mut(&entry.id) else {
            continue;
        };
        let locked = overlay_state.is_pinned_locked(&entry.id, entry.grid.locked);
        pui.sections = sections;
        pui.style = style;
        pui.columns = entry.columns;
        pui.grid = entry.grid;
        pui.anchor = entry.anchor;
        pui.margin = entry.margin;
        pui.locked = locked;
        crate::theme::apply_to_window(&pui.ui, &resolved_theme);
        sync_grid_ui(&pui.ui, &layout, true, locked);
        *pui.layout.borrow_mut() = Some(layout);

        if !state.pinned.contains_key(&entry.id) || pui.spec != Some(desired_spec) {
            if let Err(err) = state.open_pinned_surface(
                qh,
                &entry.id,
                w,
                h,
                entry.anchor,
                entry.margin,
                saved_pos,
            ) {
                eprintln!(
                    "omniput-overlay: failed to open Wayland pinned HUD '{}': {err}",
                    entry.id
                );
                *pui.layout.borrow_mut() = None;
                pui.spec = None;
                continue;
            }
            let scale = state
                .pinned
                .get(&entry.id)
                .map_or(1.0, |p| p.scale_factor);
            pui.spec = Some(desired_spec);
            configure_sw_window_size(&pui.sw_window, w, h, scale);
            let _ = pui.ui.show();
        }
        pui.sw_window.request_redraw();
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
        send_control_command(&path, "toggle macro-pad").expect("send toggle with id");
        send_control_command(&path, "press").expect("send press command");
        send_control_command(&path, "press quick-switch").expect("send press with id");
        send_control_command(&path, "release quick-switch").expect("send release with id");
        send_control_command(&path, "open MyOverlay_1").expect("send open with case-sensitive id");
        send_control_command(&path, "reload").expect("send reload command");
        send_control_command(&path, "refresh").expect("send refresh command");
        send_control_command(&path, "close").expect("send close command");

        let cmds = server.try_accept_commands();
        assert_eq!(
            cmds,
            vec![
                ToggleCommand::Toggle(None),
                ToggleCommand::Toggle(Some("macro-pad".to_string())),
                ToggleCommand::Press(None),
                ToggleCommand::Press(Some("quick-switch".to_string())),
                ToggleCommand::Release(Some("quick-switch".to_string())),
                ToggleCommand::Open(Some("MyOverlay_1".to_string())),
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
                    icon: Some("home".to_string()),
                    action: OverlayAction::ReturnHome,
                },
                MenuItem {
                    label: "Peer A".to_string(),
                    subtitle: String::new(),
                    icon: Some("device-desktop".to_string()),
                    action: OverlayAction::GoToPeer("peer-a".to_string()),
                },
                MenuItem {
                    label: "Peer B".to_string(),
                    subtitle: String::new(),
                    icon: Some("device-desktop".to_string()),
                    action: OverlayAction::GoToPeer("peer-b".to_string()),
                },
                MenuItem {
                    label: "Peer C".to_string(),
                    subtitle: String::new(),
                    icon: Some("device-desktop".to_string()),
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
            "hud-1".to_string(),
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

    #[test]
    fn cursor_shape_mapping_and_pinned_cursor_rules() {
        assert_eq!(
            cursor_shape_for_resize_edge(ResizeEdge::N),
            CursorShape::NsResize
        );
        assert_eq!(
            cursor_shape_for_resize_edge(ResizeEdge::S),
            CursorShape::NsResize
        );
        assert_eq!(
            cursor_shape_for_resize_edge(ResizeEdge::E),
            CursorShape::EwResize
        );
        assert_eq!(
            cursor_shape_for_resize_edge(ResizeEdge::W),
            CursorShape::EwResize
        );
        assert_eq!(
            cursor_shape_for_resize_edge(ResizeEdge::NW),
            CursorShape::NwseResize
        );
        assert_eq!(
            cursor_shape_for_resize_edge(ResizeEdge::SE),
            CursorShape::NwseResize
        );
        assert_eq!(
            cursor_shape_for_resize_edge(ResizeEdge::NE),
            CursorShape::NeswResize
        );
        assert_eq!(
            cursor_shape_for_resize_edge(ResizeEdge::SW),
            CursorShape::NeswResize
        );

        let no_layout: Option<GridLayout> = None;
        let w = 240.0;
        let h = 160.0;

        // Top-right chrome buttons (Settings / Reset / Close) take priority over NE/N resize edge when unlocked.
        assert_eq!(
            pinned_cursor_shape(None, "hud-1", false, &no_layout, 236.0, 3.0, w, h),
            CursorShape::Pointer
        );
        assert_eq!(
            pinned_cursor_shape(None, "hud-1", false, &no_layout, 170.0, 10.0, w, h),
            CursorShape::Pointer
        );
        assert_eq!(
            pinned_cursor_shape(None, "hud-1", true, &no_layout, 170.0, 10.0, w, h),
            CursorShape::Default
        );
        // Top-left Lock/Unlock button takes priority over NW resize edge in both states.
        assert_eq!(
            pinned_cursor_shape(None, "hud-1", false, &no_layout, 12.0, 10.0, w, h),
            CursorShape::Pointer
        );
        assert_eq!(
            pinned_cursor_shape(None, "hud-1", true, &no_layout, 12.0, 10.0, w, h),
            CursorShape::Pointer
        );
        // Bottom-right corner -> NwseResize when unlocked, Default when locked.
        assert_eq!(
            pinned_cursor_shape(None, "hud-1", false, &no_layout, 238.0, 158.0, w, h),
            CursorShape::NwseResize
        );
        assert_eq!(
            pinned_cursor_shape(None, "hud-1", true, &no_layout, 238.0, 158.0, w, h),
            CursorShape::Default
        );
        // Locked HUD top-right and interior -> Default.
        assert_eq!(
            pinned_cursor_shape(None, "hud-1", true, &no_layout, 228.0, 8.0, w, h),
            CursorShape::Default
        );
        assert_eq!(
            pinned_cursor_shape(None, "hud-1", true, &no_layout, 100.0, 80.0, w, h),
            CursorShape::Default
        );
        // Unlocked interior -> Grab.
        assert_eq!(
            pinned_cursor_shape(None, "hud-1", false, &no_layout, 100.0, 80.0, w, h),
            CursorShape::Grab
        );
    }

    #[test]
    fn logical_to_physical_size_handles_integer_fractional_and_clamped_scales() {
        assert_eq!(logical_to_physical_size(240, 160, 1.0), (240, 160));
        assert_eq!(logical_to_physical_size(240, 160, 1.25), (300, 200));
        assert_eq!(logical_to_physical_size(240, 160, 1.5), (360, 240));
        assert_eq!(logical_to_physical_size(240, 160, 2.0), (480, 320));
        // Rounding fractional physical dimensions.
        assert_eq!(logical_to_physical_size(101, 75, 1.25), (126, 94));
        // Clamped scale bounds (1.0..=4.0) and non-finite fallback to 1.0.
        assert_eq!(logical_to_physical_size(200, 100, 0.5), (200, 100));
        assert_eq!(logical_to_physical_size(200, 100, 6.0), (800, 400));
        assert_eq!(logical_to_physical_size(200, 100, f32::NAN), (200, 100));
        assert_eq!(logical_to_physical_size(200, 100, f32::INFINITY), (200, 100));
        // Minimum 1x1 dimensions.
        assert_eq!(logical_to_physical_size(0, 0, 2.0), (2, 2));
    }

    #[test]
    fn active_monitor_scale_prefers_cursor_then_focused_and_clamps() {
        let monitors = vec![
            HyprlandMonitor {
                x: 0,
                y: 0,
                width: 3840,
                height: 2160,
                scale: 1.5,
                transform: 0,
                reserved: [0; 4],
                focused: false,
            },
            HyprlandMonitor {
                x: 2560,
                y: 0,
                width: 2560,
                height: 1440,
                scale: 1.25,
                transform: 0,
                reserved: [0; 4],
                focused: true,
            },
        ];

        // Cursor on first monitor picks 1.5.
        assert_eq!(active_monitor_scale(&monitors, Some((100, 100))), 1.5);
        // No cursor falls back to focused monitor (1.25).
        assert_eq!(active_monitor_scale(&monitors, None), 1.25);
        // Empty monitor list defaults to 1.0.
        assert_eq!(active_monitor_scale(&[], None), 1.0);
    }

    #[test]
    fn pinned_toggle_command_toggles_and_opens_pinned_hud_and_ignores_popups() {
        let mut cfg = OverlayConfig::default();
        cfg.pinned.enabled = true;
        let mut ov_state = OverlayState::default();

        // Non-pinned ID returns None so caller falls through to popup handling.
        assert_eq!(
            apply_pinned_toggle_command(&cfg, false, &mut ov_state, "default-popup", false),
            None
        );

        // Toggle on default-pinned hides it.
        assert_eq!(
            apply_pinned_toggle_command(&cfg, false, &mut ov_state, "default-pinned", false),
            Some(true)
        );
        assert!(ov_state.is_pinned_hidden("default-pinned"));

        // Open on hidden pinned HUD unhides it.
        assert_eq!(
            apply_pinned_toggle_command(&cfg, false, &mut ov_state, "default-pinned", true),
            Some(true)
        );
        assert!(!ov_state.is_pinned_hidden("default-pinned"));

        // Open on already-visible pinned HUD is a no-op (Some(false)).
        assert_eq!(
            apply_pinned_toggle_command(&cfg, false, &mut ov_state, "default-pinned", true),
            Some(false)
        );
        assert!(!ov_state.is_pinned_hidden("default-pinned"));
    }
}
