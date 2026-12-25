//! Linux Wayland (Hyprland / wlroots) backend for `omniput-drop`.
//!
//! Draws the overlay, the zone at the screen edge and the card with arrived files
//! on layer surfaces, with Slint's `MinimalSoftwareWindow` over `wl_shm` buffers.
//! `wl_data_device` brings files in and takes them out.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use omniput_ipc::IpcEndpoint;
use omniput_module_sdk::LayoutDirection;
use omniput_module_sdk::control::{
    DEFAULT_CONTROL_TIMEOUT, UnixControlServer, runtime_socket_path, send_unix_command,
};
use omniput_surface::picker;
use omniput_surface::slint_sw::MultiWindowPlatform;
use omniput_surface::wayland_shm::ShmBuffer;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, ModelRc, PhysicalSize, SharedString, VecModel};
use wayland_client::backend::ObjectId;
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_callback::{self, WlCallback};
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_data_device::{self, WlDataDevice};
use wayland_client::protocol::wl_data_device_manager::{DndAction, WlDataDeviceManager};
use wayland_client::protocol::wl_data_offer::{self, WlDataOffer};
use wayland_client::protocol::wl_data_source::{self, WlDataSource};
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_pointer::{self, ButtonState, WlPointer};
use wayland_client::protocol::wl_region::WlRegion;
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::protocol::wl_shm::WlShm;
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::{
    Layer, ZwlrLayerShellV1,
};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::{
    Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1,
};

use crate::card::{Card, Placement, meant, meant_ids};
use crate::control::{DropCommand, parse_command};
use crate::engine::{DropEdge, DropUiSnapshot, EdgeSpot, EngineAction, EngineHandle, spawn_engine};
use crate::inbox::InboxFile;
use crate::storage::{parse_uri_list, to_uri_list};
use crate::zone::{self, Zone};
use crate::{DropDragIcon, DropEdgeZone, DropInboxCard, DropPeerItem, DropSenderOverlay, theme};

const SENDER_W: u32 = 360;
const SENDER_H: u32 = 264;
/// Size of the label that hangs on the pointer during a drag.
const ICON_W: u32 = 200;
const ICON_H: u32 = 36;
/// The daemon's crossing strip owns the same outermost pixel. It lies above and
/// steps aside only for drags, so this one takes nothing else from the user.
const EDGE_STRIP_THICKNESS: i32 = 1;
/// A drag leaves for a moment whenever the surface below it changes; only after
/// this long has it really gone elsewhere.
const DRAG_GONE_AFTER: Duration = Duration::from_millis(300);
/// How long the first movement of a drag on a sensor is waited for.
const FIRST_MOVEMENT: Duration = Duration::from_millis(150);
const BTN_LEFT: u32 = 0x110;
const PICK_TITLE: &str = "Send Files via omniput-drop";

pub fn control_socket_path() -> PathBuf {
    runtime_socket_path("omniput-drop.sock")
}

pub fn send_control_command(command: &str) -> io::Result<()> {
    send_unix_command(&control_socket_path(), command, DEFAULT_CONTROL_TIMEOUT)
}

struct LayerWindow {
    surface: WlSurface,
    layer_surface: ZwlrLayerSurfaceV1,
    width: u32,
    height: u32,
    configured: bool,
    buffer: Option<ShmBuffer>,
    /// Since when the compositor has been asked for the next frame of an
    /// animation; nothing is drawn before it answers.
    frame_asked: Option<Instant>,
}

/// A compositor need not ask for frames of a surface nobody sees. Then the
/// animation goes on at this pace.
const FRAME_TIMEOUT: Duration = Duration::from_millis(100);

impl LayerWindow {
    /// Whether an animation waits for the compositor.
    fn waits_for_frame(&self) -> bool {
        self.frame_asked
            .is_some_and(|at| at.elapsed() < FRAME_TIMEOUT)
    }

    /// Draws `sw` if it changed, and asks for the next frame while it moves.
    fn draw(&mut self, shm: &WlShm, qh: &QueueHandle<WaylandDrop>, sw: &MinimalSoftwareWindow) {
        if !self.configured || self.waits_for_frame() {
            return;
        }
        if self.buffer.is_none() {
            sw.request_redraw();
        }
        let (w, h) = (self.width, self.height);
        let mut drawn = None;
        sw.draw_if_needed(|renderer| {
            let mut pixels = vec![PremultipliedRgbaColor::default(); (w * h) as usize];
            renderer.render(&mut pixels, w as usize);
            drawn = Some(pixels);
        });
        let moves = sw.has_active_animations();
        self.frame_asked = moves.then(Instant::now);
        if moves {
            self.surface.frame(qh, self.surface.id());
        }
        if let Some(pixels) = &drawn {
            self.attach(shm, qh, pixels);
        }
        if moves || drawn.is_some() {
            self.surface.commit();
        }
    }

