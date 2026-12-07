//! `omniput-overlay`: radial, grid, and persistent pinned HUD overlay module for omniput.
//!
//! Runs as an independent process alongside `omniput-daemon`, registering as the
//! `"overlay"` module via `omniput-module-sdk` for `overlay:` configuration
//! (`enabled`, `hotkey`, `style`, `columns`, `pinned`, `sections`).
//!
//! - On Linux, renders native `zwlr_layer_surface_v1` surfaces (an optional
//!   exclusive popup surface plus an independent non-focus-stealing pinned HUD)
//!   using Slint's `MinimalSoftwareWindow` over safe `wl_shm` buffers.
//! - On Windows, listens for the global hotkey via Win32 `RegisterHotKey` and
//!   manages transparent Slint popup (`RadialOverlay` / `GridOverlay`) and
//!   non-focus-stealing pinned (`GridOverlay`) windows simultaneously.

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod config;
mod grid;
mod ipc;
mod radial;
mod state;
mod theme;
#[cfg(target_os = "linux")]
mod wayland;
#[cfg(not(target_os = "linux"))]
#[cfg_attr(target_os = "windows", allow(unsafe_code))]
mod win32;

use std::path::PathBuf;
use std::time::Instant;

use clap::Parser;
use omniput_ipc::IpcEndpoint;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::config::OverlayAction;
use crate::grid::GridLayout;
use crate::radial::{MenuMode, PopupPolarGeometry, RadialSession, SessionOutcome};

const MARKER_MAGIC: [u8; 16] = *b"OMNIPUT_BIN_V1\x00\x01";
const MARKER_KIND_OVERLAY: u8 = b'O';

const fn build_binary_marker(kind: u8, version: &[u8]) -> [u8; 64] {
    let mut buf = [0u8; 64];
    let mut i = 0;
    while i < 16 {
        buf[i] = MARKER_MAGIC[i];
        i += 1;
    }
    buf[16] = kind;
    let ver_len = if version.len() > 42 {
        42
    } else {
        version.len()
    };
    buf[17] = ver_len as u8;
    let mut j = 0;
    while j < ver_len {
        buf[18 + j] = version[j];
        j += 1;
    }
    let mut hash: u32 = 0x811c_9dc5;
    let mut k = 0;
    while k < 60 {
        hash ^= buf[k] as u32;
        hash = hash.wrapping_mul(0x0100_0193);
        k += 1;
    }
    let hash_bytes = hash.to_be_bytes();
    buf[60] = hash_bytes[0];
    buf[61] = hash_bytes[1];
    buf[62] = hash_bytes[2];
    buf[63] = hash_bytes[3];
    buf
}

#[used]
static OMNIPUT_BINARY_MARKER: [u8; 64] =
    build_binary_marker(MARKER_KIND_OVERLAY, env!("CARGO_PKG_VERSION").as_bytes());

#[derive(Debug, Parser)]
#[command(
    name = "omniput-overlay",
    version,
    about = "Radial, grid, and pinned HUD overlay module for omniput"
)]
struct OverlayCli {
    /// Override local IPC socket (Unix) or named pipe (Windows).
    #[arg(long, value_name = "PATH")]
    ipc: Option<PathBuf>,
    /// Open the popup overlay immediately at startup for testing.
    #[arg(long)]
    open_now: bool,
    /// Show the persistent non-focus-stealing pinned HUD immediately at startup for testing.
    #[arg(long)]
    pin_now: bool,
    /// Toggle a running omniput-overlay instance open or closed (optionally by overlay ID) and exit.
    #[arg(long, value_name = "ID", num_args = 0..=1, default_missing_value = "")]
    toggle: Option<String>,
}

slint::include_modules!();

/// Synchronizes a [`GridOverlay`] Slint component with a computed [`GridLayout`].
pub(crate) fn sync_grid_ui(window: &GridOverlay, layout: &GridLayout, pinned: bool) {
    window.set_panel_width(layout.width);
    window.set_panel_height(layout.height);
    window.set_pinned(pinned);

    let headers: Vec<GridHeaderData> = layout
        .headers
        .iter()
        .map(|h| GridHeaderData {
            title: SharedString::from(h.title.as_str()),
            x: h.x,
            y: h.y,
            width: h.width,
            height: h.height,
        })
        .collect();
    window.set_headers(ModelRc::new(VecModel::from(headers)));

    let separators: Vec<GridSeparatorData> = layout
        .separators
        .iter()
        .map(|s| GridSeparatorData {
            x: s.x,
            y: s.y,
            width: s.width,
        })
        .collect();
    window.set_separators(ModelRc::new(VecModel::from(separators)));

    let tiles: Vec<GridTileData> = layout
        .tiles
        .iter()
        .map(|t| GridTileData {
            index: t.index as i32,
            label: SharedString::from(t.label.as_str()),
            subtitle: SharedString::from(t.subtitle.as_str()),
            active: t.active,
            x: t.x,
            y: t.y,
            width: t.width,
            height: t.height,
        })
        .collect();
    window.set_tiles(ModelRc::new(VecModel::from(tiles)));
}

fn action_icon(icons: &OverlayActionIcons<'_>, action: &OverlayAction) -> slint::Image {
    match action {
        OverlayAction::ReturnHome => icons.get_home(),
        OverlayAction::OnlinePeers | OverlayAction::GoToPeer(_) => icons.get_peer(),
        OverlayAction::ToggleRemapPaused => icons.get_remap(),
        OverlayAction::SendKeys(_) => icons.get_keys(),
        OverlayAction::Demo(_) => icons.get_demo(),
    }
}

