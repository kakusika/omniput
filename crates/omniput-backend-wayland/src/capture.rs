//! Synchronous Wayland capture backend (`EdgeMonitor` + `CaptureBackend`)
//! built on `zwlr_layer_shell_v1`, `zwp_keyboard_shortcuts_inhibit_manager_v1`,
//! `zwp_pointer_constraints_v1`, and `zwp_relative_pointer_v1`.

use std::ops::ControlFlow;
use std::time::{Duration, Instant};

use omniput_backend::{
    CaptureBackend, CaptureSession, ControlledState, Edge, EdgeHit, EdgeMonitor, GrabFocus,
    GrabGuard, GrabRelease, GrabReport, GrabReportSink, GrabTransition, ReleaseCursorHint,
};
use omniput_proto::{ButtonCode, Event, KeyCode, KeyState};
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_region,
    wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1, zwp_keyboard_shortcuts_inhibitor_v1,
};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_locked_pointer_v1, zwp_pointer_constraints_v1,
};
use wayland_protocols::wp::relative_pointer::zv1::client::{
    zwp_relative_pointer_manager_v1, zwp_relative_pointer_v1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::error::WaylandError;
use crate::math::{
    MotionAccumulator, OutputGeometry, ScrollCaptureAccumulator, center_cursor_hint,
    edge_position_ratio, inward_cursor_hint, is_outer_edge,
};
use crate::wayland_util::{
    OutputEntry, PostReleaseBarrier, StripKey, create_solid_shm_buffer, dispatch_until,
};

const DEFAULT_UNLOCK_NUDGE_PX: f64 = 8.0;
const GRAB_CONFIGURE_TIMEOUT: Duration = Duration::from_secs(2);

/// Visual appearance of the 1-pixel edge-detection strips.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StripAppearance {
    /// Fully transparent (`ARGB8888 = [0, 0, 0, 0]`), invisible on the desktop.
    #[default]
    Transparent,
    /// Solid or translucent BGRA8888 color (`[B, G, R, A]`, premultiplied alpha),
    /// useful for visual verification in the `edges` example.
    Visible { bgra: [u8; 4] },
}

impl StripAppearance {
    /// Translucent amber strip color (`[0, 140, 220, 220]` in BGRA8888).
    pub const VISIBLE_AMBER: Self = Self::Visible {
        bgra: [0, 140, 220, 220],
    };

    const fn bgra_bytes(self) -> [u8; 4] {
        match self {
            Self::Transparent => [0, 0, 0, 0],
            Self::Visible { bgra } => bgra,
        }
    }
}

/// Configuration for [`WaylandCaptureBackend`].
#[derive(Debug, Clone, Copy)]
pub struct WaylandCaptureConfig {
    /// Appearance of the 1-pixel edge strips (`Transparent` by default).
    pub strip_appearance: StripAppearance,
    /// Distance in logical pixels nudged inward via
    /// `zwp_locked_pointer_v1::set_cursor_position_hint` on release.
    pub unlock_nudge_px: f64,
}

impl Default for WaylandCaptureConfig {
    fn default() -> Self {
        Self {
            strip_appearance: StripAppearance::Transparent,
            unlock_nudge_px: DEFAULT_UNLOCK_NUDGE_PX,
        }
    }
}