    fn attach(
        &mut self,
        shm: &WlShm,
        qh: &QueueHandle<WaylandDrop>,
        pixels: &[PremultipliedRgbaColor],
    ) {
        let (w, h) = (self.width, self.height);
        if let Ok(buf) =
            ShmBuffer::from_premultiplied_rgba(shm, qh, w, h, pixels, "omniput-drop-shm")
        {
            self.surface.attach(Some(buf.wl_buffer()), 0, 0);
            self.surface.damage_buffer(0, 0, w as i32, h as i32);
            self.buffer = Some(buf);
        }
    }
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
    /// The overlay in the middle of the screen.
    Sender,
    /// The card with the arrived files.
    Card,
}

/// Watches one [`DropEdge`] for file drags.
struct EdgeSensor {
    edge: DropEdge,
    win: LayerWindow,
}

/// A file drag above one of our surfaces.
struct FileDrag {
    surface: ObjectId,
    /// Over an empty desktop Hyprland keeps the drag on the last surface, so
    /// being on it does not mean that the pointer is.
    inside: bool,
    /// When and where it entered, until its first movement. Hyprland reports the
    /// middle of the surface as that place, so movements are more precise.
    entered: Option<(Instant, f64, f64)>,
}

/// Files being dragged out of the card.
struct OutgoingDrag {
    source: WlDataSource,
    ids: Vec<String>,
    uris: String,
    /// The files were handed over and the button released on the target. Only
    /// both together mean that they were taken: a target may look at them and
    /// refuse, and Hyprland reports a cancelled drag as finished, too.
    read: bool,
    dropped: bool,
    /// Keeps what hangs on the pointer.
    _icon: Option<DragIcon>,
}

struct DragIcon {
    surface: WlSurface,
    _buffer: ShmBuffer,
}

impl Drop for DragIcon {
    fn drop(&mut self) {
        self.surface.destroy();
    }
}

struct Output {
    global: u32,
    /// Empty until the compositor has told it.
    name: String,
    output: WlOutput,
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
    /// The zone at a screen edge, and where it is.
    zone_win: Option<(LayerWindow, EdgeSpot)>,
    sensors: Vec<EdgeSensor>,
    outputs: Vec<Output>,
    pending_edge_open: Option<EdgeSpot>,
    card_win: Option<(LayerWindow, Placement)>,
    sender_sw: Rc<MinimalSoftwareWindow>,
    zone_sw: Rc<MinimalSoftwareWindow>,
    card_sw: Rc<MinimalSoftwareWindow>,
    icon_sw: Rc<MinimalSoftwareWindow>,

    hovered: Option<SurfaceKind>,
    pointer_x: f32,
    pointer_y: f32,

    dnd_offers: HashMap<ObjectId, PendingDndOffer>,
    active_dnd_offer: Option<ObjectId>,
    drag: Option<FileDrag>,
    /// Since when no file drag has been over our surfaces.
    drag_gone_since: Option<Instant>,
    /// Dropped files and, if they were dropped at an edge, the PC behind it.
    dropped: Option<(Vec<PathBuf>, Option<String>)>,
    /// The last press of the left button, which a drag has to refer to.
    press: Option<(u32, WlSurface)>,
    outgoing: Option<OutgoingDrag>,
    /// IDs of files that were dragged out.
    taken: Vec<String>,
}

impl WaylandDrop {
    fn surface_kind(&self, id: &ObjectId) -> Option<SurfaceKind> {
        if self
            .sender_win
            .as_ref()
            .is_some_and(|w| w.surface.id() == *id)
        {
            return Some(SurfaceKind::Sender);
        }
        if self
            .card_win
            .as_ref()
            .is_some_and(|(w, _)| w.surface.id() == *id)
        {
            return Some(SurfaceKind::Card);
        }
        None
    }