pub(crate) struct OverlayController {
    pub(crate) geom: PopupPolarGeometry,
    pub(crate) session: Option<RadialSession>,
    pub(crate) opened_at: Option<Instant>,
    pub(crate) ipc_override: Option<IpcEndpoint>,
}

impl OverlayController {
    pub(crate) fn new(ipc_override: Option<IpcEndpoint>) -> Self {
        Self {
            geom: PopupPolarGeometry::default(),
            session: None,
            opened_at: None,
            ipc_override,
        }
    }

    pub(crate) fn set_geometry(&mut self, geometry: PopupPolarGeometry) {
        self.geom = geometry;
    }

    pub(crate) fn on_pointer_moved(&mut self, dx: f32, dy: f32) -> bool {
        let geom = self.geom;
        if let Some(session) = self.session.as_mut() {
            session.on_pointer_move(dx, dy, &geom)
        } else {
            false
        }
    }

    pub(crate) fn indicator_arc_svg(&self) -> String {
        self.session
            .as_ref()
            .map(|s| s.indicator_arc_svg(&self.geom))
            .unwrap_or_default()
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn on_hotkey_released(&mut self) -> Option<(SessionOutcome, Option<OverlayAction>)> {
        let outcome = self.session.as_mut()?.on_trigger_release();
        let action = match outcome {
            SessionOutcome::Confirm(idx) => self
                .session
                .as_ref()
                .and_then(|s| s.items.get(idx))
                .map(|item| item.action.clone()),
            SessionOutcome::StayOpen | SessionOutcome::Cancel => None,
        };
        if matches!(outcome, SessionOutcome::Confirm(_) | SessionOutcome::Cancel) {
            self.session = None;
            self.opened_at = None;
        }
        Some((outcome, action))
    }

    pub(crate) fn sync_radial_arc(&self, window: &RadialOverlay) {
        window.set_indicator_arc_path(SharedString::from(self.indicator_arc_svg()));
    }

    pub(crate) fn sync_pie_arc(&self, window: &PieOverlay) {
        window.set_indicator_arc_path(SharedString::from(self.indicator_arc_svg()));
    }

    pub(crate) fn sync_ui(&self, window: &RadialOverlay) {
        let PopupPolarGeometry::Radial(geom) = self.geom else {
            return;
        };
        window.set_canvas_size(geom.window_size);
        window.set_center_radius(geom.center_radius);
        window.set_outer_radius(geom.outer_wedge_radius);
        window.set_indicator_arc_path(SharedString::from(self.indicator_arc_svg()));

        let Some(session) = &self.session else {
            return;
        };
        let count = session.items.len();
        let label_width = geom.item_label_width(count);
        let icons = window.global::<OverlayActionIcons>();
        let items: Vec<RadialItemData> = session
            .items
            .iter()
            .enumerate()
            .map(|(idx, item)| {
                let (cx, cy) = geom.item_center(idx, count);
                let wedge_path = geom.sector_wedge_svg(idx, count);
                RadialItemData {
                    label: SharedString::from(item.label.as_str()),
                    subtitle: SharedString::from(item.subtitle.as_str()),
                    icon: action_icon(&icons, &item.action),
                    has_icon: true,
                    cx,
                    cy,
                    label_width,
                    wedge_path: SharedString::from(wedge_path),
                    selected: session.selected == Some(idx),
                }
            })
            .collect();
        window.set_items(ModelRc::new(VecModel::from(items)));

        if let Some(idx) = session.selected
            && let Some(item) = session.items.get(idx)
        {
            window.set_has_selection(true);
            let hint = match session.mode {
                MenuMode::Hold => "Release to go",
                MenuMode::Toggle | MenuMode::Pending => "Click to go",
            };
            let hovered_sub = if item.subtitle.is_empty() {
                hint
            } else {
                item.subtitle.as_str()
            };
            window.set_hovered_label(SharedString::from(item.label.as_str()));
            window.set_hovered_subtitle(SharedString::from(hovered_sub));
            window.set_center_title(SharedString::from("OMNIPUT"));
            window.set_center_hint(SharedString::from(hint));
            return;
        }

        window.set_has_selection(false);
        window.set_hovered_label(SharedString::new());
        window.set_hovered_subtitle(SharedString::new());
        window.set_center_title(SharedString::from("OMNIPUT"));
        let hint = match session.mode {
            MenuMode::Pending => "Move or release",
            MenuMode::Hold => "Release to cancel",
            MenuMode::Toggle => "Click or Esc",
        };
        window.set_center_hint(SharedString::from(hint));
    }

    pub(crate) fn sync_pie_ui(&self, window: &PieOverlay) {
        let PopupPolarGeometry::Pie(geom) = self.geom else {
            return;
        };
        let Some(session) = &self.session else {
            return;
        };
        let count = session.items.len();
        let (cw, ch) = geom.canvas_size_for(count);
        let centers = geom.item_centers(count);

        window.set_canvas_width(cw);
        window.set_canvas_height(ch);
        window.set_center_radius(geom.center_radius);
        window.set_item_width(geom.item_width);
        window.set_item_height(geom.item_height);
        window.set_has_selection(session.selected.is_some());
        window.set_indicator_arc_path(SharedString::from(self.indicator_arc_svg()));

        let icons = window.global::<OverlayActionIcons>();
        let items: Vec<PieItemData> = session
            .items
            .iter()
            .enumerate()
            .map(|(idx, item)| {
                let (cx, cy) = centers.get(idx).copied().unwrap_or((cw * 0.5, ch * 0.5));
                PieItemData {
                    label: SharedString::from(item.label.as_str()),
                    shortcut: SharedString::from(item.subtitle.as_str()),
                    icon: action_icon(&icons, &item.action),
                    has_icon: true,
                    cx,
                    cy,
                    selected: session.selected == Some(idx),
                }
            })
            .collect();
        window.set_items(ModelRc::new(VecModel::from(items)));
    }
}

#[cfg(not(target_os = "linux"))]
mod winit_app {
    use std::cell::RefCell;
    use std::collections::{BTreeMap, HashSet, VecDeque};
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use omniput_ipc::IpcEndpoint;
    use slint::{ComponentHandle, LogicalSize, PhysicalPosition, Timer, TimerMode};