/// Snapshot of a connected Wayland output's logical geometry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputInfo {
    pub id: u32,
    pub name: Option<String>,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LayerSurfaceKind {
    Strip(StripKey),
    Grab,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncKind {
    PostRelease(u64),
}

#[derive(Default)]
struct SurfaceBacking {
    viewport: Option<wp_viewport::WpViewport>,
    fallback_buffer: Option<wl_buffer::WlBuffer>,
}

impl SurfaceBacking {
    fn destroy(self) {
        if let Some(vp) = self.viewport {
            vp.destroy();
        }
        if let Some(buf) = self.fallback_buffer {
            buf.destroy();
        }
    }
}

struct EdgeStrip {
    key: StripKey,
    surface: wl_surface::WlSurface,
    layer_surface: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    backing: SurfaceBacking,
    width: u32,
    height: u32,
    configured: bool,
    closed: bool,
}

impl EdgeStrip {
    fn destroy(self) {
        self.backing.destroy();
        self.layer_surface.destroy();
        self.surface.destroy();
    }
}

struct ActiveGrab {
    surface: wl_surface::WlSurface,
    layer_surface: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    backing: SurfaceBacking,
    inhibitor: Option<zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1>,
    locked_pointer: Option<zwp_locked_pointer_v1::ZwpLockedPointerV1>,
    relative_pointer: Option<zwp_relative_pointer_v1::ZwpRelativePointerV1>,
    target_output_id: Option<u32>,
    configured_size: Option<(u32, u32)>,
    closed: bool,
    last_pointer_enter_serial: Option<u32>,
    started_at: Instant,
    report: GrabReport,
}

struct CaptureState {
    config: WaylandCaptureConfig,
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    viewporter: Option<wp_viewporter::WpViewporter>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    seat: Option<wl_seat::WlSeat>,
    relative_pointer_manager: Option<zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1>,
    pointer_constraints: Option<zwp_pointer_constraints_v1::ZwpPointerConstraintsV1>,
    shortcuts_inhibit_manager:
        Option<zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1>,
    xdg_output_manager: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,

    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    /// Where the compositor last put pointer focus among our surfaces.
    pointer_focus: GrabFocus,
    /// Where the compositor last put keyboard focus among our surfaces.
    keyboard_focus: GrabFocus,

    strip_unit_buffer: Option<wl_buffer::WlBuffer>,
    grab_unit_buffer: Option<wl_buffer::WlBuffer>,

    outputs: Vec<OutputEntry>,
    monitored_edges: Vec<Edge>,
    strips: Vec<EdgeStrip>,
    strips_dirty: bool,
    strips_suppressed: bool,

    grab: Option<ActiveGrab>,
    controlled: bool,
    motion_acc: MotionAccumulator,
    scroll_acc: ScrollCaptureAccumulator,
    pending_events: Vec<Event>,
    pending_hits: Vec<EdgeHit>,
    last_hit: Option<EdgeHit>,
    release_hint: Option<ReleaseCursorHint>,
    post_release_barrier: PostReleaseBarrier,
    release_sync_seq: u64,
    grab_report_sink: Option<GrabReportSink>,
}

impl CaptureState {
    fn new(config: WaylandCaptureConfig) -> Self {
        Self {
            config,
            compositor: None,
            shm: None,
            viewporter: None,
            layer_shell: None,
            seat: None,
            relative_pointer_manager: None,
            pointer_constraints: None,
            shortcuts_inhibit_manager: None,
            xdg_output_manager: None,
            pointer: None,
            keyboard: None,
            pointer_focus: GrabFocus::Elsewhere,
            keyboard_focus: GrabFocus::Elsewhere,
            strip_unit_buffer: None,
            grab_unit_buffer: None,
            outputs: Vec::new(),
            monitored_edges: Vec::new(),
            strips: Vec::new(),
            strips_dirty: false,
            strips_suppressed: false,
            grab: None,
            controlled: false,
            motion_acc: MotionAccumulator::new(),
            scroll_acc: ScrollCaptureAccumulator::new(),
            pending_events: Vec::with_capacity(128),
            pending_hits: Vec::with_capacity(16),
            last_hit: None,
            release_hint: None,
            post_release_barrier: PostReleaseBarrier::new(),
            release_sync_seq: 0,
            grab_report_sink: None,
        }
    }

    /// Classifies `surface` as the grab surface, an edge strip, or neither.
    fn classify_surface(&self, surface: &wl_surface::WlSurface) -> GrabFocus {
        let id = surface.id();
        if self.grab.as_ref().is_some_and(|g| g.surface.id() == id) {
            GrabFocus::GrabSurface
        } else if self.strips.iter().any(|s| s.surface.id() == id) {
            GrabFocus::EdgeStrip
        } else {
            GrabFocus::Elsewhere
        }
    }

    /// Adds `transition` to the active grab's report, if a grab is active.
    fn record_grab_transition(&mut self, transition: GrabTransition) {
        if let Some(grab) = &mut self.grab {
            grab.report.record(grab.started_at.elapsed(), transition);
        }
    }

    fn set_pointer_focus(&mut self, focus: GrabFocus) {
        if self.pointer_focus != focus {
            self.pointer_focus = focus;
            self.record_grab_transition(GrabTransition::PointerFocus(focus));
        }
    }

    fn set_keyboard_focus(&mut self, focus: GrabFocus) {
        if self.keyboard_focus != focus {
            self.keyboard_focus = focus;
            self.record_grab_transition(GrabTransition::KeyboardFocus(focus));
        }
    }

    fn handle_strip_enter(
        &mut self,
        strip_key: StripKey,
        surface_x: f64,
        surface_y: f64,
        width: u32,
        height: u32,
    ) {
        if self.post_release_barrier.is_active() {
            return;
        }
        let position = edge_position_ratio(strip_key.edge, surface_x, surface_y, width, height);
        let hit = EdgeHit {
            edge: strip_key.edge,
            position,
            output_id: strip_key.output_id,
        };
        self.pending_hits.push(hit);
    }

    fn handle_post_release_sync(&mut self, seq: u64) {
        self.post_release_barrier.on_sync_done(seq);
    }

    fn resolve_release_hint_coords(
        &self,
        configured_size: Option<(u32, u32)>,
        target_output_id: Option<u32>,
        hint: Option<ReleaseCursorHint>,
        last_hit: Option<EdgeHit>,
    ) -> (f64, f64) {
        if let Some((w, h)) = configured_size
            && w > 2
            && h > 2
        {
            return match hint {
                Some(ReleaseCursorHint::Center) => center_cursor_hint(w, h),
                Some(ReleaseCursorHint::Edge { edge, position }) => {
                    inward_cursor_hint(edge, position, w, h, self.config.unlock_nudge_px)
                }
                None => match last_hit {
                    Some(hit) => inward_cursor_hint(
                        hit.edge,
                        hit.position,
                        w,
                        h,
                        self.config.unlock_nudge_px,
                    ),
                    None => center_cursor_hint(w, h),
                },
            };
        }

        // Grab surface size is unknown (or degenerate): fall back to the center
        // of the target output (or first valid output) so placement is guaranteed
        // off every 1px outer strip rather than leaving the cursor on a strip.
        let fallback_dims = target_output_id
            .and_then(|id| self.outputs.iter().find(|o| o.id == id))
            .filter(|o| o.geometry.width > 2 && o.geometry.height > 2)
            .or_else(|| {
                self.outputs
                    .iter()
                    .find(|o| o.geometry.width > 2 && o.geometry.height > 2)
            })
            .map(|o| (o.geometry.width as u32, o.geometry.height as u32));

        let (fw, fh) = fallback_dims.unwrap_or((640, 480));
        center_cursor_hint(fw, fh)
    }

    fn sync_strips(&mut self, qh: &QueueHandle<Self>) -> Result<(), WaylandError> {
        self.strips_dirty = false;

        let Some(compositor) = self.compositor.clone() else {
            return Ok(());
        };
        let Some(layer_shell) = self.layer_shell.clone() else {
            return Ok(());
        };

        // Determine desired outer-edge strips across all ready outputs.
        let geometries: Vec<OutputGeometry> = self.outputs.iter().map(|o| o.geometry).collect();
        let mut desired: Vec<StripKey> = Vec::new();
        for (idx, output) in self.outputs.iter().enumerate() {
            if !output.is_ready() {
                continue;
            }
            for &edge in &self.monitored_edges {
                if is_outer_edge(&geometries, idx, edge) {
                    desired.push(StripKey {
                        output_id: output.id,
                        edge,
                    });
                }
            }
        }

        // Remove strips no longer desired or closed by the compositor.
        let mut i = 0;
        while i < self.strips.len() {
            let keep = !self.strips[i].closed && desired.contains(&self.strips[i].key);
            if keep {
                i += 1;
            } else {
                let removed = self.strips.swap_remove(i);
                removed.destroy();
            }
        }

        // Create missing strips.
        for key in desired {
            if self.strips.iter().any(|s| s.key == key) {
                continue;
            }
            let Some(output) = self.outputs.iter().find(|o| o.id == key.output_id) else {
                continue;
            };

            let surface = compositor.create_surface(qh, ());
            if self.strips_suppressed {
                let empty = compositor.create_region(qh, ());
                surface.set_input_region(Some(&empty));
                empty.destroy();
            }

            let layer_surface = layer_shell.get_layer_surface(
                &surface,
                Some(&output.wl_output),
                zwlr_layer_shell_v1::Layer::Overlay,
                "omniput-edge".to_owned(),
                qh,
                LayerSurfaceKind::Strip(key),
            );
            layer_surface
                .set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
            layer_surface.set_exclusive_zone(-1);

            let (anchor, w, h) = strip_anchor_and_size(key.edge);
            layer_surface.set_anchor(anchor);
            layer_surface.set_size(w, h);
            surface.commit();

            self.strips.push(EdgeStrip {
                key,
                surface,
                layer_surface,
                backing: SurfaceBacking::default(),
                width: w,
                height: h,
                configured: false,
                closed: false,
            });
        }

        Ok(())
    }

    fn set_strips_suppressed(&mut self, suppressed: bool, qh: &QueueHandle<Self>) {
        self.strips_suppressed = suppressed;
        let Some(compositor) = self.compositor.as_ref() else {
            return;
        };

        if suppressed {
            let empty = compositor.create_region(qh, ());
            for strip in &self.strips {
                strip.surface.set_input_region(Some(&empty));
                strip.surface.commit();
            }
            empty.destroy();
        } else {
            for strip in &self.strips {
                strip.surface.set_input_region(None);
                strip.surface.commit();
            }
        }
    }

    fn ensure_strip_unit_buffer(
        &mut self,
        qh: &QueueHandle<Self>,
    ) -> Result<wl_buffer::WlBuffer, WaylandError> {
        if let Some(buf) = &self.strip_unit_buffer {
            return Ok(buf.clone());
        }
        let shm = self
            .shm
            .as_ref()
            .ok_or(WaylandError::MissingGlobal("wl_shm"))?;
        let buf =
            create_solid_shm_buffer(shm, qh, 1, 1, self.config.strip_appearance.bgra_bytes())?;
        self.strip_unit_buffer = Some(buf.clone());
        Ok(buf)
    }

    fn ensure_grab_unit_buffer(
        &mut self,
        qh: &QueueHandle<Self>,
    ) -> Result<wl_buffer::WlBuffer, WaylandError> {
        if let Some(buf) = &self.grab_unit_buffer {
            return Ok(buf.clone());
        }
        let shm = self
            .shm
            .as_ref()
            .ok_or(WaylandError::MissingGlobal("wl_shm"))?;
        let buf = create_solid_shm_buffer(shm, qh, 1, 1, [0, 0, 0, 0])?;
        self.grab_unit_buffer = Some(buf.clone());
        Ok(buf)
    }

    fn attach_surface_buffer(
        &mut self,
        surface: &wl_surface::WlSurface,
        backing: &mut SurfaceBacking,
        unit_buffer: &wl_buffer::WlBuffer,
        bgra: [u8; 4],
        size: (u32, u32),
        qh: &QueueHandle<Self>,
    ) -> Result<(), WaylandError> {
        let w = i32::try_from(size.0.max(1)).unwrap_or(1);
        let h = i32::try_from(size.1.max(1)).unwrap_or(1);

        if let Some(viewporter) = &self.viewporter {
            let vp = backing
                .viewport
                .get_or_insert_with(|| viewporter.get_viewport(surface, qh, ()));
            vp.set_destination(w, h);
            surface.attach(Some(unit_buffer), 0, 0);
            surface.damage_buffer(0, 0, 1, 1);
        } else {
            if let Some(old) = backing.fallback_buffer.take() {
                old.destroy();
            }
            let shm = self
                .shm
                .as_ref()
                .ok_or(WaylandError::MissingGlobal("wl_shm"))?;
            let buf = create_solid_shm_buffer(shm, qh, w, h, bgra)?;
            surface.attach(Some(&buf), 0, 0);
            surface.damage_buffer(0, 0, w, h);
            backing.fallback_buffer = Some(buf);
        }
        surface.commit();
        Ok(())
    }
}

fn strip_anchor_and_size(edge: Edge) -> (zwlr_layer_surface_v1::Anchor, u32, u32) {
    use zwlr_layer_surface_v1::Anchor;
    match edge {
        Edge::Left => (Anchor::Left | Anchor::Top | Anchor::Bottom, 1, 0),
        Edge::Right => (Anchor::Right | Anchor::Top | Anchor::Bottom, 1, 0),
        Edge::Top => (Anchor::Top | Anchor::Left | Anchor::Right, 0, 1),
        Edge::Bottom => (Anchor::Bottom | Anchor::Left | Anchor::Right, 0, 1),
    }
}

/// Synchronous Wayland capture backend implementing both [`EdgeMonitor`] and
/// [`CaptureBackend`].
///
/// Must be owned and used on a single dedicated OS thread (`!Send`/`!Sync` via
/// Wayland [`EventQueue`]).
pub struct WaylandCaptureBackend {
    conn: Connection,
    queue: EventQueue<CaptureState>,
    qh: QueueHandle<CaptureState>,
    state: CaptureState,
}

impl WaylandCaptureBackend {
    /// Connects to the default Wayland display (`WAYLAND_DISPLAY`), binds
    /// required compositor globals, and completes an initial roundtrip so
    /// outputs and seat capabilities are populated.
    pub fn connect(config: WaylandCaptureConfig) -> Result<Self, WaylandError> {
        let conn = Connection::connect_to_env()?;
        let mut queue: EventQueue<CaptureState> = conn.new_event_queue();
        let qh = queue.handle();
        let mut state = CaptureState::new(config);

        let display = conn.display();
        let _registry = display.get_registry(&qh, ());

        // Two roundtrips: first discovers globals & wl_seat/wl_output, second
        // receives seat capabilities and output/xdg_output geometry events.
        queue.roundtrip(&mut state)?;
        queue.roundtrip(&mut state)?;

        Self::require_globals(&state)?;

        Ok(Self {
            conn,
            queue,
            qh,
            state,
        })
    }

    fn require_globals(state: &CaptureState) -> Result<(), WaylandError> {
        if state.compositor.is_none() {
            return Err(WaylandError::MissingGlobal("wl_compositor"));
        }
        if state.shm.is_none() {
            return Err(WaylandError::MissingGlobal("wl_shm"));
        }
        if state.layer_shell.is_none() {
            return Err(WaylandError::MissingGlobal("zwlr_layer_shell_v1"));
        }
        if state.seat.is_none() {
            return Err(WaylandError::MissingGlobal("wl_seat"));
        }
        if state.relative_pointer_manager.is_none() {
            return Err(WaylandError::MissingGlobal(
                "zwp_relative_pointer_manager_v1",
            ));
        }
        if state.pointer_constraints.is_none() {
            return Err(WaylandError::MissingGlobal("zwp_pointer_constraints_v1"));
        }
        if state.shortcuts_inhibit_manager.is_none() {
            return Err(WaylandError::MissingGlobal(
                "zwp_keyboard_shortcuts_inhibit_manager_v1",
            ));
        }
        Ok(())
    }

    /// Returns a snapshot of currently connected outputs and their logical geometry.
    #[must_use]
    pub fn outputs(&self) -> Vec<OutputInfo> {
        self.state
            .outputs
            .iter()
            .map(|o| OutputInfo {
                id: o.id,
                name: o.name.clone(),
                x: o.geometry.x,
                y: o.geometry.y,
                width: o.geometry.width,
                height: o.geometry.height,
            })
            .collect()
    }

    fn release_grab_internal(&mut self) {
        let Some(grab) = self.state.grab.take() else {
            return;
        };
        let mut report = grab.report;
        report.duration = grab.started_at.elapsed();
        // The grab surface is destroyed below, and a compositor need not send
        // a leave for a destroyed surface: forget focus on it now so the next
        // report does not start from a stale grab-surface focus.
        if self.state.pointer_focus == GrabFocus::GrabSurface {
            self.state.pointer_focus = GrabFocus::Elsewhere;
        }
        if self.state.keyboard_focus == GrabFocus::GrabSurface {
            self.state.keyboard_focus = GrabFocus::Elsewhere;
        }

        let mut hint = self.state.release_hint.take();
        let last_hit = self.state.last_hit.take();
        if hint.is_none() && grab.closed {
            hint = Some(ReleaseCursorHint::Center);
        }

        let (hx, hy) = self.state.resolve_release_hint_coords(
            grab.configured_size,
            grab.target_output_id,
            hint,
            last_hit,
        );

        // Requests on one Wayland connection are processed in FIFO order:
        // hint -> commit -> destroy lock -> destroy grab surface -> restore strips -> sync.
        if let Some(locked) = grab.locked_pointer.as_ref() {
            locked.set_cursor_position_hint(hx, hy);
            grab.surface.commit();
        }

        if let Some(locked) = grab.locked_pointer {
            locked.destroy();
        }
        if let Some(rel) = grab.relative_pointer {
            rel.destroy();
        }
        if let Some(inhibitor) = grab.inhibitor {
            inhibitor.destroy();
        }
        grab.backing.destroy();
        grab.surface.attach(None, 0, 0);
        grab.surface.commit();
        grab.layer_surface.destroy();
        grab.surface.destroy();

        self.state.set_strips_suppressed(false, &self.qh);

        self.state.release_sync_seq = self.state.release_sync_seq.wrapping_add(1);
        let seq = self.state.release_sync_seq;
        let _sync_cb = self
            .conn
            .display()
            .sync(&self.qh, SyncKind::PostRelease(seq));
        self.state.post_release_barrier.arm(seq);

        self.state.motion_acc.reset();
        self.state.scroll_acc.reset();
        self.state.pending_events.clear();
        self.state.pending_hits.clear();
        let _ = self.queue.flush();

        if let Some(sink) = &self.state.grab_report_sink {
            sink(report);
        }
    }
}

impl Drop for WaylandCaptureBackend {
    fn drop(&mut self) {
        self.release_grab_internal();
        for strip in self.state.strips.drain(..) {
            strip.destroy();
        }
        if let Some(buf) = self.state.strip_unit_buffer.take() {
            buf.destroy();
        }
        if let Some(buf) = self.state.grab_unit_buffer.take() {
            buf.destroy();
        }
        for output in &self.state.outputs {
            output.destroy_proxies();
        }
        let _ = self.queue.flush();
    }
}

impl EdgeMonitor for WaylandCaptureBackend {
    type Error = WaylandError;

    fn set_monitored_edges(&mut self, edges: &[Edge]) -> Result<(), Self::Error> {
        self.state.monitored_edges.clear();
        for &edge in edges {
            if !self.state.monitored_edges.contains(&edge) {
                self.state.monitored_edges.push(edge);
            }
        }
        self.state.sync_strips(&self.qh)?;
        self.queue.flush()?;
        Ok(())
    }

    fn clear_held_state(&mut self) {
        self.state.motion_acc.reset();
        self.state.scroll_acc.reset();
        self.state.pending_events.clear();
        self.state.pending_hits.clear();
        self.state.last_hit = None;
    }

    fn set_controlled_mode(&mut self, state: ControlledState) -> Result<(), Self::Error> {
        match state {
            ControlledState::Controlled { entry_edge: _ } => {
                self.state.controlled = true;
                self.state.last_hit = None;
                self.state.sync_strips(&self.qh)?;
                if self.state.strips.iter().any(|s| !s.configured) {
                    self.queue.roundtrip(&mut self.state)?;
                } else {
                    self.queue.flush()?;
                }
                self.state.pending_hits.clear();
            }
            ControlledState::Local => {
                self.state.controlled = false;
                self.state.last_hit = None;
                self.state.pending_hits.clear();
            }
        }
        Ok(())
    }

    fn dispatch_edges(
        &mut self,
        timeout: Option<Duration>,
        on_hit: &mut dyn FnMut(EdgeHit) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, Self::Error> {
        if self.state.strips_dirty {
            self.state.sync_strips(&self.qh)?;
            self.queue.flush()?;
        }

        let got_hits = dispatch_until(&mut self.queue, &mut self.state, timeout, |s| {
            !s.pending_hits.is_empty() || s.strips_dirty
        })?;

        if self.state.strips_dirty {
            self.state.sync_strips(&self.qh)?;
            self.queue.flush()?;
        }

        if !got_hits && self.state.pending_hits.is_empty() {
            return Ok(ControlFlow::Continue(()));
        }

        for hit in self.state.pending_hits.drain(..) {
            if on_hit(hit).is_break() {
                self.state.last_hit = Some(hit);
                return Ok(ControlFlow::Break(()));
            }
        }
        self.state.last_hit = None;
        Ok(ControlFlow::Continue(()))
    }
}

impl CaptureBackend for WaylandCaptureBackend {
    type Error = WaylandError;
    type Session<'a>
        = WaylandCaptureSession<'a>
    where
        Self: 'a;

    fn grab(&mut self) -> Result<GrabGuard<Self::Session<'_>>, Self::Error> {
        Self::require_globals(&self.state)?;

        let pointer = self
            .state
            .pointer
            .clone()
            .ok_or(WaylandError::MissingCapability("wl_pointer"))?;
        let _keyboard = self
            .state
            .keyboard
            .as_ref()
            .ok_or(WaylandError::MissingCapability("wl_keyboard"))?;
        let compositor = self
            .state
            .compositor
            .clone()
            .ok_or(WaylandError::MissingGlobal("wl_compositor"))?;
        let layer_shell = self
            .state
            .layer_shell
            .clone()
            .ok_or(WaylandError::MissingGlobal("zwlr_layer_shell_v1"))?;
        let seat = self
            .state
            .seat
            .clone()
            .ok_or(WaylandError::MissingGlobal("wl_seat"))?;
        let shortcuts_inhibit =
            self.state
                .shortcuts_inhibit_manager
                .clone()
                .ok_or(WaylandError::MissingGlobal(
                    "zwp_keyboard_shortcuts_inhibit_manager_v1",
                ))?;
        let pointer_constraints = self
            .state
            .pointer_constraints
            .clone()
            .ok_or(WaylandError::MissingGlobal("zwp_pointer_constraints_v1"))?;
        let relative_pointer_mgr =
            self.state
                .relative_pointer_manager
                .clone()
                .ok_or(WaylandError::MissingGlobal(
                    "zwp_relative_pointer_manager_v1",
                ))?;

        let target_output_id = self.state.last_hit.map(|hit| hit.output_id);
        let target_output = target_output_id.and_then(|id| {
            self.state
                .outputs
                .iter()
                .find(|o| o.id == id)
                .map(|o| o.wl_output.clone())
        });

        self.state.post_release_barrier.clear();
        self.state.set_strips_suppressed(true, &self.qh);
        self.state.release_hint = None;

        let surface = compositor.create_surface(&self.qh, ());
        let layer_surface = layer_shell.get_layer_surface(
            &surface,
            target_output.as_ref(),
            zwlr_layer_shell_v1::Layer::Overlay,
            "omniput-grab".to_owned(),
            &self.qh,
            LayerSurfaceKind::Grab,
        );
        use zwlr_layer_surface_v1::{Anchor, KeyboardInteractivity};
        layer_surface.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
        layer_surface.set_size(0, 0);
        layer_surface.set_exclusive_zone(-1);
        layer_surface.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        surface.commit();

        self.state.motion_acc.reset();
        self.state.scroll_acc.reset();
        self.state.pending_events.clear();
        self.state.pending_hits.clear();

        self.state.grab = Some(ActiveGrab {
            surface,
            layer_surface,
            backing: SurfaceBacking::default(),
            inhibitor: None,
            locked_pointer: None,
            relative_pointer: None,
            target_output_id,
            configured_size: None,
            closed: false,
            last_pointer_enter_serial: None,
            started_at: Instant::now(),
            report: GrabReport::default(),
        });
        // Start the report from where focus sits when the grab begins.
        let (pointer_focus, keyboard_focus) = (self.state.pointer_focus, self.state.keyboard_focus);
        self.state
            .record_grab_transition(GrabTransition::PointerFocus(pointer_focus));
        self.state
            .record_grab_transition(GrabTransition::KeyboardFocus(keyboard_focus));

        // Wrap in a GrabGuard immediately so any early error or panic during
        // setup unconditionally releases the partial Wayland grab state.
        let mut guard = GrabGuard::new(WaylandCaptureSession {
            backend: self,
            released: false,
        });

        let configured = {
            let backend = &mut *guard.session_mut().backend;
            dispatch_until(
                &mut backend.queue,
                &mut backend.state,
                Some(GRAB_CONFIGURE_TIMEOUT),
                |s| {
                    s.grab
                        .as_ref()
                        .is_some_and(|g| g.configured_size.is_some() || g.closed)
                },
            )?
        };

        if !configured {
            return Err(WaylandError::GrabSurfaceClosed);
        }
        if guard
            .session_mut()
            .backend
            .state
            .grab
            .as_ref()
            .is_some_and(|g| g.closed)
        {
            return Err(WaylandError::GrabSurfaceClosed);
        }

        let (w, h) = guard
            .session_mut()
            .backend
            .state
            .grab
            .as_ref()
            .and_then(|g| g.configured_size)
            .unwrap_or((1, 1));

        let backend = &mut guard.session_mut().backend;
        let qh = backend.qh.clone();
        let unit_buf = backend.state.ensure_grab_unit_buffer(&qh)?;

        // Map the fullscreen transparent grab surface before attaching pointer lock
        // and shortcut inhibitor.
        {
            let mut grab_opt = backend.state.grab.take();
            if let Some(grab) = &mut grab_opt {
                let res = backend.state.attach_surface_buffer(
                    &grab.surface,
                    &mut grab.backing,
                    &unit_buf,
                    [0, 0, 0, 0],
                    (w, h),
                    &qh,
                );
                backend.state.grab = grab_opt;
                res?;
            }
        }

        if let Some(grab) = &mut backend.state.grab {
            let inhibitor = shortcuts_inhibit.inhibit_shortcuts(&grab.surface, &seat, &qh, ());
            let locked = pointer_constraints.lock_pointer(
                &grab.surface,
                &pointer,
                None,
                zwp_pointer_constraints_v1::Lifetime::Persistent,
                &qh,
                (),
            );
            let rel = relative_pointer_mgr.get_relative_pointer(&pointer, &qh, ());
            grab.inhibitor = Some(inhibitor);
            grab.locked_pointer = Some(locked);
            grab.relative_pointer = Some(rel);
            grab.surface.commit();
        }
        backend.queue.flush()?;

        Ok(guard)
    }

    fn clear_pending_edge_hit(&mut self) {
        self.state.last_hit = None;
    }

    fn set_grab_report_sink(&mut self, sink: Option<GrabReportSink>) {
        self.state.grab_report_sink = sink;
    }
}

/// Active exclusive Wayland grab session owned by [`GrabGuard`].
pub struct WaylandCaptureSession<'a> {
    backend: &'a mut WaylandCaptureBackend,
    released: bool,
}