    /// The sender overlay or edge sensor with this surface.
    fn drop_window(&self, id: &ObjectId) -> Option<&LayerWindow> {
        self.sender_win
            .iter()
            .chain(self.zone_win.iter().map(|(win, _)| win))
            .chain(self.sensors.iter().map(|s| &s.win))
            .find(|w| w.surface.id() == *id)
    }

    /// Follows a file drag at `(x, y)` on the surface it entered.
    fn track_drag(&mut self, x: f64, y: f64) {
        let Some(drag) = self.drag.as_ref() else {
            return;
        };
        let inside = self.drop_window(&drag.surface).is_some_and(|w| {
            (0.0..f64::from(w.width)).contains(&x) && (0.0..f64::from(w.height)).contains(&y)
        });
        if inside {
            self.drag_gone_since = None;
        } else if self.drag_gone_since.is_none() {
            self.drag_gone_since = Some(Instant::now());
        }
        if let Some(drag) = self.drag.as_mut() {
            drag.inside = inside;
        }
    }

    /// Asks for the overlay if the drag is on an edge sensor at `(x, y)`.
    fn open_at_edge(&mut self, x: f64, y: f64) {
        let Some(drag) = &self.drag else {
            return;
        };
        let sensor = self
            .sensors
            .iter()
            .find(|s| s.win.surface.id() == drag.surface);
        if let Some(EdgeSensor { edge, .. }) = sensor {
            let at = edge.along(x as i32, y as i32);
            let open = self.zone_win.as_ref().map(|(_, spot)| spot);
            if !open.is_some_and(|spot| spot.covers(edge, at, zone::window_size(spot))) {
                let edge = edge.clone();
                self.pending_edge_open = Some(EdgeSpot { edge, at });
            }
        }
    }

    /// PC that files dropped on `surface` go to, if that is already decided.
    fn target_of(&self, surface: &ObjectId) -> Option<String> {
        let sensor = self.sensors.iter().find(|s| s.win.surface.id() == *surface);
        let edge = match sensor {
            Some(sensor) => &sensor.edge,
            None => {
                let (win, spot) = self.zone_win.as_ref()?;
                if win.surface.id() != *surface {
                    return None;
                }
                &spot.edge
            }
        };
        Some(edge.peer.fingerprint.clone())
    }

    fn output(&self, name: &str) -> Option<&WlOutput> {
        self.outputs
            .iter()
            .find(|o| o.name == name)
            .map(|o| &o.output)
    }