    use crate::config::{
        DEFAULT_POPUP_ID, HotkeySpec, OverlayConfig, OverlayEntryConfig, OverlayMode, OverlayStyle,
        parse_hotkey,
    };
    use crate::grid::{
        GridLayout, clamp_rect_origin, clamp_top_left_origin, compute_grid_layout,
        compute_pinned_grid_layout, compute_pinned_origin,
    };
    use crate::radial::{
        MenuMode, PopupPolarGeometry, RadialSession, SessionOutcome, clamp_window_origin,
        pie_geometry_from_config, radial_geometry_from_config,
    };
    use crate::state::{self, OverlayState, PinnedPosition};
    use crate::{
        GridOverlay, OverlayController, PieOverlay, RadialOverlay, ipc, sync_grid_ui, win32,
    };

    const FOCUS_GRACE_PERIOD: Duration = Duration::from_millis(150);
    const DRAG_THRESHOLD_PX: i32 = 4;
    const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(400);

    #[derive(Debug, Clone)]
    struct Win32PinnedDrag {
        overlay_id: String,
        start_cursor: (i32, i32),
        start_origin: (i32, i32),
        current_origin: (i32, i32),
        moved_past_threshold: bool,
    }

    struct PinnedWindowEntry {
        window: GridOverlay,
        layout: Option<GridLayout>,
        visible: bool,
        origin: (i32, i32),
        last_grip_click: Option<Instant>,
    }

    fn trigger_pinned_refresh(refresh_weak: slint::Weak<GridOverlay>) {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(gw) = refresh_weak.upgrade() {
                gw.invoke_refresh_requested();
            }
        });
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

    struct WinitOverlayState {
        radial: OverlayController,
        config: OverlayConfig,
        pin_now: bool,
        active_popup_id: Option<String>,
        active_popup_spec: Option<HotkeySpec>,
        grid_popup_layout: Option<GridLayout>,
        grid_popup_opened_at: Option<Instant>,
        overlay_state: OverlayState,
        pinned: BTreeMap<String, PinnedWindowEntry>,
        pinned_drag: Option<Win32PinnedDrag>,
    }

    impl WinitOverlayState {
        fn new(ipc_override: Option<IpcEndpoint>, pin_now: bool) -> Self {
            Self {
                radial: OverlayController::new(ipc_override),
                config: OverlayConfig::default(),
                pin_now,
                active_popup_id: None,
                active_popup_spec: None,
                grid_popup_layout: None,
                grid_popup_opened_at: None,
                overlay_state: state::load_overlay_state(),
                pinned: BTreeMap::new(),
                pinned_drag: None,
            }
        }

        fn is_popup_open(&self) -> bool {
            self.radial.session.is_some() || self.grid_popup_layout.is_some()
        }

        fn open_popup(
            &mut self,
            radial_win: &RadialOverlay,
            pie_win: &PieOverlay,
            grid_win: &GridOverlay,
            requested_id: Option<&str>,
            hk: &win32::HotkeyHandle,
        ) {
            let Some(entry) = resolve_popup_entry(&self.config, requested_id) else {
                return;
            };
            self.close_popup(radial_win, pie_win, grid_win);
            let resolved_theme = crate::theme::resolve_system();
            crate::theme::apply_to_window(radial_win, &resolved_theme);
            crate::theme::apply_to_window(pie_win, &resolved_theme);
            crate::theme::apply_to_window(grid_win, &resolved_theme);
            let cursor = win32::cursor_pos().unwrap_or((600, 400));

            let spec = hk
                .spec_for(&entry.id)
                .or_else(|| parse_hotkey(&entry.hotkey).ok());

            match entry.style {
                OverlayStyle::Radial => {
                    let geom = radial_geometry_from_config(&entry.radial);
                    self.radial.set_geometry(PopupPolarGeometry::Radial(geom));
                    let scale = radial_win.window().scale_factor().max(1.0);
                    let size_px = (geom.window_size * scale).round() as i32;
                    let half_px = (geom.half() * scale).round() as i32;

                    let (origin, center) = match win32::monitor_work_area(cursor) {
                        Some(work_area) => clamp_window_origin(cursor, half_px, size_px, work_area),
                        None => ((cursor.0 - half_px, cursor.1 - half_px), cursor),
                    };

                    let items =
                        ipc::load_menu_items_for(self.radial.ipc_override.as_ref(), &entry);
                    self.radial.session = Some(RadialSession::open(items, center));
                    self.radial.opened_at = Some(Instant::now());
                    self.active_popup_id = Some(entry.id);
                    self.active_popup_spec = spec;

                    self.radial.sync_ui(radial_win);
                    radial_win
                        .window()
                        .set_size(LogicalSize::new(geom.window_size, geom.window_size));
                    radial_win
                        .window()
                        .set_position(PhysicalPosition::new(origin.0, origin.1));
                    let _ = radial_win.show();
                    win32::configure_overlay_window(radial_win.window());
                }
                OverlayStyle::Pie => {
                    let geom = pie_geometry_from_config(&entry.pie);
                    let items =
                        ipc::load_menu_items_for(self.radial.ipc_override.as_ref(), &entry);
                    let (cw, ch) = geom.canvas_size_for(items.len());
                    self.radial.set_geometry(PopupPolarGeometry::Pie(geom));
                    let scale = pie_win.window().scale_factor().max(1.0);
                    let width_px = (cw * scale).round() as i32;
                    let height_px = (ch * scale).round() as i32;

                    let origin = match win32::monitor_work_area(cursor) {
                        Some(work_area) => {
                            clamp_rect_origin(cursor, width_px, height_px, work_area)
                        }
                        None => (cursor.0 - width_px / 2, cursor.1 - height_px / 2),
                    };
                    let center = (origin.0 + width_px / 2, origin.1 + height_px / 2);

                    self.radial.session = Some(RadialSession::open(items, center));
                    self.radial.opened_at = Some(Instant::now());
                    self.active_popup_id = Some(entry.id);
                    self.active_popup_spec = spec;

                    self.radial.sync_pie_ui(pie_win);
                    pie_win.window().set_size(LogicalSize::new(cw, ch));
                    pie_win
                        .window()
                        .set_position(PhysicalPosition::new(origin.0, origin.1));
                    let _ = pie_win.show();
                    win32::configure_overlay_window(pie_win.window());
                }
                OverlayStyle::Grid | OverlayStyle::SectionedGrid => {
                    let sections =
                        ipc::load_overlay_sections_for(self.radial.ipc_override.as_ref(), &entry);
                    let layout = compute_grid_layout(&sections, entry.style, entry.columns);
                    let scale = grid_win.window().scale_factor().max(1.0);
                    let width_px = (layout.width * scale).round() as i32;
                    let height_px = (layout.height * scale).round() as i32;

                    let origin = match win32::monitor_work_area(cursor) {
                        Some(work_area) => {
                            clamp_rect_origin(cursor, width_px, height_px, work_area)
                        }
                        None => (cursor.0 - width_px / 2, cursor.1 - height_px / 2),
                    };

                    sync_grid_ui(grid_win, &layout, false);
                    grid_win
                        .window()
                        .set_position(PhysicalPosition::new(origin.0, origin.1));
                    let _ = grid_win.show();
                    win32::configure_overlay_window(grid_win.window());

                    self.grid_popup_layout = Some(layout);
                    self.grid_popup_opened_at = Some(Instant::now());
                    self.active_popup_id = Some(entry.id);
                    self.active_popup_spec = spec;
                }
            }
        }