impl GrabRelease for WaylandCaptureSession<'_> {
    fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        self.backend.release_grab_internal();
    }
}

impl CaptureSession for WaylandCaptureSession<'_> {
    type Error = WaylandError;

    fn dispatch_raw(
        &mut self,
        timeout: Option<Duration>,
        on_raw: &mut dyn FnMut(Event) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, Self::Error> {
        if self.backend.state.grab.as_ref().is_some_and(|g| g.closed) {
            return Err(WaylandError::GrabSurfaceClosed);
        }

        let _ = dispatch_until(
            &mut self.backend.queue,
            &mut self.backend.state,
            timeout,
            |s| !s.pending_events.is_empty() || s.grab.as_ref().is_some_and(|g| g.closed),
        )?;

        if self.backend.state.grab.as_ref().is_some_and(|g| g.closed) {
            return Err(WaylandError::GrabSurfaceClosed);
        }

        for ev in self.backend.state.pending_events.drain(..) {
            if on_raw(ev).is_break() {
                return Ok(ControlFlow::Break(()));
            }
        }

        Ok(ControlFlow::Continue(()))
    }

    fn set_release_cursor_hint(&mut self, hint: ReleaseCursorHint) {
        self.backend.state.release_hint = Some(hint);
    }
}

// ============================================================================
// Wayland protocol Dispatch implementations for CaptureState
// ============================================================================

