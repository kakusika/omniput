//! Linux Wayland (Hyprland / wlroots) backend for `omniput-ref`.
//!
//! Renders each pinned reference image as an independent `wl_subsurface` under
//! a fullscreen transparent `zwlr_layer_surface_v1` parent (`KeyboardInteractivity::None`),
//! leaving all empty areas completely click-through while handling drag move,
//! aspect-ratio-preserving 8-way resize, hover chrome, wheel opacity, and
//! `wl_data_device` file/image drag-and-drop with zero `unsafe` code.

use std::collections::HashMap;
use std::env;
use std::fs::{self, Permissions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use memfd::{FileSeal, Memfd, MemfdOptions};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_data_device::{self, WlDataDevice};
use wayland_client::protocol::wl_data_device_manager::{DndAction, WlDataDeviceManager};
use wayland_client::protocol::wl_data_offer::{self, WlDataOffer};
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_pointer::{self, Axis, ButtonState, WlPointer};
use wayland_client::protocol::wl_region::WlRegion;
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::protocol::wl_shm::{Format, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::wl_subcompositor::WlSubcompositor;
use wayland_client::protocol::wl_subsurface::WlSubsurface;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop};
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::{
    Shape, WpCursorShapeDeviceV1,
};
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_manager_v1::WpCursorShapeManagerV1;
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;
use wayland_protocols::wp::viewporter::client::wp_viewporter::WpViewporter;
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::{
    Layer, ZwlrLayerShellV1,
};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::{
    Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1,
};

use crate::control::{RefCommand, parse_command};
use crate::image_store::{
    ImageStore, MAX_FOLDER_IMPORT, collect_image_paths, decode_image_bytes, decode_image_file,
    parse_uri_list, save_cached_png,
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

const CONTROL_IO_TIMEOUT: Duration = Duration::from_millis(500);
const BTN_LEFT: u32 = 0x110;

/// Resolves the per-user Unix socket path for `omniput-ref` control.
pub fn control_socket_path() -> PathBuf {
    if let Some(dir) = env::var_os("XDG_RUNTIME_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir).join("omniput-ref.sock");
    }
    let uid = rustix::process::getuid().as_raw();
    PathBuf::from(format!("/tmp/omniput-ref-{uid}.sock"))
}

/// Sends a control command string to the running `omniput-ref` instance.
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
                        "another omniput-ref instance is already listening on {}",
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

    fn try_accept_commands(&self) -> Vec<RefCommand> {
        let mut out = Vec::new();
        loop {
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(CONTROL_IO_TIMEOUT));
                    let mut buf = [0u8; 4096];
                    if let Ok(n) = stream.read(&mut buf)
                        && let Ok(text) = std::str::from_utf8(&buf[..n])
                    {
                        for line in text.lines() {
                            if let Some(cmd) = parse_command(line) {
                                out.push(cmd);
                            }
                        }
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        out
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

struct ShmBuffer {
    _memfd: Memfd,
    pool: WlShmPool,
    buffer: WlBuffer,
}

impl ShmBuffer {
    fn from_bgra(
        shm: &WlShm,
        qh: &QueueHandle<WaylandApp>,
        width: u32,
        height: u32,
        bgra: &[u8],
    ) -> io::Result<Self> {
        let mfd = MemfdOptions::default()
            .allow_sealing(true)
            .create("omniput-ref-shm")
            .map_err(io::Error::other)?;
        let mut file = mfd.as_file();
        file.set_len(bgra.len() as u64)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(bgra)?;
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

struct PinSurface {
    surface: WlSurface,
    subsurface: WlSubsurface,
    buffer: Option<ShmBuffer>,
}

impl Drop for PinSurface {
    fn drop(&mut self) {
        self.buffer = None;
        self.subsurface.destroy();
        self.surface.destroy();
    }
}

struct ParentCanvas {
    surface: WlSurface,
    layer_surface: ZwlrLayerSurfaceV1,
    viewport: Option<WpViewport>,
    _transparent_buf: ShmBuffer,
    width: u32,
    height: u32,
    configured: bool,
}

impl Drop for ParentCanvas {
    fn drop(&mut self) {
        if let Some(vp) = self.viewport.take() {
            vp.destroy();
        }
        self.layer_surface.destroy();
        self.surface.destroy();
    }
}

#[derive(Debug, Clone)]
enum DragMode {
    Move {
        pin_id: String,
        start_pin_x: i32,
        start_pin_y: i32,
        start_global_x: f64,
        start_global_y: f64,
    },
    Resize {
        pin_id: String,
        edge: ResizeEdge,
        start_x: i32,
        start_y: i32,
        start_w: u32,
        start_h: u32,
        start_global_x: f64,
        start_global_y: f64,
    },
}

struct PendingDndOffer {
    offer: WlDataOffer,
    mimes: Vec<String>,
}

struct WaylandApp {
    compositor: Option<WlCompositor>,
    subcompositor: Option<WlSubcompositor>,
    shm: Option<WlShm>,
    layer_shell: Option<ZwlrLayerShellV1>,
    viewporter: Option<WpViewporter>,
    seat: Option<WlSeat>,
    pointer: Option<WlPointer>,
    cursor_shape_mgr: Option<WpCursorShapeManagerV1>,
    cursor_shape_dev: Option<WpCursorShapeDeviceV1>,
    data_device_mgr: Option<WlDataDeviceManager>,
    data_device: Option<WlDataDevice>,

    screen_width: u32,
    screen_height: u32,

    parent: Option<ParentCanvas>,
    pin_surfaces: HashMap<String, PinSurface>,
    surface_to_pin: HashMap<wayland_client::backend::ObjectId, String>,

    ref_state: RefState,
    images: ImageStore,

    hovered_pin: Option<String>,
    pointer_on_parent: bool,
    pointer_local_x: f64,
    pointer_local_y: f64,
    pointer_serial: u32,
    drag: Option<DragMode>,
    drag_input_grab_dirty: bool,

    dnd_offers: HashMap<wayland_client::backend::ObjectId, PendingDndOffer>,
    active_dnd_offer: Option<wayland_client::backend::ObjectId>,
    pending_dropped_paths: Vec<PathBuf>,
    pending_dropped_png: Vec<Vec<u8>>,

    needs_reconcile: bool,
    dirty_pins: Vec<String>,
    should_quit: bool,
}

impl WaylandApp {
    fn new() -> Self {
        Self {
            compositor: None,
            subcompositor: None,
            shm: None,
            layer_shell: None,
            viewporter: None,
            seat: None,
            pointer: None,
            cursor_shape_mgr: None,
            cursor_shape_dev: None,
            data_device_mgr: None,
            data_device: None,
            screen_width: 1920,
            screen_height: 1080,
            parent: None,
            pin_surfaces: HashMap::new(),
            surface_to_pin: HashMap::new(),
            ref_state: RefState::default(),
            images: ImageStore::default(),
            hovered_pin: None,
            pointer_on_parent: false,
            pointer_local_x: 0.0,
            pointer_local_y: 0.0,
            pointer_serial: 0,
            drag: None,
            drag_input_grab_dirty: false,
            dnd_offers: HashMap::new(),
            active_dnd_offer: None,
            pending_dropped_paths: Vec::new(),
            pending_dropped_png: Vec::new(),
            needs_reconcile: true,
            dirty_pins: Vec::new(),
            should_quit: false,
        }
    }

    fn work_area(&self) -> (i32, i32, u32, u32) {
        let (w, h) = self
            .parent
            .as_ref()
            .filter(|p| p.width > 0 && p.height > 0)
            .map(|p| (p.width, p.height))
            .unwrap_or((self.screen_width, self.screen_height));
        (0, 0, w, h)
    }

    fn restore_saved_session(&mut self) {
        let mut loaded = load_ref_state();
        let mut retained = Vec::with_capacity(loaded.pins.len());
        for pin in loaded.pins.drain(..) {
            match decode_image_file(Path::new(&pin.image_path)) {
                Ok(img) => {
                    self.images.insert(pin.id.clone(), img);
                    retained.push(pin);
                }
                Err(err) => {
                    eprintln!(
                        "omniput-ref: skipping missing/unreadable image '{}': {err}",
                        pin.image_path
                    );
                }
            }
        }
        let changed = retained.len() != self.ref_state.pins.len();
        self.ref_state = RefState {
            all_hidden: loaded.all_hidden,
            pins: retained,
        };
        if changed {
            save_ref_state(&self.ref_state);
        }
        self.needs_reconcile = true;
    }

    fn pin_image_file(&mut self, path: &Path) {
        let paths = collect_image_paths(path, MAX_FOLDER_IMPORT);
        if paths.is_empty() {
            return;
        }
        let work = self.work_area();
        let mut added = false;
        for file_path in paths {
            let Ok(img) = decode_image_file(&file_path) else {
                continue;
            };
            let (nat_w, nat_h) = (img.width(), img.height());
            let (w, h) = PinnedImageEntry::initial_size(nat_w, nat_h, DEFAULT_INITIAL_MAX_SIDE);
            let (x, y) = self.ref_state.next_cascade_position(w, h, work);
            let id = generate_pin_id();
            let entry = PinnedImageEntry {
                id: id.clone(),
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
            };
            self.images.insert(id, img);
            self.ref_state.pins.push(entry);
            self.ref_state.all_hidden = false;
            added = true;
        }
        if added {
            save_ref_state(&self.ref_state);
            self.needs_reconcile = true;
        }
    }

    fn pin_decoded_image_cached(&mut self, img: image::RgbaImage) {
        let id = generate_pin_id();
        let cache_path = match save_cached_png(&id, &img) {
            Ok(p) => p,
            Err(err) => {
                eprintln!("omniput-ref: failed to cache clipboard/dropped image: {err}");
                return;
            }
        };
        let (nat_w, nat_h) = (img.width(), img.height());
        let (w, h) = PinnedImageEntry::initial_size(nat_w, nat_h, DEFAULT_INITIAL_MAX_SIDE);
        let (x, y) = self.ref_state.next_cascade_position(w, h, self.work_area());
        let entry = PinnedImageEntry {
            id: id.clone(),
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
        };
        self.images.insert(id, img);
        self.ref_state.pins.push(entry);
        self.ref_state.all_hidden = false;
        save_ref_state(&self.ref_state);
        self.needs_reconcile = true;
    }

    fn pin_from_clipboard(&mut self) {
        for mime in ["image/png", "image/jpeg", "image/webp", "image/bmp"] {
            if let Ok(output) = Command::new("wl-paste")
                .args(["--no-newline", "--type", mime])
                .output()
                && output.status.success()
                && !output.stdout.is_empty()
                && let Ok(img) = decode_image_bytes(&output.stdout)
            {
                self.pin_decoded_image_cached(img);
                return;
            }
        }
        eprintln!("omniput-ref: no supported image found on Wayland clipboard");
    }

    fn apply_command(&mut self, cmd: RefCommand) {
        match cmd {
            RefCommand::PinClipboard => self.pin_from_clipboard(),
            RefCommand::PinPath(path) => self.pin_image_file(Path::new(&path)),
            RefCommand::PickFiles => {
                std::thread::spawn(|| {
                    for path in picker::pick_image_files() {
                        let _ = send_control_command(&format!("pin-path {}", path.display()));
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
                self.needs_reconcile = true;
            }
            RefCommand::ShowAll => {
                if self.ref_state.all_hidden {
                    self.ref_state.all_hidden = false;
                    save_ref_state(&self.ref_state);
                    self.needs_reconcile = true;
                }
            }
            RefCommand::HideAll => {
                if !self.ref_state.all_hidden {
                    self.ref_state.all_hidden = true;
                    save_ref_state(&self.ref_state);
                    self.needs_reconcile = true;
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
                self.needs_reconcile = true;
            }
            RefCommand::ToggleLock(id) => {
                if let Some(pin) = self.ref_state.pins.iter_mut().find(|p| p.id == id) {
                    pin.locked = !pin.locked;
                    save_ref_state(&self.ref_state);
                    self.mark_dirty(&id);
                }
            }
            RefCommand::SetOpacity { id, opacity } => {
                if let Some(pin) = self.ref_state.pins.iter_mut().find(|p| p.id == id) {
                    pin.opacity = clamp_opacity(opacity);
                    save_ref_state(&self.ref_state);
                    self.mark_dirty(&id);
                }
            }
            RefCommand::Close(id) => {
                if let Some(removed) = self.ref_state.remove_pin(&id) {
                    cleanup_cached_entry(&removed);
                    self.images.remove(&id);
                    if self.hovered_pin.as_deref() == Some(id.as_str()) {
                        self.hovered_pin = None;
                    }
                    save_ref_state(&self.ref_state);
                    self.needs_reconcile = true;
                }
            }
            RefCommand::Quit => {
                self.should_quit = true;
            }
        }
    }

    fn mark_dirty(&mut self, id: &str) {
        if !self.dirty_pins.iter().any(|s| s == id) {
            self.dirty_pins.push(id.to_string());
        }
    }

    fn ensure_parent(&mut self, qh: &QueueHandle<Self>) {
        if self.parent.is_some() {
            return;
        }
        let (Some(comp), Some(layer_shell), Some(shm)) = (
            self.compositor.as_ref(),
            self.layer_shell.as_ref(),
            self.shm.as_ref(),
        ) else {
            return;
        };

        let surface = comp.create_surface(qh, ());
        let empty_region = comp.create_region(qh, ());
        surface.set_input_region(Some(&empty_region));
        empty_region.destroy();

        let layer_surface = layer_shell.get_layer_surface(
            &surface,
            None,
            Layer::Overlay,
            "omniput-ref".to_string(),
            qh,
            (),
        );
        layer_surface.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
        layer_surface.set_exclusive_zone(-1);
        layer_surface.set_keyboard_interactivity(KeyboardInteractivity::None);

        let viewport = self
            .viewporter
            .as_ref()
            .map(|vp| vp.get_viewport(&surface, qh, ()));

        let Ok(transparent_buf) = ShmBuffer::from_bgra(shm, qh, 1, 1, &[0, 0, 0, 0]) else {
            layer_surface.destroy();
            surface.destroy();
            return;
        };

        surface.commit();
        self.parent = Some(ParentCanvas {
            surface,
            layer_surface,
            viewport,
            _transparent_buf: transparent_buf,
            width: self.screen_width,
            height: self.screen_height,
            configured: false,
        });
    }

    fn reconcile_surfaces(&mut self, qh: &QueueHandle<Self>) {
        self.needs_reconcile = false;

        if self.ref_state.all_hidden || self.ref_state.pins.is_empty() {
            self.pin_surfaces.clear();
            self.surface_to_pin.clear();
            self.parent = None;
            return;
        }

        self.ensure_parent(qh);
        let Some(parent) = self.parent.as_ref() else {
            return;
        };
        if !parent.configured {
            self.needs_reconcile = true;
            return;
        }

        let (Some(comp), Some(subcomp)) = (self.compositor.as_ref(), self.subcompositor.as_ref())
        else {
            return;
        };

        // Remove surfaces for deleted pins.
        let active_ids: Vec<String> = self.ref_state.pins.iter().map(|p| p.id.clone()).collect();
        self.pin_surfaces.retain(|id, _| active_ids.contains(id));
        self.surface_to_pin
            .retain(|_, id| active_ids.contains(id));

        // Create missing pin surfaces.
        for pin in &self.ref_state.pins {
            if !self.pin_surfaces.contains_key(&pin.id) {
                let (surf_w, surf_h) = padded_surface_size(pin.width, pin.height);
                let surface = comp.create_surface(qh, ());
                let subsurface = subcomp.get_subsurface(&surface, &parent.surface, qh, ());
                subsurface.set_desync();
                subsurface.set_position(pin.x - HANDLE_PAD, pin.y - HANDLE_PAD);
                let region = comp.create_region(qh, ());
                if self.drag.is_none() {
                    region.add(0, 0, surf_w as i32, surf_h as i32);
                }
                surface.set_input_region(Some(&region));
                region.destroy();

                self.surface_to_pin.insert(surface.id(), pin.id.clone());
                self.pin_surfaces.insert(
                    pin.id.clone(),
                    PinSurface {
                        surface,
                        subsurface,
                        buffer: None,
                    },
                );
                self.dirty_pins.push(pin.id.clone());
            }
        }

        // Apply Z-order and positions.
        let mut prev_surface: Option<WlSurface> = None;
        for pin in &self.ref_state.pins {
            if let Some(ps) = self.pin_surfaces.get(&pin.id) {
                ps.subsurface.set_position(pin.x - HANDLE_PAD, pin.y - HANDLE_PAD);
                if let Some(prev) = &prev_surface {
                    ps.subsurface.place_above(prev);
                } else {
                    ps.subsurface.place_above(&parent.surface);
                }
                prev_surface = Some(ps.surface.clone());
            }
        }
        parent.surface.commit();
    }

    fn sync_drag_input_regions(&mut self, qh: &QueueHandle<Self>) {
        self.drag_input_grab_dirty = false;
        let (Some(comp), Some(parent)) = (self.compositor.as_ref(), self.parent.as_ref()) else {
            return;
        };
        if self.drag.is_some() {
            // Route all pointer events to the stationary fullscreen parent surface
            // during Move/Resize to eliminate subsurface coordinate feedback.
            let full = comp.create_region(qh, ());
            full.add(0, 0, parent.width as i32, parent.height as i32);
            parent.surface.set_input_region(Some(&full));
            full.destroy();

            for ps in self.pin_surfaces.values() {
                let empty = comp.create_region(qh, ());
                ps.surface.set_input_region(Some(&empty));
                empty.destroy();
                ps.surface.commit();
            }
        } else {
            // Normal mode: parent is completely click-through; each pin receives input.
            let empty = comp.create_region(qh, ());
            parent.surface.set_input_region(Some(&empty));
            empty.destroy();

            for pin in &self.ref_state.pins {
                if let Some(ps) = self.pin_surfaces.get(&pin.id) {
                    let (surf_w, surf_h) = padded_surface_size(pin.width, pin.height);
                    let region = comp.create_region(qh, ());
                    region.add(0, 0, surf_w as i32, surf_h as i32);
                    ps.surface.set_input_region(Some(&region));
                    region.destroy();
                    ps.surface.commit();
                }
            }
        }
        parent.surface.commit();
    }

    fn redraw_dirty_pins(&mut self, qh: &QueueHandle<Self>) {
        if self.dirty_pins.is_empty() {
            return;
        }
        let (Some(comp), Some(shm)) = (self.compositor.as_ref(), self.shm.as_ref()) else {
            return;
        };
        let ids: Vec<String> = std::mem::take(&mut self.dirty_pins);
        for id in ids {
            let Some(pin) = self.ref_state.pins.iter().find(|p| p.id == id) else {
                continue;
            };
            let Some(img) = self.images.get(&id) else {
                continue;
            };
            let Some(ps) = self.pin_surfaces.get_mut(&id) else {
                continue;
            };
            let hovered = self.hovered_pin.as_deref() == Some(id.as_str());
            let interacting = match &self.drag {
                Some(DragMode::Move { pin_id, .. } | DragMode::Resize { pin_id, .. }) => {
                    pin_id == &id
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
            let Ok(buf) = ShmBuffer::from_bgra(shm, qh, surf_w, surf_h, &bgra) else {
                continue;
            };

            let region = comp.create_region(qh, ());
            if self.drag.is_none() {
                region.add(0, 0, surf_w as i32, surf_h as i32);
            }
            ps.surface.set_input_region(Some(&region));
            region.destroy();

            ps.subsurface
                .set_position(pin.x - HANDLE_PAD, pin.y - HANDLE_PAD);
            ps.surface.attach(Some(&buf.buffer), 0, 0);
            ps.surface
                .damage_buffer(0, 0, surf_w as i32, surf_h as i32);
            ps.surface.commit();
            ps.buffer = Some(buf);
        }
        if let Some(parent) = &self.parent {
            parent.surface.commit();
        }
    }

    fn set_cursor_shape(&self, shape: Shape) {
        if let Some(dev) = &self.cursor_shape_dev {
            dev.set_shape(self.pointer_serial, shape);
        }
    }

    fn update_cursor_for_hover(&self) {
        let Some(pin_id) = self.hovered_pin.as_deref() else {
            return;
        };
        let Some(pin) = self.ref_state.pins.iter().find(|p| p.id == pin_id) else {
            return;
        };
        let zone = hit_test_pin(
            self.pointer_local_x as i32 - HANDLE_PAD,
            self.pointer_local_y as i32 - HANDLE_PAD,
            pin.width,
            pin.height,
            true,
            pin.locked,
        );
        let shape = match zone {
            HitZone::Button(_) => Shape::Pointer,
            HitZone::Resize(ResizeEdge::Top | ResizeEdge::Bottom) => Shape::NsResize,
            HitZone::Resize(ResizeEdge::Left | ResizeEdge::Right) => Shape::EwResize,
            HitZone::Resize(ResizeEdge::TopLeft | ResizeEdge::BottomRight) => Shape::NwseResize,
            HitZone::Resize(ResizeEdge::TopRight | ResizeEdge::BottomLeft) => Shape::NeswResize,
            HitZone::Body if !pin.locked => Shape::Grab,
            HitZone::Body => Shape::Default,
        };
        self.set_cursor_shape(shape);
    }

    fn pin_global_pointer(&self, pin_id: &str) -> Option<(f64, f64)> {
        if self.pointer_on_parent {
            return Some((self.pointer_local_x, self.pointer_local_y));
        }
        let pin = self.ref_state.pins.iter().find(|p| p.id == pin_id)?;
        Some((
            (pin.x - HANDLE_PAD) as f64 + self.pointer_local_x,
            (pin.y - HANDLE_PAD) as f64 + self.pointer_local_y,
        ))
    }

    fn handle_left_press(&mut self) {
        let Some(pin_id) = self.hovered_pin.clone() else {
            return;
        };
        let Some(pin) = self.ref_state.pins.iter().find(|p| p.id == pin_id).cloned() else {
            return;
        };
        let lx = self.pointer_local_x as i32 - HANDLE_PAD;
        let ly = self.pointer_local_y as i32 - HANDLE_PAD;
        let zone = hit_test_pin(lx, ly, pin.width, pin.height, true, pin.locked);

        match zone {
            HitZone::Button(ChromeButton::Close) => {
                self.apply_command(RefCommand::Close(pin_id));
            }
            HitZone::Button(ChromeButton::Lock) => {
                self.apply_command(RefCommand::ToggleLock(pin_id));
            }
            HitZone::Button(ChromeButton::OpacityDown) => {
                self.apply_command(RefCommand::SetOpacity {
                    id: pin_id,
                    opacity: pin.opacity - OPACITY_STEP,
                });
            }
            HitZone::Button(ChromeButton::OpacityUp) => {
                self.apply_command(RefCommand::SetOpacity {
                    id: pin_id,
                    opacity: pin.opacity + OPACITY_STEP,
                });
            }
            HitZone::Resize(edge) => {
                if self.ref_state.bring_to_front(&pin_id) {
                    self.needs_reconcile = true;
                }
                let gx = (pin.x - HANDLE_PAD) as f64 + self.pointer_local_x;
                let gy = (pin.y - HANDLE_PAD) as f64 + self.pointer_local_y;
                self.drag = Some(DragMode::Resize {
                    pin_id: pin_id.clone(),
                    edge,
                    start_x: pin.x,
                    start_y: pin.y,
                    start_w: pin.width,
                    start_h: pin.height,
                    start_global_x: gx,
                    start_global_y: gy,
                });
                self.drag_input_grab_dirty = true;
                self.mark_dirty(&pin_id);
            }
            HitZone::Body => {
                if pin.locked {
                    return;
                }
                if self.ref_state.bring_to_front(&pin_id) {
                    self.needs_reconcile = true;
                }
                let gx = (pin.x - HANDLE_PAD) as f64 + self.pointer_local_x;
                let gy = (pin.y - HANDLE_PAD) as f64 + self.pointer_local_y;
                self.drag = Some(DragMode::Move {
                    pin_id: pin_id.clone(),
                    start_pin_x: pin.x,
                    start_pin_y: pin.y,
                    start_global_x: gx,
                    start_global_y: gy,
                });
                self.drag_input_grab_dirty = true;
                self.set_cursor_shape(Shape::Grabbing);
                self.mark_dirty(&pin_id);
            }
        }
    }

    fn handle_left_release(&mut self) {
        let Some(drag) = self.drag.take() else {
            return;
        };
        let pin_id = match drag {
            DragMode::Move { pin_id, .. } | DragMode::Resize { pin_id, .. } => pin_id,
        };
        self.drag_input_grab_dirty = true;
        save_ref_state(&self.ref_state);
        self.mark_dirty(&pin_id);
        self.update_cursor_for_hover();
    }

    fn handle_drag_motion(&mut self) {
        let Some(drag) = self.drag.clone() else {
            return;
        };
        let (_, _, max_w, max_h) = self.work_area();
        match drag {
            DragMode::Move {
                pin_id,
                start_pin_x,
                start_pin_y,
                start_global_x,
                start_global_y,
            } => {
                let Some((gx, gy)) = self.pin_global_pointer(&pin_id) else {
                    return;
                };
                let dx = (gx - start_global_x).round() as i32;
                let dy = (gy - start_global_y).round() as i32;
                if let Some(pin) = self.ref_state.pins.iter_mut().find(|p| p.id == pin_id) {
                    pin.x = start_pin_x + dx;
                    pin.y = start_pin_y + dy;
                    if let Some(ps) = self.pin_surfaces.get(&pin_id) {
                        ps.subsurface
                            .set_position(pin.x - HANDLE_PAD, pin.y - HANDLE_PAD);
                        if let Some(parent) = &self.parent {
                            parent.surface.commit();
                        }
                    }
                }
            }
            DragMode::Resize {
                pin_id,
                edge,
                start_x,
                start_y,
                start_w,
                start_h,
                start_global_x,
                start_global_y,
            } => {
                let Some((gx, gy)) = self.pin_global_pointer(&pin_id) else {
                    return;
                };
                let dx = (gx - start_global_x).round() as i32;
                let dy = (gy - start_global_y).round() as i32;

                if let Some(pin) = self.ref_state.pins.iter_mut().find(|p| p.id == pin_id) {
                    let (new_x, new_y, new_w, new_h) = PinnedImageEntry::compute_aspect_resize(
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
                    if pin.x != new_x || pin.y != new_y || pin.width != new_w || pin.height != new_h
                    {
                        pin.x = new_x;
                        pin.y = new_y;
                        pin.width = new_w;
                        pin.height = new_h;
                        self.mark_dirty(&pin_id);
                    }
                }
            }
        }
    }

    fn process_pending_drops(&mut self) {
        let paths = std::mem::take(&mut self.pending_dropped_paths);
        for p in paths {
            self.pin_image_file(&p);
        }
        let pngs = std::mem::take(&mut self.pending_dropped_png);
        for bytes in pngs {
            if let Ok(img) = decode_image_bytes(&bytes) {
                self.pin_decoded_image_cached(img);
            }
        }
    }
}

delegate_noop!(WaylandApp: ignore WlCompositor);
delegate_noop!(WaylandApp: ignore WlSubcompositor);
delegate_noop!(WaylandApp: ignore WlShm);
delegate_noop!(WaylandApp: ignore WlShmPool);
delegate_noop!(WaylandApp: ignore WlBuffer);
delegate_noop!(WaylandApp: ignore WlRegion);
delegate_noop!(WaylandApp: ignore WlSurface);
delegate_noop!(WaylandApp: ignore WlSubsurface);
delegate_noop!(WaylandApp: ignore ZwlrLayerShellV1);
delegate_noop!(WaylandApp: ignore WpViewporter);
delegate_noop!(WaylandApp: ignore WpViewport);
delegate_noop!(WaylandApp: ignore WpCursorShapeManagerV1);
delegate_noop!(WaylandApp: ignore WpCursorShapeDeviceV1);
delegate_noop!(WaylandApp: ignore WlDataDeviceManager);

impl Dispatch<WlRegistry, ()> for WaylandApp {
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
                "wl_subcompositor" => {
                    state.subcompositor =
                        Some(registry.bind::<WlSubcompositor, _, _>(name, version.min(1), qh, ()));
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
                "wp_viewporter" => {
                    state.viewporter =
                        Some(registry.bind::<WpViewporter, _, _>(name, version.min(1), qh, ()));
                }
                "wp_cursor_shape_manager_v1" => {
                    state.cursor_shape_mgr = Some(registry.bind::<WpCursorShapeManagerV1, _, _>(
                        name,
                        version.min(1),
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
                "wl_output" => {
                    let _ = registry.bind::<WlOutput, _, _>(name, version.min(4), qh, ());
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<WlOutput, ()> for WaylandApp {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Mode {
            width,
            height,
            flags,
            ..
        } = event
            && flags
                .into_result()
                .is_ok_and(|f| f.contains(wl_output::Mode::Current))
            && width > 0
            && height > 0
        {
            state.screen_width = width as u32;
            state.screen_height = height as u32;
        }
    }
}

impl Dispatch<WlSeat, ()> for WaylandApp {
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
                let ptr = seat.get_pointer(qh, ());
                if let Some(mgr) = &state.cursor_shape_mgr {
                    state.cursor_shape_dev = Some(mgr.get_pointer(&ptr, qh, ()));
                }
                state.pointer = Some(ptr);
            }
            if state.data_device.is_none()
                && let Some(mgr) = &state.data_device_mgr
            {
                state.data_device = Some(mgr.get_data_device(seat, qh, ()));
            }
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for WaylandApp {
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
                if let Some(parent) = state.parent.as_mut() {
                    if width > 0 {
                        parent.width = width;
                    }
                    if height > 0 {
                        parent.height = height;
                    }
                    if let Some(vp) = &parent.viewport {
                        vp.set_destination(parent.width as i32, parent.height as i32);
                    }
                    parent
                        .surface
                        .attach(Some(&parent._transparent_buf.buffer), 0, 0);
                    parent.surface.commit();
                    parent.configured = true;
                }
                state.needs_reconcile = true;
            }
            Event::Closed => {
                state.parent = None;
                state.pin_surfaces.clear();
                state.surface_to_pin.clear();
            }
            _ => {}
        }
    }
}

impl Dispatch<WlPointer, ()> for WaylandApp {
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
                serial,
                surface,
                surface_x,
                surface_y,
            } => {
                state.pointer_serial = serial;
                state.pointer_local_x = surface_x;
                state.pointer_local_y = surface_y;
                state.pointer_on_parent = state
                    .parent
                    .as_ref()
                    .is_some_and(|p| p.surface.id() == surface.id());
                if state.drag.is_none() {
                    let prev = state.hovered_pin.clone();
                    let next = state.surface_to_pin.get(&surface.id()).cloned();
                    state.hovered_pin = next.clone();
                    if prev != next {
                        if let Some(id) = prev {
                            state.mark_dirty(&id);
                        }
                        if let Some(id) = next {
                            state.mark_dirty(&id);
                        }
                    }
                    state.update_cursor_for_hover();
                }
            }
            wl_pointer::Event::Leave { .. } => {
                state.pointer_on_parent = false;
                if state.drag.is_none()
                    && let Some(prev) = state.hovered_pin.take()
                {
                    state.mark_dirty(&prev);
                }
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                state.pointer_local_x = surface_x;
                state.pointer_local_y = surface_y;
                if state.drag.is_some() {
                    state.handle_drag_motion();
                } else {
                    state.update_cursor_for_hover();
                }
            }
            wl_pointer::Event::Button {
                button,
                state: btn_state,
                ..
            } => {
                if button == BTN_LEFT {
                    match btn_state.into_result() {
                        Ok(ButtonState::Pressed) => state.handle_left_press(),
                        Ok(ButtonState::Released) => state.handle_left_release(),
                        _ => {}
                    }
                }
            }
            wl_pointer::Event::Axis { axis, value, .. } => {
                if axis.into_result().is_ok_and(|a| a == Axis::VerticalScroll)
                    && let Some(pin_id) = state.hovered_pin.clone()
                    && let Some(pin) = state.ref_state.pins.iter_mut().find(|p| p.id == pin_id)
                    && !pin.locked
                {
                    let delta = if value < 0.0 { 0.05 } else { -0.05 };
                    pin.opacity = clamp_opacity(pin.opacity + delta);
                    save_ref_state(&state.ref_state);
                    state.mark_dirty(&pin_id);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlDataOffer, ()> for WaylandApp {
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

impl Dispatch<WlDataDevice, ()> for WaylandApp {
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
                id: Some(offer),
                ..
            } => {
                let oid = offer.id();
                let preferred = state.dnd_offers.get(&oid).and_then(|o| {
                    ["text/uri-list", "image/png", "image/jpeg", "image/webp"]
                        .into_iter()
                        .find(|m| o.mimes.iter().any(|x| x == m))
                        .map(str::to_string)
                });
                if let Some(mime) = preferred {
                    offer.accept(serial, Some(mime));
                    offer.set_actions(DndAction::Copy, DndAction::Copy);
                    state.active_dnd_offer = Some(oid);
                } else {
                    offer.accept(serial, None);
                    state.active_dnd_offer = None;
                }
            }
            wl_data_device::Event::Leave => {
                state.active_dnd_offer = None;
            }
            wl_data_device::Event::Drop => {
                let Some(oid) = state.active_dnd_offer.take() else {
                    return;
                };
                let Some(entry) = state.dnd_offers.remove(&oid) else {
                    return;
                };
                let mime = ["text/uri-list", "image/png", "image/jpeg", "image/webp"]
                    .into_iter()
                    .find(|m| entry.mimes.iter().any(|x| x == m));
                let Some(mime) = mime else {
                    entry.offer.destroy();
                    return;
                };
                if let Ok((mut reader, writer)) = UnixStream::pair() {
                    let _ = reader.set_read_timeout(Some(Duration::from_millis(1000)));
                    entry.offer.receive(mime.to_string(), writer.as_fd());
                    drop(writer);
                    let _ = conn.flush();
                    let mut buf = Vec::new();
                    let _ = reader.read_to_end(&mut buf);
                    if mime == "text/uri-list" {
                        if let Ok(text) = std::str::from_utf8(&buf) {
                            state.pending_dropped_paths.extend(parse_uri_list(text));
                        }
                    } else if !buf.is_empty() {
                        state.pending_dropped_png.push(buf);
                    }
                }
                entry.offer.finish();
                entry.offer.destroy();
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(
        WaylandApp,
        wl_data_device::WlDataDevice,
        [
            wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ())
        ]
    );
}

pub fn run() {
    let conn = Connection::connect_to_env().unwrap_or_else(|err| {
        eprintln!("omniput-ref: failed to connect to Wayland display: {err}");
        std::process::exit(1);
    });
    let control = ControlServer::bind(control_socket_path()).unwrap_or_else(|err| {
        eprintln!("omniput-ref: failed to bind control socket: {err}");
        std::process::exit(1);
    });

    let mut event_queue: EventQueue<WaylandApp> = conn.new_event_queue();
    let qh = event_queue.handle();
    let _registry = conn.display().get_registry(&qh, ());

    let mut app = WaylandApp::new();
    let _ = event_queue.roundtrip(&mut app);
    let _ = event_queue.roundtrip(&mut app);
    app.restore_saved_session();

    while !app.should_quit {
        for cmd in control.try_accept_commands() {
            app.apply_command(cmd);
        }
        app.process_pending_drops();
        if app.needs_reconcile {
            app.reconcile_surfaces(&qh);
        }
        if app.drag_input_grab_dirty {
            app.sync_drag_input_regions(&qh);
        }
        app.redraw_dirty_pins(&qh);
        let _ = conn.flush();

        if let Some(guard) = event_queue.prepare_read() {
            let wl_fd = guard.connection_fd();
            let ctrl_fd = control.as_fd();
            let mut fds = [
                PollFd::new(&wl_fd, PollFlags::IN),
                PollFd::new(&ctrl_fd, PollFlags::IN),
            ];
            let timeout = Timespec {
                tv_sec: 1,
                tv_nsec: 0,
            };
            let _ = poll(&mut fds, Some(&timeout));
            if fds[0].revents().contains(PollFlags::IN) {
                let _ = guard.read();
            } else {
                drop(guard);
            }
        }
        let _ = event_queue.dispatch_pending(&mut app);
    }
}