        fn close_popup(
            &mut self,
            radial_win: &RadialOverlay,
            pie_win: &PieOverlay,
            grid_win: &GridOverlay,
        ) {
            if self.radial.session.take().is_some() {
                self.radial.opened_at = None;
                match self.radial.geom {
                    PopupPolarGeometry::Radial(_) => {
                        let _ = radial_win.hide();
                    }
                    PopupPolarGeometry::Pie(_) => {
                        let _ = pie_win.hide();
                    }
                }
            }
            if self.grid_popup_layout.take().is_some() {
                self.grid_popup_opened_at = None;
                let _ = grid_win.hide();
            }
            self.active_popup_id = None;
            self.active_popup_spec = None;
        }

        fn start_pinned_drag(&mut self, overlay_id: &str) {
            let Some(cursor) = win32::cursor_pos() else {
                return;
            };
            let Some(entry) = self.pinned.get(overlay_id) else {
                return;
            };
            self.pinned_drag = Some(Win32PinnedDrag {
                overlay_id: overlay_id.to_string(),
                start_cursor: cursor,
                start_origin: entry.origin,
                current_origin: entry.origin,
                moved_past_threshold: false,
            });
        }

        fn update_pinned_drag(&mut self) {
            let Some(drag) = self.pinned_drag.as_mut() else {
                return;
            };
            let Some(cursor) = win32::cursor_pos() else {
                return;
            };
            let dx = cursor.0 - drag.start_cursor.0;
            let dy = cursor.1 - drag.start_cursor.1;
            if !drag.moved_past_threshold {
                if dx.abs() < DRAG_THRESHOLD_PX && dy.abs() < DRAG_THRESHOLD_PX {
                    return;
                }
                drag.moved_past_threshold = true;
            }
            let next = (drag.start_origin.0 + dx, drag.start_origin.1 + dy);
            if next != drag.current_origin {
                drag.current_origin = next;
                if let Some(entry) = self.pinned.get_mut(&drag.overlay_id) {
                    entry.origin = next;
                    win32::move_pinned_overlay_window(entry.window.window(), next.0, next.1);
                }
            }
        }

        /// Finishes an active pinned HUD drag. Returns `true` if a pinned refresh
        /// should be triggered (e.g. double-click reset to anchor).
        fn finish_pinned_drag(&mut self) -> bool {
            let Some(drag) = self.pinned_drag.take() else {
                return false;
            };
            if drag.moved_past_threshold {
                let pos = PinnedPosition {
                    x: drag.current_origin.0,
                    y: drag.current_origin.1,
                };
                self.overlay_state.set_pinned_position(&drag.overlay_id, pos);
                state::save_overlay_state(&self.overlay_state);
                if let Some(entry) = self.pinned.get_mut(&drag.overlay_id) {
                    entry.last_grip_click = None;
                }
                false
            } else if let Some(entry) = self.pinned.get_mut(&drag.overlay_id) {
                if entry
                    .last_grip_click
                    .is_some_and(|t| t.elapsed() <= DOUBLE_CLICK_WINDOW)
                {
                    entry.last_grip_click = None;
                    if self.overlay_state.get_pinned_position(&drag.overlay_id).is_some() {
                        self.overlay_state.remove_pinned_position(&drag.overlay_id);
                        state::save_overlay_state(&self.overlay_state);
                        return true;
                    }
                } else {
                    entry.last_grip_click = Some(Instant::now());
                }
                false
            } else {
                false
            }
        }