impl Dispatch<wl_registry::WlRegistry, ()> for CaptureState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_compositor" if state.compositor.is_none() => {
                    state.compositor = Some(registry.bind(name, version.min(6), qh, ()));
                }
                "wl_shm" if state.shm.is_none() => {
                    state.shm = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "wp_viewporter" if state.viewporter.is_none() => {
                    state.viewporter = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, version.clamp(5, 9), qh, ()));
                }
                "zwlr_layer_shell_v1" if state.layer_shell.is_none() => {
                    state.layer_shell = Some(registry.bind(name, version.min(4), qh, ()));
                }
                "zwp_relative_pointer_manager_v1" if state.relative_pointer_manager.is_none() => {
                    state.relative_pointer_manager =
                        Some(registry.bind(name, version.min(1), qh, ()));
                }
                "zwp_pointer_constraints_v1" if state.pointer_constraints.is_none() => {
                    state.pointer_constraints = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "zwp_keyboard_shortcuts_inhibit_manager_v1"
                    if state.shortcuts_inhibit_manager.is_none() =>
                {
                    state.shortcuts_inhibit_manager =
                        Some(registry.bind(name, version.min(1), qh, ()));
                }
                "zxdg_output_manager_v1" if state.xdg_output_manager.is_none() => {
                    let mgr: zxdg_output_manager_v1::ZxdgOutputManagerV1 =
                        registry.bind(name, version.min(3), qh, ());
                    for output in &mut state.outputs {
                        if output.xdg_output.is_none() {
                            output.attach_xdg_output(mgr.get_xdg_output(
                                &output.wl_output,
                                qh,
                                output.id,
                            ));
                        }
                    }
                    state.xdg_output_manager = Some(mgr);
                }
                "wl_output" => {
                    let wl_out: wl_output::WlOutput = registry.bind(name, version.min(4), qh, name);
                    let xdg_out = state
                        .xdg_output_manager
                        .as_ref()
                        .map(|mgr| mgr.get_xdg_output(&wl_out, qh, name));
                    state.outputs.push(OutputEntry::new(name, wl_out, xdg_out));
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(pos) = state.outputs.iter().position(|o| o.id == name) {
                    let removed = state.outputs.swap_remove(pos);
                    removed.destroy_proxies();
                    let mut i = 0;
                    while i < state.strips.len() {
                        if state.strips[i].key.output_id == name {
                            let s = state.strips.swap_remove(i);
                            s.destroy();
                        } else {
                            i += 1;
                        }
                    }
                    state.strips_dirty = true;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for CaptureState {
    fn event(
        state: &mut Self,
        _proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        output_id: &u32,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let Some(entry) = state.outputs.iter_mut().find(|o| o.id == *output_id)
            && entry.apply_wl_event(event)
        {
            state.strips_dirty = true;
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for CaptureState {
    fn event(
        state: &mut Self,
        _proxy: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        output_id: &u32,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let Some(entry) = state.outputs.iter_mut().find(|o| o.id == *output_id)
            && entry.apply_xdg_event(event)
        {
            state.strips_dirty = true;
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for CaptureState {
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
            } else if let Some(kbd) = state.keyboard.take() {
                kbd.release();
            }
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, LayerSurfaceKind> for CaptureState {
    fn event(
        state: &mut Self,
        layer_surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        kind: &LayerSurfaceKind,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match (*kind, event) {
            (
                LayerSurfaceKind::Grab,
                zwlr_layer_surface_v1::Event::Configure {
                    serial,
                    width,
                    height,
                },
            ) => {
                layer_surface.ack_configure(serial);
                if let Some(grab) = &mut state.grab {
                    let first = grab.configured_size.is_none();
                    grab.configured_size = Some((width.max(1), height.max(1)));
                    if !first {
                        // Re-configure while already mapped: resize viewport/buffer.
                        if let Some(vp) = &grab.backing.viewport {
                            vp.set_destination(
                                i32::try_from(width.max(1)).unwrap_or(1),
                                i32::try_from(height.max(1)).unwrap_or(1),
                            );
                            grab.surface.commit();
                        }
                    }
                }
            }
            (LayerSurfaceKind::Grab, zwlr_layer_surface_v1::Event::Closed) => {
                if let Some(grab) = &mut state.grab {
                    grab.closed = true;
                }
            }
            (
                LayerSurfaceKind::Strip(key),
                zwlr_layer_surface_v1::Event::Configure {
                    serial,
                    width,
                    height,
                },
            ) => {
                layer_surface.ack_configure(serial);
                let unit_buf = match state.ensure_strip_unit_buffer(qh) {
                    Ok(b) => b,
                    Err(_) => return,
                };
                let bgra = state.config.strip_appearance.bgra_bytes();
                let mut strip_opt = state
                    .strips
                    .iter()
                    .position(|s| s.key == key)
                    .map(|idx| state.strips.swap_remove(idx));

                if let Some(strip) = &mut strip_opt {
                    strip.width = width.max(1);
                    strip.height = height.max(1);
                    strip.configured = true;
                    let _ = state.attach_surface_buffer(
                        &strip.surface,
                        &mut strip.backing,
                        &unit_buf,
                        bgra,
                        (strip.width, strip.height),
                        qh,
                    );
                }
                if let Some(strip) = strip_opt {
                    state.strips.push(strip);
                }
            }
            (LayerSurfaceKind::Strip(key), zwlr_layer_surface_v1::Event::Closed) => {
                if let Some(strip) = state.strips.iter_mut().find(|s| s.key == key) {
                    strip.closed = true;
                    state.strips_dirty = true;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for CaptureState {
    fn event(
        state: &mut Self,
        pointer: &wl_pointer::WlPointer,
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
                let focus = state.classify_surface(&surface);
                state.set_pointer_focus(focus);
                if let Some(grab) = &mut state.grab {
                    if surface.id() == grab.surface.id() {
                        grab.last_pointer_enter_serial = Some(serial);
                        pointer.set_cursor(serial, None, 0, 0);
                    }
                    return;
                }

                let Some((strip_key, strip_w, strip_h)) = state
                    .strips
                    .iter()
                    .find(|s| s.surface.id() == surface.id())
                    .map(|s| (s.key, s.width, s.height))
                else {
                    return;
                };
                state.handle_strip_enter(strip_key, surface_x, surface_y, strip_w, strip_h);
            }
            wl_pointer::Event::Leave { .. } => {
                state.set_pointer_focus(GrabFocus::Elsewhere);
            }
            wl_pointer::Event::Button {
                button,
                state: btn_state,
                ..
            } => {
                let off_grab_focus = state.pointer_focus != GrabFocus::GrabSurface;
                let Some(grab) = &mut state.grab else {
                    return;
                };
                grab.report.buttons = grab.report.buttons.saturating_add(1);
                if off_grab_focus {
                    grab.report.buttons_off_grab_focus =
                        grab.report.buttons_off_grab_focus.saturating_add(1);
                }
                let key_state = match btn_state {
                    WEnum::Value(wl_pointer::ButtonState::Pressed) => KeyState::Press,
                    WEnum::Value(wl_pointer::ButtonState::Released) => KeyState::Release,
                    _ => return,
                };
                if let Ok(raw) = u16::try_from(button) {
                    state.pending_events.push(Event::Button {
                        code: ButtonCode::from_raw(raw),
                        state: key_state,
                    });
                }
            }
            wl_pointer::Event::Axis { axis, value, .. } => {
                if state.grab.is_none() {
                    return;
                }
                if let Some(vertical) = axis_is_vertical(axis) {
                    state.scroll_acc.record_axis(vertical, value);
                }
            }
            wl_pointer::Event::AxisDiscrete { axis, discrete } => {
                if state.grab.is_none() {
                    return;
                }
                if let Some(vertical) = axis_is_vertical(axis) {
                    state.scroll_acc.record_discrete(vertical, discrete);
                }
            }
            wl_pointer::Event::AxisValue120 { axis, value120 } => {
                if state.grab.is_none() {
                    return;
                }
                if let Some(vertical) = axis_is_vertical(axis) {
                    state.scroll_acc.record_value120(vertical, value120);
                }
            }
            wl_pointer::Event::Frame => {
                if state.grab.is_none() {
                    return;
                }
                if let Some(ev) = state.scroll_acc.finish_frame() {
                    state.pending_events.push(ev);
                }
            }
            _ => {}
        }
    }
}

const fn axis_is_vertical(axis: WEnum<wl_pointer::Axis>) -> Option<bool> {
    match axis {
        WEnum::Value(wl_pointer::Axis::VerticalScroll) => Some(true),
        WEnum::Value(wl_pointer::Axis::HorizontalScroll) => Some(false),
        _ => None,
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for CaptureState {
    fn event(
        state: &mut Self,
        _proxy: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match &event {
            wl_keyboard::Event::Enter { surface, .. } => {
                let focus = state.classify_surface(surface);
                state.set_keyboard_focus(focus);
                return;
            }
            wl_keyboard::Event::Leave { .. } => {
                state.set_keyboard_focus(GrabFocus::Elsewhere);
                return;
            }
            _ => {}
        }
        if state.grab.is_none() {
            return;
        }
        if let wl_keyboard::Event::Key {
            key,
            state: key_state,
            ..
        } = event
        {
            let parsed_state = match key_state {
                WEnum::Value(wl_keyboard::KeyState::Pressed) => KeyState::Press,
                WEnum::Value(wl_keyboard::KeyState::Released) => KeyState::Release,
                // Ignore synthetic repeat / unknown states; target OS handles repeat.
                _ => return,
            };
            if let Ok(raw) = u16::try_from(key) {
                state.pending_events.push(Event::Key {
                    code: KeyCode::from_raw(raw),
                    state: parsed_state,
                });
            }
        }
    }
}

impl Dispatch<zwp_relative_pointer_v1::ZwpRelativePointerV1, ()> for CaptureState {
    fn event(
        state: &mut Self,
        _proxy: &zwp_relative_pointer_v1::ZwpRelativePointerV1,
        event: zwp_relative_pointer_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let Some(grab) = &mut state.grab else {
            return;
        };
        grab.report.relative_motions = grab.report.relative_motions.saturating_add(1);
        if let zwp_relative_pointer_v1::Event::RelativeMotion {
            dx_unaccel,
            dy_unaccel,
            ..
        } = event
            && let Some((dx, dy)) = state.motion_acc.push(dx_unaccel, dy_unaccel)
        {
            state.pending_events.push(Event::PointerMotion { dx, dy });
        }
    }
}

impl Dispatch<zwp_locked_pointer_v1::ZwpLockedPointerV1, ()> for CaptureState {
    fn event(
        state: &mut Self,
        _proxy: &zwp_locked_pointer_v1::ZwpLockedPointerV1,
        event: zwp_locked_pointer_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let active = match event {
            zwp_locked_pointer_v1::Event::Locked => true,
            zwp_locked_pointer_v1::Event::Unlocked => false,
            _ => return,
        };
        state.record_grab_transition(GrabTransition::PointerLock { active });
    }
}

impl Dispatch<wl_callback::WlCallback, SyncKind> for CaptureState {
    fn event(
        state: &mut Self,
        _proxy: &wl_callback::WlCallback,
        event: wl_callback::Event,
        kind: &SyncKind,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let (SyncKind::PostRelease(seq), wl_callback::Event::Done { .. }) = (*kind, event) {
            state.handle_post_release_sync(seq);
        }
    }
}

delegate_noop!(CaptureState: ignore wl_compositor::WlCompositor);
delegate_noop!(CaptureState: ignore wl_surface::WlSurface);
delegate_noop!(CaptureState: ignore wl_region::WlRegion);
delegate_noop!(CaptureState: ignore wl_shm::WlShm);
delegate_noop!(CaptureState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(CaptureState: ignore wl_buffer::WlBuffer);
delegate_noop!(CaptureState: ignore wp_viewporter::WpViewporter);
delegate_noop!(CaptureState: ignore wp_viewport::WpViewport);
delegate_noop!(CaptureState: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(CaptureState: ignore zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1);
delegate_noop!(CaptureState: ignore zwp_pointer_constraints_v1::ZwpPointerConstraintsV1);
delegate_noop!(CaptureState: ignore zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1);
delegate_noop!(CaptureState: ignore zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1);
delegate_noop!(CaptureState: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    use super::*;

    fn test_strip() -> StripKey {
        StripKey {
            output_id: 7,
            edge: Edge::Right,
        }
    }

    #[test]
    fn enters_before_sync_are_ignored_and_fast_reentry_triggers_immediately_after_sync() {
        let mut state = CaptureState::new(WaylandCaptureConfig::default());
        let strip = test_strip();

        state.release_sync_seq = 1;
        state.post_release_barrier.arm(1);

        // Pre-barrier enter on the same strip (or any strip) must be ignored.
        state.handle_strip_enter(strip, 0.0, 540.0, 1, 1080);
        state.handle_strip_enter(
            StripKey {
                output_id: 7,
                edge: Edge::Top,
            },
            960.0,
            0.0,
            1920,
            1,
        );
        assert!(state.pending_hits.is_empty());

        // Stale sync callback does not lift the barrier.
        state.handle_post_release_sync(0);
        state.handle_strip_enter(strip, 0.0, 540.0, 1, 1080);
        assert!(state.pending_hits.is_empty());

        // Matching sync callback lifts the barrier; immediate re-entry triggers
        // right away with no sleep/cooldown and no leave required.
        state.handle_post_release_sync(1);
        state.handle_strip_enter(strip, 0.0, 540.0, 1, 1080);
        assert_eq!(state.pending_hits.len(), 1);
        assert_eq!(state.pending_hits[0].edge, Edge::Right);
        assert!((state.pending_hits[0].position - 0.5).abs() < 1e-9);
    }

    #[test]
    fn real_wayland_sync_callback_lifts_barrier_without_losing_or_duplicating_hits() {
        let (sock_client, mut sock_server) = UnixStream::pair().unwrap();
        let conn = Connection::from_socket(sock_client).unwrap();
        let mut queue: EventQueue<CaptureState> = conn.new_event_queue();
        let qh = queue.handle();
        let mut state = CaptureState::new(WaylandCaptureConfig::default());
        let strip = test_strip();

        state.release_sync_seq = 42;
        let cb = conn.display().sync(&qh, SyncKind::PostRelease(42));
        state.post_release_barrier.arm(42);
        queue.flush().unwrap();

        // Enter before sync callback arrives -> ignored.
        state.handle_strip_enter(strip, 0.0, 270.0, 1, 1080);
        assert!(state.pending_hits.is_empty());

        // Write real Wayland wl_callback::done (opcode 0, 12-byte message) from server side.
        let cb_id = cb.id().protocol_id();
        let header: u32 = 12 << 16;
        let callback_data: u32 = 0;
        let mut wire = Vec::with_capacity(12);
        wire.extend_from_slice(&cb_id.to_ne_bytes());
        wire.extend_from_slice(&header.to_ne_bytes());
        wire.extend_from_slice(&callback_data.to_ne_bytes());
        sock_server.write_all(&wire).unwrap();

        let dispatched =
            dispatch_until(&mut queue, &mut state, Some(Duration::from_secs(1)), |s| {
                !s.post_release_barrier.is_active()
            })
            .unwrap();
        assert!(dispatched);
        assert!(!state.post_release_barrier.is_active());

        // Enter immediately after sync callback -> exactly one hit, not lost or duplicated.
        state.handle_strip_enter(strip, 0.0, 270.0, 1, 1080);
        assert_eq!(state.pending_hits.len(), 1);
        assert_eq!(state.pending_hits[0].edge, Edge::Right);
        assert!((state.pending_hits[0].position - 0.25).abs() < 1e-9);
    }

    #[test]
    fn release_hint_falls_back_off_every_strip_when_grab_size_unknown() {
        let state = CaptureState::new(WaylandCaptureConfig::default());

        // Unknown configured_size and no outputs still yields a strictly off-strip center.
        let (hx, hy) = state.resolve_release_hint_coords(
            None,
            None,
            Some(ReleaseCursorHint::Edge {
                edge: Edge::Right,
                position: 0.0,
            }),
            None,
        );
        assert!(hx >= 2.0 && hy >= 2.0);

        // Known configured_size with Edge hint at corner 0.0 stays off Top and Right strips.
        let (ex, ey) = state.resolve_release_hint_coords(
            Some((1920, 1080)),
            Some(1),
            Some(ReleaseCursorHint::Edge {
                edge: Edge::Right,
                position: 0.0,
            }),
            None,
        );
        assert!((2.0..1919.0).contains(&ex));
        assert!((2.0..1079.0).contains(&ey));

        // Known configured_size with hint=None and last_hit=None (e.g. `omniput go` early release)
        // centers off every strip instead of skipping the hint.
        let (cx, cy) = state.resolve_release_hint_coords(Some((2560, 1440)), None, None, None);
        assert_eq!((cx, cy), (1280.0, 720.0));
    }

    #[test]
    fn last_hit_is_scoped_to_edge_initiated_grabs() {
        let mut state = CaptureState::new(WaylandCaptureConfig::default());
        let strip = test_strip();

        // A raw strip enter queues a hit without setting `last_hit` until a grab accepts it.
        state.handle_strip_enter(strip, 0.0, 540.0, 1, 1080);
        assert!(state.last_hit.is_none());
        assert_eq!(state.pending_hits.len(), 1);

        // Draining hits without breaking (`Continue`) leaves `last_hit` cleared.
        for hit in state.pending_hits.drain(..) {
            let flow: ControlFlow<()> = ControlFlow::Continue(());
            if flow.is_break() {
                state.last_hit = Some(hit);
            }
        }
        assert!(state.last_hit.is_none());

        // When a hit triggers a break, `last_hit` is recorded; `take()` on release
        // consumes it so a subsequent non-edge grab does not teleport back to that edge.
        state.handle_strip_enter(strip, 0.0, 270.0, 1, 1080);
        if let Some(hit) = state.pending_hits.drain(..).next() {
            state.last_hit = Some(hit);
        }
        assert!(state.last_hit.is_some());
        let consumed = state.last_hit.take();
        assert!(consumed.is_some());
        assert!(state.last_hit.is_none());

        // Subsequent non-edge grab (`hint=None`, `last_hit=None`) centers instead of teleporting.
        let (rx, ry) =
            state.resolve_release_hint_coords(Some((1920, 1080)), None, None, state.last_hit);
        assert_eq!((rx, ry), (960.0, 540.0));
    }
}