    /// Keeps one sensor per edge on every connected output.
    fn sync_sensors(&mut self, qh: &QueueHandle<Self>, edges: &[DropEdge]) {
        let present: Vec<&DropEdge> = edges
            .iter()
            .filter(|e| self.output(&e.display.name).is_some())
            .collect();
        if self
            .sensors
            .iter()
            .map(|s| &s.edge)
            .eq(present.iter().copied())
        {
            return;
        }
        let (Some(comp), Some(ls)) = (self.compositor.clone(), self.layer_shell.clone()) else {
            return;
        };
        self.sensors = present
            .into_iter()
            .map(|edge| {
                let (x, y, w, h) = edge.strip(EDGE_STRIP_THICKNESS);
                let surface = comp.create_surface(qh, ());
                let layer_surface = ls.get_layer_surface(
                    &surface,
                    self.output(&edge.display.name),
                    Layer::Top,
                    "omniput-drop-edge".to_string(),
                    qh,
                    (),
                );
                let size = (w.max(1) as u32, h.max(1) as u32);
                layer_surface.set_size(size.0, size.1);
                layer_surface.set_anchor(Anchor::Top | Anchor::Left);
                layer_surface.set_margin(y, 0, 0, x);
                layer_surface.set_exclusive_zone(-1);
                layer_surface.set_keyboard_interactivity(KeyboardInteractivity::None);
                surface.commit();
                EdgeSensor {
                    edge: edge.clone(),
                    win: LayerWindow {
                        surface,
                        layer_surface,
                        width: size.0,
                        height: size.1,
                        configured: false,
                        buffer: None,
                        frame_asked: None,
                    },
                }
            })
            .collect();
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
            frame_asked: None,
        });
    }

    fn ensure_zone(&mut self, qh: &QueueHandle<Self>, spot: Option<&EdgeSpot>) {
        if self.zone_win.as_ref().map(|(_, at)| at) == spot {
            return;
        }
        self.zone_win = None;
        let (Some(comp), Some(ls), Some(spot)) =
            (self.compositor.as_ref(), self.layer_shell.as_ref(), spot)
        else {
            return;
        };
        let size = zone::window_size(spot);
        let (x, y) = spot.overlay_origin(size.0, size.1);
        let (w, h) = (size.0 as u32, size.1 as u32);
        let surface = comp.create_surface(qh, ());
        let layer_surface = ls.get_layer_surface(
            &surface,
            self.output(&spot.edge.display.name),
            Layer::Overlay,
            "omniput-drop-zone".to_string(),
            qh,
            (),
        );
        layer_surface.set_size(w, h);
        layer_surface.set_anchor(Anchor::Top | Anchor::Left);
        layer_surface.set_margin(y, 0, 0, x);
        layer_surface.set_exclusive_zone(-1);
        layer_surface.set_keyboard_interactivity(KeyboardInteractivity::None);
        surface.commit();
        self.zone_sw.set_size(PhysicalSize::new(w, h));
        let win = LayerWindow {
            surface,
            layer_surface,
            width: w,
            height: h,
            configured: false,
            buffer: None,
            frame_asked: None,
        };
        self.zone_win = Some((win, spot.clone()));
    }

    fn ensure_card(&mut self, qh: &QueueHandle<Self>, wanted: Option<&Placement>) {
        if self.card_win.as_ref().map(|(_, at)| at) == wanted {
            return;
        }
        let Some(wanted) = wanted else {
            self.card_win = None;
            if self.hovered == Some(SurfaceKind::Card) {
                self.hovered = None;
            }
            return;
        };
        let (width, height) = wanted.size;
        let (x, y) = wanted.spot.overlay_origin(width, height);
        let Some(comp) = self.compositor.as_ref() else {
            return;
        };
        // The outermost pixels stay free: they lead to the other PC.
        let set_input = |surface: &WlSurface| {
            let (left, top, right, bottom) = match wanted.spot.edge.side {
                LayoutDirection::Left => (1, 0, 0, 0),
                LayoutDirection::Up => (0, 1, 0, 0),
                LayoutDirection::Right => (0, 0, 1, 0),
                LayoutDirection::Down => (0, 0, 0, 1),
            };
            let region = comp.create_region(qh, ());
            region.add(left, top, width - left - right, height - top - bottom);
            surface.set_input_region(Some(&region));
            region.destroy();
        };
        let size = (width as u32, height as u32);

        if let Some((win, at)) = self.card_win.as_mut()
            && at.spot == wanted.spot
        {
            // More or fewer files: the same window in another size.
            win.layer_surface.set_size(size.0, size.1);
            win.layer_surface.set_margin(y, 0, 0, x);
            set_input(&win.surface);
            win.surface.commit();
            win.configured = false;
            at.size = wanted.size;
            return;
        }

        self.card_win = None;
        let Some(ls) = self.layer_shell.as_ref() else {
            return;
        };
        let surface = comp.create_surface(qh, ());
        let layer_surface = ls.get_layer_surface(
            &surface,
            self.output(&wanted.spot.edge.display.name),
            Layer::Overlay,
            "omniput-drop-inbox".to_string(),
            qh,
            (),
        );
        layer_surface.set_size(size.0, size.1);
        layer_surface.set_anchor(Anchor::Top | Anchor::Left);
        layer_surface.set_margin(y, 0, 0, x);
        layer_surface.set_exclusive_zone(-1);
        layer_surface.set_keyboard_interactivity(KeyboardInteractivity::None);
        set_input(&surface);
        surface.commit();
        let win = LayerWindow {
            surface,
            layer_surface,
            width: size.0,
            height: size.1,
            configured: false,
            buffer: None,
            frame_asked: None,
        };
        self.card_win = Some((win, wanted.clone()));
    }

    /// Lets the user drag `files` out of the card.
    fn start_drag(&mut self, qh: &QueueHandle<Self>, files: &[&InboxFile]) {
        let (Some(mgr), Some(device), Some((serial, origin))) =
            (&self.data_device_mgr, &self.data_device, &self.press)
        else {
            return;
        };
        if files.is_empty() || self.outgoing.is_some() {
            return;
        }
        let source = mgr.create_data_source(qh, ());
        source.offer("text/uri-list".to_string());
        // Never a move: the files are not the target's to delete.
        source.set_actions(DndAction::Copy);
        let icon = self.drag_icon(qh);
        device.start_drag(
            Some(&source),
            origin,
            icon.as_ref().map(|i| &i.surface),
            *serial,
        );
        // Its content counts only once it has its role.
        if let Some(icon) = &icon {
            icon.surface.attach(Some(icon._buffer.wl_buffer()), 0, 0);
            icon.surface
                .damage_buffer(0, 0, ICON_W as i32, ICON_H as i32);
            icon.surface.commit();
        }
        self.outgoing = Some(OutgoingDrag {
            source,
            ids: files.iter().map(|f| f.id.clone()).collect(),
            uris: to_uri_list(files.iter().map(|f| f.path.as_path())),
            read: false,
            dropped: false,
            _icon: icon,
        });
        // The compositor has the button now; the card will not see its release.
        self.card_sw.dispatch_event(WindowEvent::PointerReleased {
            position: LogicalPosition::new(-1.0, -1.0),
            button: PointerEventButton::Left,
        });
        self.card_sw.dispatch_event(WindowEvent::PointerExited);
        self.hovered = None;
        self.press = None;
    }

    fn drag_icon(&self, qh: &QueueHandle<Self>) -> Option<DragIcon> {
        let (comp, shm) = (self.compositor.as_ref()?, self.shm.as_ref()?);
        self.icon_sw.set_size(PhysicalSize::new(ICON_W, ICON_H));
        self.icon_sw.request_redraw();
        let mut pixels = vec![PremultipliedRgbaColor::default(); (ICON_W * ICON_H) as usize];
        self.icon_sw.draw_if_needed(|renderer| {
            renderer.render(&mut pixels, ICON_W as usize);
        });
        let label = "omniput-drop-shm";
        let buffer =
            ShmBuffer::from_premultiplied_rgba(shm, qh, ICON_W, ICON_H, &pixels, label).ok()?;
        Some(DragIcon {
            surface: comp.create_surface(qh, ()),
            _buffer: buffer,
        })
    }

    fn render_windows(&mut self, qh: &QueueHandle<Self>) {
        let Some(shm) = self.shm.as_ref() else {
            return;
        };
        if let Some(win) = self.sender_win.as_mut() {
            win.draw(shm, qh, &self.sender_sw);
        }
        if let Some((win, _)) = self.zone_win.as_mut() {
            win.draw(shm, qh, &self.zone_sw);
        }
        if let Some((win, _)) = self.card_win.as_mut() {
            win.draw(shm, qh, &self.card_sw);
        }
        for win in self.sensors.iter_mut().map(|s| &mut s.win) {
            if win.configured && win.buffer.is_none() {
                let pixels =
                    vec![PremultipliedRgbaColor::default(); (win.width * win.height) as usize];
                win.attach(shm, qh, &pixels);
                win.surface.commit();
            }
        }
    }

    fn windows_mut(&mut self) -> impl Iterator<Item = &mut LayerWindow> {
        self.sender_win
            .iter_mut()
            .chain(self.zone_win.iter_mut().map(|(win, _)| win))
            .chain(self.card_win.iter_mut().map(|(win, _)| win))
    }

    /// Whether an animation can be drawn right now, without waiting.
    fn has_frame_due(&self) -> bool {
        let due = |win: Option<&LayerWindow>, sw: &MinimalSoftwareWindow| {
            win.is_some_and(|w| w.configured && !w.waits_for_frame()) && sw.has_active_animations()
        };
        due(self.sender_win.as_ref(), &self.sender_sw)
            || due(self.zone_win.as_ref().map(|(win, _)| win), &self.zone_sw)
            || due(self.card_win.as_ref().map(|(win, _)| win), &self.card_sw)
    }
}