        fn finish_radial_outcome(
            &mut self,
            radial_win: &RadialOverlay,
            pie_win: &PieOverlay,
            grid_win: &GridOverlay,
            refresh_weak: slint::Weak<GridOverlay>,
            outcome: SessionOutcome,
        ) {
            match outcome {
                SessionOutcome::StayOpen => match self.radial.geom {
                    PopupPolarGeometry::Radial(_) => self.radial.sync_ui(radial_win),
                    PopupPolarGeometry::Pie(_) => self.radial.sync_pie_ui(pie_win),
                },
                SessionOutcome::Confirm(idx) => {
                    let action = self
                        .radial
                        .session
                        .as_ref()
                        .and_then(|s| s.items.get(idx))
                        .map(|item| item.action.clone());
                    self.close_popup(radial_win, pie_win, grid_win);
                    if let Some(action) = action {
                        let ep = self.radial.ipc_override.clone();
                        ipc::execute_action_with_callback(ep, action, move || {
                            trigger_pinned_refresh(refresh_weak);
                        });
                    }
                }
                SessionOutcome::Cancel => {
                    self.close_popup(radial_win, pie_win, grid_win);
                }
            }
        }
    }

    fn create_pinned_window(
        state_rc: &Rc<RefCell<WinitOverlayState>>,
        refresh_weak: &slint::Weak<GridOverlay>,
        overlay_id: &str,
    ) -> Result<GridOverlay, slint::PlatformError> {
        let win = GridOverlay::new()?;
        let resolved_theme = crate::theme::resolve_system();
        crate::theme::apply_to_window(&win, &resolved_theme);

        // Tile click: execute action without closing and refresh all pinned HUDs.
        {
            let st = Rc::clone(state_rc);
            let rw = refresh_weak.clone();
            let id = overlay_id.to_string();
            win.on_tile_clicked(move |idx| {
                let (action, ep) = {
                    let s = st.borrow();
                    let action = s.pinned.get(&id).and_then(|entry| {
                        entry
                            .layout
                            .as_ref()
                            .and_then(|l| usize::try_from(idx).ok().and_then(|i| l.action_at(i)))
                    });
                    (action, s.radial.ipc_override.clone())
                };
                if let Some(action) = action {
                    let rw_cb = rw.clone();
                    ipc::execute_action_with_callback(ep, action, move || {
                        trigger_pinned_refresh(rw_cb);
                    });
                }
            });
        }

        // Drag callbacks.
        {
            let st = Rc::clone(state_rc);
            let id = overlay_id.to_string();
            win.on_drag_started(move |_x, _y| {
                st.borrow_mut().start_pinned_drag(&id);
            });
        }
        {
            let st = Rc::clone(state_rc);
            win.on_drag_moved(move |_x, _y| {
                st.borrow_mut().update_pinned_drag();
            });
        }
        {
            let st = Rc::clone(state_rc);
            let rw = refresh_weak.clone();
            win.on_drag_ended(move || {
                let needs_refresh = st.borrow_mut().finish_pinned_drag();
                if needs_refresh {
                    trigger_pinned_refresh(rw.clone());
                }
            });
        }

        Ok(win)
    }

    fn sync_pinned(
        state_rc: &Rc<RefCell<WinitOverlayState>>,
        refresh_weak: &slint::Weak<GridOverlay>,
    ) {
        let (desired_entries, ipc_override) = {
            let s = state_rc.borrow();
            let mut entries: Vec<OverlayEntryConfig> = s
                .config
                .resolved_overlays()
                .into_iter()
                .filter(|e| e.enabled && e.mode == OverlayMode::Pinned)
                .collect();
            if entries.is_empty() && s.pin_now {
                entries.push(s.config.fallback_pinned_entry());
            }
            (entries, s.radial.ipc_override.clone())
        };

        let desired_ids: HashSet<String> = desired_entries.iter().map(|e| e.id.clone()).collect();
        {
            let mut s = state_rc.borrow_mut();
            let stale_ids: Vec<String> = s
                .pinned
                .keys()
                .filter(|id| !desired_ids.contains(*id))
                .cloned()
                .collect();
            for id in stale_ids {
                if s.pinned_drag
                    .as_ref()
                    .is_some_and(|d| d.overlay_id == id)
                {
                    s.pinned_drag = None;
                }
                if let Some(entry) = s.pinned.remove(&id)
                    && entry.visible
                {
                    let _ = entry.window.hide();
                }
            }
        }

        if desired_entries.is_empty() {
            return;
        }

        let status = ipc::fetch_status(ipc_override.as_ref());
        let resolved_theme = crate::theme::resolve_system();

        for cfg_entry in desired_entries {
            let is_dragging = state_rc
                .borrow()
                .pinned_drag
                .as_ref()
                .is_some_and(|d| d.overlay_id == cfg_entry.id);
            if is_dragging {
                continue;
            }

            let needs_create = !state_rc.borrow().pinned.contains_key(&cfg_entry.id);
            if needs_create {
                match create_pinned_window(state_rc, refresh_weak, &cfg_entry.id) {
                    Ok(win) => {
                        state_rc.borrow_mut().pinned.insert(
                            cfg_entry.id.clone(),
                            PinnedWindowEntry {
                                window: win,
                                layout: None,
                                visible: false,
                                origin: (0, 0),
                                last_grip_click: None,
                            },
                        );
                    }
                    Err(err) => {
                        eprintln!(
                            "omniput-overlay: failed to create pinned GridOverlay '{}': {err}",
                            cfg_entry.id
                        );
                        continue;
                    }
                }
            }

            let style = match cfg_entry.style {
                OverlayStyle::Radial | OverlayStyle::Pie => OverlayStyle::SectionedGrid,
                other => other,
            };
            let sections = ipc::build_overlay_sections(&cfg_entry, status.as_ref());
            let layout = compute_pinned_grid_layout(&sections, style, cfg_entry.columns);

            let mut s = state_rc.borrow_mut();
            let saved_pos = s.overlay_state.get_pinned_position(&cfg_entry.id);
            let Some(entry) = s.pinned.get_mut(&cfg_entry.id) else {
                continue;
            };
            crate::theme::apply_to_window(&entry.window, &resolved_theme);
            sync_grid_ui(&entry.window, &layout, true);

            let scale = entry.window.window().scale_factor().max(1.0);
            let width_px = (layout.width * scale).round() as i32;
            let height_px = (layout.height * scale).round() as i32;
            let origin = if let Some(saved) = saved_pos {
                let work_area = win32::monitor_work_area((saved.x, saved.y))
                    .or_else(win32::primary_monitor_work_area)
                    .unwrap_or((0, 0, 1920, 1080));
                clamp_top_left_origin((saved.x, saved.y), width_px, height_px, work_area)
            } else {
                let margin_px = (cfg_entry.margin as f32 * scale).round() as i32;
                let work_area = win32::primary_monitor_work_area().unwrap_or((0, 0, 1920, 1080));
                compute_pinned_origin(work_area, width_px, height_px, cfg_entry.anchor, margin_px)
            };

            entry.origin = origin;
            entry
                .window
                .window()
                .set_position(PhysicalPosition::new(origin.0, origin.1));
            if !entry.visible {
                // Apply non-focus-stealing style immediately before showing.
                win32::configure_pinned_overlay_window(entry.window.window(), origin.0, origin.1);
                let _ = entry.window.show();
                entry.visible = true;
            }
            // Non-focus-stealing topmost tool window; never calls SetForegroundWindow.
            win32::configure_pinned_overlay_window(entry.window.window(), origin.0, origin.1);
            entry.layout = Some(layout);
        }
    }

    pub(crate) fn run(ipc_override: Option<IpcEndpoint>, open_now: bool, pin_now: bool) {
        let radial_window = RadialOverlay::new().expect("failed to create RadialOverlay");
        let pie_window = PieOverlay::new().expect("failed to create PieOverlay");
        let grid_window = GridOverlay::new().expect("failed to create popup GridOverlay");

        let resolved_theme = crate::theme::resolve_system();
        crate::theme::apply_to_window(&radial_window, &resolved_theme);
        crate::theme::apply_to_window(&pie_window, &resolved_theme);
        crate::theme::apply_to_window(&grid_window, &resolved_theme);

        let shared_config = Arc::new(Mutex::new(OverlayConfig::default()));
        let pending_toggle_ids: Arc<Mutex<VecDeque<String>>> =
            Arc::new(Mutex::new(VecDeque::new()));
        let state = Rc::new(RefCell::new(WinitOverlayState::new(
            ipc_override.clone(),
            pin_now,
        )));

        // Listen for global hotkeys on Windows.
        let initial_cfg = OverlayConfig::default();
        let initial_hotkeys = vec![(DEFAULT_POPUP_ID.to_string(), HotkeySpec::default())];
        let hotkey_handle = {
            let weak = radial_window.as_weak();
            let toggle_ids = Arc::clone(&pending_toggle_ids);
            win32::spawn_hotkey_listener(
                initial_cfg.enabled,
                initial_hotkeys,
                move |overlay_id| {
                    if let Ok(mut queue) = toggle_ids.lock() {
                        queue.push_back(overlay_id);
                    }
                    let weak_inner = weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = weak_inner.upgrade() {
                            w.invoke_toggle_requested();
                        }
                    });
                },
            )
        };

        // Radial popup callbacks.
        {
            let st = Rc::clone(&state);
            let weak = radial_window.as_weak();
            radial_window.on_pointer_moved(move |dx, dy| {
                let Some(w) = weak.upgrade() else {
                    return;
                };
                let mut s = st.borrow_mut();
                if s.radial.on_pointer_moved(dx, dy) {
                    s.radial.sync_ui(&w);
                } else {
                    s.radial.sync_radial_arc(&w);
                }
            });
        }

        {
            let st = Rc::clone(&state);
            let radial_weak = radial_window.as_weak();
            let pie_weak = pie_window.as_weak();
            let grid_weak = grid_window.as_weak();
            radial_window.on_pointer_clicked(move |dx, dy| {
                let (Some(rw), Some(pw), Some(gw)) = (
                    radial_weak.upgrade(),
                    pie_weak.upgrade(),
                    grid_weak.upgrade(),
                ) else {
                    return;
                };
                let mut s = st.borrow_mut();
                let geom = s.radial.geom;
                let outcome = s
                    .radial
                    .session
                    .as_mut()
                    .map(|sess| sess.on_click(dx, dy, &geom))
                    .unwrap_or(SessionOutcome::Cancel);
                s.finish_radial_outcome(&rw, &pw, &gw, grid_weak.clone(), outcome);
            });
        }

        {
            let st = Rc::clone(&state);
            let radial_weak = radial_window.as_weak();
            let pie_weak = pie_window.as_weak();
            let grid_weak = grid_window.as_weak();
            radial_window.on_cancel_requested(move || {
                if let (Some(rw), Some(pw), Some(gw)) = (
                    radial_weak.upgrade(),
                    pie_weak.upgrade(),
                    grid_weak.upgrade(),
                ) {
                    st.borrow_mut().close_popup(&rw, &pw, &gw);
                }
            });
        }

        {
            let st = Rc::clone(&state);
            let radial_weak = radial_window.as_weak();
            let pie_weak = pie_window.as_weak();
            let grid_weak = grid_window.as_weak();
            let toggle_ids = Arc::clone(&pending_toggle_ids);
            let hk = hotkey_handle.clone();
            radial_window.on_toggle_requested(move || {
                let (Some(rw), Some(pw), Some(gw)) = (
                    radial_weak.upgrade(),
                    pie_weak.upgrade(),
                    grid_weak.upgrade(),
                ) else {
                    return;
                };
                let requested_id = toggle_ids.lock().ok().and_then(|mut q| q.pop_front());
                let mut s = st.borrow_mut();
                let target_id =
                    resolve_popup_entry(&s.config, requested_id.as_deref()).map(|e| e.id);
                let same_popup = requested_id.is_none()
                    || (target_id.is_some() && s.active_popup_id == target_id);

                if same_popup {
                    if let Some(session) = s.radial.session.as_ref() {
                        if session.should_close_on_hotkey_trigger() {
                            s.close_popup(&rw, &pw, &gw);
                        }
                        return;
                    } else if s.grid_popup_layout.is_some() {
                        if s.grid_popup_opened_at
                            .is_some_and(|t| t.elapsed() > FOCUS_GRACE_PERIOD)
                        {
                            s.close_popup(&rw, &pw, &gw);
                        }
                        return;
                    }
                }

                s.open_popup(&rw, &pw, &gw, requested_id.as_deref(), &hk);
            });
        }

        // Pie popup callbacks.
        {
            let st = Rc::clone(&state);
            let weak = pie_window.as_weak();
            pie_window.on_pointer_moved(move |dx, dy| {
                let Some(pw) = weak.upgrade() else {
                    return;
                };
                let mut s = st.borrow_mut();
                if s.radial.on_pointer_moved(dx, dy) {
                    s.radial.sync_pie_ui(&pw);
                } else {
                    s.radial.sync_pie_arc(&pw);
                }
            });
        }

        {
            let st = Rc::clone(&state);
            let radial_weak = radial_window.as_weak();
            let pie_weak = pie_window.as_weak();
            let grid_weak = grid_window.as_weak();
            pie_window.on_pointer_clicked(move |dx, dy| {
                let (Some(rw), Some(pw), Some(gw)) = (
                    radial_weak.upgrade(),
                    pie_weak.upgrade(),
                    grid_weak.upgrade(),
                ) else {
                    return;
                };
                let mut s = st.borrow_mut();
                let geom = s.radial.geom;
                let outcome = s
                    .radial
                    .session
                    .as_mut()
                    .map(|sess| sess.on_click(dx, dy, &geom))
                    .unwrap_or(SessionOutcome::Cancel);
                s.finish_radial_outcome(&rw, &pw, &gw, grid_weak.clone(), outcome);
            });
        }

        {
            let st = Rc::clone(&state);
            let radial_weak = radial_window.as_weak();
            let pie_weak = pie_window.as_weak();
            let grid_weak = grid_window.as_weak();
            pie_window.on_cancel_requested(move || {
                if let (Some(rw), Some(pw), Some(gw)) = (
                    radial_weak.upgrade(),
                    pie_weak.upgrade(),
                    grid_weak.upgrade(),
                ) {
                    st.borrow_mut().close_popup(&rw, &pw, &gw);
                }
            });
        }

        // Grid popup callbacks.
        {
            let st = Rc::clone(&state);
            let radial_weak = radial_window.as_weak();
            let pie_weak = pie_window.as_weak();
            let grid_weak = grid_window.as_weak();
            grid_window.on_tile_clicked(move |idx| {
                let (Some(rw), Some(pw), Some(gw)) = (
                    radial_weak.upgrade(),
                    pie_weak.upgrade(),
                    grid_weak.upgrade(),
                ) else {
                    return;
                };
                let (action, ep) = {
                    let mut s = st.borrow_mut();
                    let action = s
                        .grid_popup_layout
                        .as_ref()
                        .and_then(|l| usize::try_from(idx).ok().and_then(|i| l.action_at(i)));
                    let ep = s.radial.ipc_override.clone();
                    s.close_popup(&rw, &pw, &gw);
                    (action, ep)
                };
                if let Some(action) = action {
                    let gw_cb = grid_weak.clone();
                    ipc::execute_action_with_callback(ep, action, move || {
                        trigger_pinned_refresh(gw_cb);
                    });
                }
            });
        }

        {
            let st = Rc::clone(&state);
            let radial_weak = radial_window.as_weak();
            let pie_weak = pie_window.as_weak();
            let grid_weak = grid_window.as_weak();
            grid_window.on_cancel_requested(move || {
                if let (Some(rw), Some(pw), Some(gw)) = (
                    radial_weak.upgrade(),
                    pie_weak.upgrade(),
                    grid_weak.upgrade(),
                ) {
                    st.borrow_mut().close_popup(&rw, &pw, &gw);
                }
            });
        }

        // Central refresh callback hosted on `grid_window` (which lives for the entire app lifetime).
        {
            let st = Rc::clone(&state);
            let cfg_arc = Arc::clone(&shared_config);
            let radial_weak = radial_window.as_weak();
            let pie_weak = pie_window.as_weak();
            let grid_weak = grid_window.as_weak();
            grid_window.on_refresh_requested(move || {
                let latest = cfg_arc.lock().map(|g| g.clone()).unwrap_or_default();
                {
                    let mut s = st.borrow_mut();
                    s.config = latest;
                    if !s.config.enabled
                        && let (Some(rw), Some(pw), Some(gw)) = (
                            radial_weak.upgrade(),
                            pie_weak.upgrade(),
                            grid_weak.upgrade(),
                        )
                    {
                        s.close_popup(&rw, &pw, &gw);
                    }
                }
                sync_pinned(&st, &grid_weak);
            });
        }

        // Connect to omniput-daemon via omniput-module-sdk for `overlay:` config hot-reload.
        {
            let hk = hotkey_handle.clone();
            let cfg_arc = Arc::clone(&shared_config);
            let refresh_weak = grid_window.as_weak();
            ipc::spawn_module_worker(ipc_override, move |cfg, hotkeys| {
                hk.update(cfg.enabled, hotkeys);
                if let Ok(mut guard) = cfg_arc.lock() {
                    *guard = cfg;
                }
                trigger_pinned_refresh(refresh_weak.clone());
            });
        }

        // Poll trigger key release, cursor position (Pending/Hold), and focus loss (Toggle / Grid).
        let poll_timer = Timer::default();
        {
            let st = Rc::clone(&state);
            let radial_weak = radial_window.as_weak();
            let pie_weak = pie_window.as_weak();
            let grid_weak = grid_window.as_weak();
            poll_timer.start(TimerMode::Repeated, Duration::from_millis(16), move || {
                let (Some(rw), Some(pw), Some(gw)) = (
                    radial_weak.upgrade(),
                    pie_weak.upgrade(),
                    grid_weak.upgrade(),
                ) else {
                    return;
                };
                let mut needs_pinned_refresh = false;
                {
                    let mut s = st.borrow_mut();

                    if s.pinned_drag.is_some() {
                        if win32::is_left_mouse_button_down() {
                            s.update_pinned_drag();
                        } else {
                            needs_pinned_refresh = s.finish_pinned_drag();
                        }
                    }

                    if s.is_popup_open() {
                        if s.radial.session.is_some() {
                            let geom = s.radial.geom;
                            let opened_at = s.radial.opened_at;
                            let is_pie = matches!(geom, PopupPolarGeometry::Pie(_));
                            let scale = if is_pie {
                                pw.window().scale_factor().max(1.0)
                            } else {
                                rw.window().scale_factor().max(1.0)
                            };
                            let mode = s.radial.session.as_ref().unwrap().mode;
                            let active_spec = s.active_popup_spec.unwrap_or_default();
                            match mode {
                                MenuMode::Pending | MenuMode::Hold => {
                                    let mut finished_outcome = None;
                                    let mut selection_changed = false;
                                    if let Some(session) = s.radial.session.as_mut() {
                                        if let Some((cx, cy)) = win32::cursor_pos() {
                                            let dx = (cx - session.center_screen.0) as f32 / scale;
                                            let dy = (cy - session.center_screen.1) as f32 / scale;
                                            selection_changed =
                                                session.on_pointer_move(dx, dy, &geom);
                                        }
                                        if !win32::is_hotkey_held(active_spec) {
                                            finished_outcome = Some(session.on_trigger_release());
                                        }
                                    }
                                    if let Some(outcome) = finished_outcome {
                                        s.finish_radial_outcome(
                                            &rw,
                                            &pw,
                                            &gw,
                                            grid_weak.clone(),
                                            outcome,
                                        );
                                    } else if is_pie {
                                        if selection_changed {
                                            s.radial.sync_pie_ui(&pw);
                                        } else {
                                            s.radial.sync_pie_arc(&pw);
                                        }
                                    } else if selection_changed {
                                        s.radial.sync_ui(&rw);
                                    } else {
                                        s.radial.sync_radial_arc(&rw);
                                    }
                                }
                                MenuMode::Toggle => {
                                    let is_fg = if is_pie {
                                        win32::is_overlay_foreground(pw.window())
                                    } else {
                                        win32::is_overlay_foreground(rw.window())
                                    };
                                    if opened_at
                                        .is_some_and(|t| t.elapsed() > FOCUS_GRACE_PERIOD)
                                        && !is_fg
                                    {
                                        s.close_popup(&rw, &pw, &gw);
                                    }
                                }
                            }
                        } else if s.grid_popup_layout.is_some()
                            && s.grid_popup_opened_at
                                .is_some_and(|t| t.elapsed() > FOCUS_GRACE_PERIOD)
                            && !win32::is_overlay_foreground(gw.window())
                        {
                            s.close_popup(&rw, &pw, &gw);
                        }
                    }
                }
                if needs_pinned_refresh {
                    sync_pinned(&st, &grid_weak);
                }
            });
        }

        if pin_now {
            sync_pinned(&state, &grid_window.as_weak());
        }
        if open_now {
            state.borrow_mut().open_popup(
                &radial_window,
                &pie_window,
                &grid_window,
                None,
                &hotkey_handle,
            );
        }

        // Keep the event loop running even while the overlay windows are hidden.
        slint::run_event_loop_until_quit().expect("slint event loop failed");
    }
}

fn main() {
    let cli = OverlayCli::parse();

    if let Some(ref toggle_id) = cli.toggle {
        #[cfg(target_os = "linux")]
        {
            let target = (!toggle_id.trim().is_empty()).then_some(toggle_id.as_str());
            if let Err(err) = wayland::send_toggle_to_running_instance(target) {
                eprintln!(
                    "omniput-overlay: failed to toggle running instance ({}): {err}",
                    wayland::toggle_socket_path().display()
                );
                std::process::exit(1);
            }
            return;
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = toggle_id;
            eprintln!("omniput-overlay: --toggle is only supported on Linux Wayland");
            std::process::exit(1);
        }
    }

    let ipc_override = cli.ipc.map(IpcEndpoint::from_path);

    #[cfg(target_os = "linux")]
    wayland::run(ipc_override, cli.open_now, cli.pin_now);

    #[cfg(not(target_os = "linux"))]
    winit_app::run(ipc_override, cli.open_now, cli.pin_now);
}