impl Dispatch<WlCallback, ObjectId> for WaylandDrop {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        surface: &ObjectId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event
            && let Some(win) = state.windows_mut().find(|w| w.surface.id() == *surface)
        {
            win.frame_asked = None;
        }
    }
}

delegate_noop!(WaylandDrop: ignore WlRegion);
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
        if let wl_registry::Event::GlobalRemove { name } = &event {
            state.outputs.retain(|o| o.global != *name);
        }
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
                    state.layer_shell =
                        Some(registry.bind::<ZwlrLayerShellV1, _, _>(name, version.min(4), qh, ()));
                }
                "wl_output" => {
                    state.outputs.push(Output {
                        global: name,
                        name: String::new(),
                        output: registry.bind::<WlOutput, _, _>(name, version.min(4), qh, name),
                    });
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
                    state.seat = Some(registry.bind::<WlSeat, _, _>(name, version.min(7), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<WlOutput, u32> for WaylandDrop {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event
            && let Some(output) = state.outputs.iter_mut().find(|o| o.global == *global)
        {
            output.name = name;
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
                    state
                        .sender_sw
                        .set_size(PhysicalSize::new(w.width, w.height));
                } else if let Some(sensor) = state
                    .sensors
                    .iter_mut()
                    .find(|s| s.win.layer_surface.id() == layer_surface.id())
                {
                    // Its size never changes, so neither does its buffer.
                    sensor.win.configured = true;
                } else if let Some((zone, _)) = state
                    .zone_win
                    .as_mut()
                    .filter(|(w, _)| w.layer_surface.id() == layer_surface.id())
                {
                    zone.configured = true;
                } else if let Some((card, at)) = state
                    .card_win
                    .as_mut()
                    .filter(|(w, _)| w.layer_surface.id() == layer_surface.id())
                {
                    // An answer to an earlier size may still be on its way.
                    if (width as i32, height as i32) == at.size {
                        (card.width, card.height) = (width, height);
                        card.configured = true;
                        card.buffer = None;
                        state.card_sw.set_size(PhysicalSize::new(width, height));
                    }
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
                state
                    .zone_win
                    .take_if(|(w, _)| w.layer_surface.id() == layer_surface.id());
                state
                    .sensors
                    .retain(|s| s.win.layer_surface.id() != layer_surface.id());
                state
                    .card_win
                    .take_if(|(w, _)| w.layer_surface.id() == layer_surface.id());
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
                        state
                            .sender_sw
                            .dispatch_event(WindowEvent::PointerMoved { position: pos });
                    }
                    Some(SurfaceKind::Card) => {
                        state
                            .card_sw
                            .dispatch_event(WindowEvent::PointerMoved { position: pos });
                    }
                    _ => {}
                }
            }
            wl_pointer::Event::Leave { .. } => match state.hovered.take() {
                Some(SurfaceKind::Sender) => {
                    state.sender_sw.dispatch_event(WindowEvent::PointerExited);
                }
                Some(SurfaceKind::Card) => {
                    state.card_sw.dispatch_event(WindowEvent::PointerExited);
                }
                _ => {}
            },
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
                        state
                            .sender_sw
                            .dispatch_event(WindowEvent::PointerMoved { position: pos });
                    }
                    Some(SurfaceKind::Card) => {
                        state
                            .card_sw
                            .dispatch_event(WindowEvent::PointerMoved { position: pos });
                    }
                    _ => {}
                }
            }
            wl_pointer::Event::Button {
                serial,
                button: BTN_LEFT,
                state: btn_state,
                ..
            } => {
                let pressed = matches!(btn_state.into_result(), Ok(ButtonState::Pressed));
                state.press = match &state.card_win {
                    Some((win, _)) if pressed && state.hovered == Some(SurfaceKind::Card) => {
                        Some((serial, win.surface.clone()))
                    }
                    _ => None,
                };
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
                        Some(SurfaceKind::Card) => state.card_sw.dispatch_event(ev),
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

impl Dispatch<WlDataSource, ()> for WaylandDrop {
    fn event(
        state: &mut Self,
        source: &WlDataSource,
        event: wl_data_source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(drag) = state.outgoing.as_mut().filter(|d| d.source == *source) else {
            return;
        };
        match event {
            wl_data_source::Event::Send { fd, .. } => {
                drag.read = true;
                let uris = drag.uris.clone();
                // The reader sets the pace, so not on this thread.
                std::thread::spawn(move || {
                    let _ = fs::File::from(fd).write_all(uris.as_bytes());
                });
            }
            wl_data_source::Event::DndDropPerformed => drag.dropped = true,
            wl_data_source::Event::DndFinished | wl_data_source::Event::Cancelled => {
                let finished = matches!(event, wl_data_source::Event::DndFinished);
                if finished && drag.read && drag.dropped {
                    state.taken.append(&mut drag.ids);
                }
                source.destroy();
                state.outgoing = None;
            }
            _ => {}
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
                x,
                y,
            } => {
                let oid = offer.id();
                // Files on their way out are not for this module.
                let own = state.outgoing.is_some();
                let has_uri = !own
                    && state
                        .dnd_offers
                        .get(&oid)
                        .is_some_and(|o| o.mimes.iter().any(|m| m == "text/uri-list"));
                if has_uri {
                    offer.accept(serial, Some("text/uri-list".to_string()));
                    offer.set_actions(DndAction::Copy, DndAction::Copy);
                    state.active_dnd_offer = Some(oid);
                    state.drag = Some(FileDrag {
                        surface: surface.id(),
                        inside: true,
                        entered: Some((Instant::now(), x, y)),
                    });
                    state.track_drag(x, y);
                } else {
                    offer.accept(serial, None);
                    state.active_dnd_offer = None;
                }
            }
            wl_data_device::Event::Motion { x, y, .. } => {
                if let Some(drag) = state.drag.as_mut() {
                    drag.entered = None;
                }
                state.track_drag(x, y);
                state.open_at_edge(x, y);
            }
            wl_data_device::Event::Leave => {
                state.active_dnd_offer = None;
                if state.drag.take().is_some() && state.drag_gone_since.is_none() {
                    state.drag_gone_since = Some(Instant::now());
                }
            }
            wl_data_device::Event::Drop => {
                let drag = state.drag.take();
                let Some(oid) = state.active_dnd_offer.take() else {
                    return;
                };
                let Some(entry) = state.dnd_offers.remove(&oid) else {
                    return;
                };
                let Some(drag) = drag.filter(|d| d.inside) else {
                    // Destroying an offer that was not received cancels the drag.
                    entry.offer.destroy();
                    return;
                };
                let target = state.target_of(&drag.surface);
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
                        state.dropped = Some((parse_uri_list(text), target));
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

fn sync_ui_from_snapshot(sender_ui: &DropSenderOverlay, snap: &DropUiSnapshot, dnd_hover: bool) {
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
}

pub fn run(ipc_override: Option<IpcEndpoint>, open_now: bool) {
    let conn = Connection::connect_to_env().unwrap_or_else(|err| {
        eprintln!("omniput-drop: failed to connect to Wayland display: {err}");
        std::process::exit(1);
    });
    let control =
        UnixControlServer::bind(control_socket_path(), "omniput-drop").unwrap_or_else(|err| {
            eprintln!("omniput-drop: failed to bind control socket: {err}");
            std::process::exit(1);
        });

    let windows_queue: Rc<RefCell<VecDeque<Rc<MinimalSoftwareWindow>>>> =
        Rc::new(RefCell::new(VecDeque::new()));
    slint::platform::set_platform(Box::new(MultiWindowPlatform::new(Rc::clone(
        &windows_queue,
    ))))
    .expect("failed to install Slint platform");

    let resolved_theme = theme::resolve_system();
    let sender_ui = DropSenderOverlay::new().expect("create DropSenderOverlay");
    let sender_sw = windows_queue
        .borrow_mut()
        .pop_front()
        .expect("sender software window");
    theme::apply_to_window(&sender_ui, &resolved_theme);
    let _ = sender_ui.show();

    let zone_ui = DropEdgeZone::new().expect("create DropEdgeZone");
    let zone_sw = windows_queue
        .borrow_mut()
        .pop_front()
        .expect("zone software window");
    theme::apply_to_window(&zone_ui, &resolved_theme);
    let _ = zone_ui.show();
    let motion = theme::motion(&resolved_theme);
    let mut zone = Zone::new(motion);

    let card_ui = DropInboxCard::new().expect("create DropInboxCard");
    let card_sw = windows_queue
        .borrow_mut()
        .pop_front()
        .expect("card software window");
    theme::apply_to_window(&card_ui, &resolved_theme);
    let _ = card_ui.show();
    let mut card = Card::new(motion.exit);

    let icon_ui = DropDragIcon::new().expect("create DropDragIcon");
    let icon_sw = windows_queue
        .borrow_mut()
        .pop_front()
        .expect("drag icon software window");
    theme::apply_to_window(&icon_ui, &resolved_theme);
    let _ = icon_ui.show();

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
                for p in picker::pick_files(PICK_TITLE) {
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
    // Which files a drag that has just begun is about; it can only start where
    // the Wayland state is at hand.
    let drag_wanted: Rc<RefCell<Option<String>>> = Rc::default();
    {
        let wanted = Rc::clone(&drag_wanted);
        card_ui.on_drag_requested(move |id| *wanted.borrow_mut() = Some(id.to_string()));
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
        zone_win: None,
        sensors: Vec::new(),
        outputs: Vec::new(),
        pending_edge_open: None,
        card_win: None,
        sender_sw,
        zone_sw,
        card_sw,
        icon_sw,
        hovered: None,
        pointer_x: 0.0,
        pointer_y: 0.0,
        dnd_offers: HashMap::new(),
        active_dnd_offer: None,
        drag: None,
        drag_gone_since: None,
        dropped: None,
        press: None,
        outgoing: None,
        taken: Vec::new(),
    };

    let _ = event_queue.roundtrip(&mut state);
    let _ = event_queue.roundtrip(&mut state);

    let mut should_quit = false;

    while !should_quit {
        slint::platform::update_timers_and_animations();

        for line in control.try_accept_lines() {
            if line.eq_ignore_ascii_case("refresh") {
                continue;
            }
            if let Some(cmd) = parse_command(&line) {
                match cmd {
                    DropCommand::Open => engine.send(EngineAction::OpenSender),
                    DropCommand::Close => engine.send(EngineAction::CloseSender),
                    DropCommand::SendPath(p) => {
                        engine.send(EngineAction::QueueFiles(vec![PathBuf::from(p)]));
                    }
                    DropCommand::PickAndSend => {
                        std::thread::spawn(|| {
                            for p in picker::pick_files(PICK_TITLE) {
                                let _ = send_control_command(&format!("send {}", p.display()));
                            }
                        });
                    }
                    DropCommand::Quit => {
                        should_quit = true;
                    }
                }
            }
        }

        // A drag that entered and rests has only the place it entered at.
        let resting = state.drag.as_ref().and_then(|d| d.entered);
        if let Some((_, x, y)) = resting.filter(|(at, ..)| at.elapsed() >= FIRST_MOVEMENT)
            && let Some(drag) = state.drag.as_mut()
        {
            drag.entered = None;
            state.open_at_edge(x, y);
        }
        if let Some(spot) = state.pending_edge_open.take() {
            engine.send(EngineAction::OpenSenderAtEdge(spot));
        }
        if let Some((paths, target)) = state.dropped.take() {
            engine.send(match target {
                Some(peer) => {
                    zone.files_dropped(Instant::now());
                    EngineAction::SendFiles(paths, peer)
                }
                None => EngineAction::QueueFiles(paths),
            });
        }

        let snap = engine.snapshot();
        let dragged_over = state.drag.as_ref().is_some_and(|d| d.inside);
        sync_ui_from_snapshot(&sender_ui, &snap, dragged_over);
        let drag_is_gone = state
            .drag_gone_since
            .is_some_and(|since| since.elapsed() >= DRAG_GONE_AFTER);
        if drag_is_gone && snap.sender_open && snap.sender_spot.is_some() {
            engine.send(EngineAction::CloseSenderIfIdle);
        }
        let zone_drawn = state.zone_win.as_ref();
        if zone_drawn.is_some_and(|(win, spot)| win.buffer.is_some() && zone.spot() == Some(spot)) {
            zone.window_ready();
        }
        if zone.update(&snap, dragged_over, Instant::now()) {
            engine.send(EngineAction::CloseSender);
        }
        zone.show(&zone_ui, &snap);
        state.ensure_zone(&qh, zone.spot());
        state.ensure_sender(&qh, snap.sender_open && snap.sender_spot.is_none());
        state.sync_sensors(&qh, &snap.edges);
        let card_drawn = state.card_win.as_ref().is_some_and(|(win, at)| {
            win.buffer.is_some() && card.placement().map(|p| &p.spot) == Some(&at.spot)
        });
        if card_drawn {
            card.window_ready();
        }
        card.show(&card_ui, &snap, Instant::now());
        state.ensure_card(&qh, card.placement());
        if let Some(id) = drag_wanted.borrow_mut().take() {
            let files = meant(&snap.inbox, &id);
            icon_ui.set_label(SharedString::from(match files.as_slice() {
                [one] => one.file_name.clone(),
                many => format!("{} files", many.len()),
            }));
            state.start_drag(&qh, &files);
        }
        if !state.taken.is_empty() {
            engine.send(EngineAction::TakeFiles(std::mem::take(&mut state.taken)));
        }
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
                tv_nsec: if state.has_frame_due() {
                    0
                } else {
                    100_000_000
                },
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
