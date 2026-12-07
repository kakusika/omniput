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
use slint::{ModelRc, SharedString, VecModel};

use crate::config::OverlayAction;
use crate::grid::GridLayout;
use crate::radial::{MenuMode, RadialGeometry, RadialSession, SessionOutcome};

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
    /// Toggle a running omniput-overlay instance open or closed and exit.
    #[arg(long)]
    toggle: bool,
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

pub(crate) struct OverlayController {
    pub(crate) geom: RadialGeometry,
    pub(crate) session: Option<RadialSession>,
    pub(crate) opened_at: Option<Instant>,
    pub(crate) ipc_override: Option<IpcEndpoint>,
}

impl OverlayController {
    pub(crate) fn new(ipc_override: Option<IpcEndpoint>) -> Self {
        Self {
            geom: RadialGeometry::default(),
            session: None,
            opened_at: None,
            ipc_override,
        }
    }

    pub(crate) fn on_pointer_moved(&mut self, dx: f32, dy: f32) {
        let geom = self.geom;
        if let Some(session) = self.session.as_mut() {
            session.on_pointer_move(dx, dy, &geom);
        }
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

    pub(crate) fn sync_ui(&self, window: &RadialOverlay) {
        let Some(session) = &self.session else {
            return;
        };
        let count = session.items.len();
        let label_width = self.geom.item_label_width(count);
        let items: Vec<RadialItemData> = session
            .items
            .iter()
            .enumerate()
            .map(|(idx, item)| {
                let (cx, cy) = self.geom.item_center(idx, count);
                let wedge_path = self.geom.sector_wedge_svg(idx, count);
                RadialItemData {
                    label: SharedString::from(item.label.as_str()),
                    subtitle: SharedString::from(item.subtitle.as_str()),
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
            window.set_center_title(SharedString::from(item.label.as_str()));
            let hint = match session.mode {
                MenuMode::Hold => "Release to go",
                MenuMode::Toggle | MenuMode::Pending => "Click to go",
            };
            window.set_center_hint(SharedString::from(hint));
            return;
        }

        window.set_has_selection(false);
        window.set_center_title(SharedString::from("OMNIPUT"));
        let hint = match session.mode {
            MenuMode::Pending => "Move or release",
            MenuMode::Hold => "Release to cancel",
            MenuMode::Toggle => "Click or Esc",
        };
        window.set_center_hint(SharedString::from(hint));
    }
}

#[cfg(not(target_os = "linux"))]
mod winit_app {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use omniput_ipc::IpcEndpoint;
    use slint::{ComponentHandle, PhysicalPosition, Timer, TimerMode};

    use crate::config::{HotkeySpec, OverlayConfig, OverlayStyle};
    use crate::grid::{
        GridLayout, clamp_rect_origin, clamp_top_left_origin, compute_grid_layout,
        compute_pinned_grid_layout, compute_pinned_origin,
    };
    use crate::radial::{MenuMode, RadialSession, SessionOutcome, clamp_window_origin};
    use crate::state::{self, PinnedPosition};
    use crate::{GridOverlay, OverlayController, RadialOverlay, ipc, sync_grid_ui, win32};

    const FOCUS_GRACE_PERIOD: Duration = Duration::from_millis(150);
    const DRAG_THRESHOLD_PX: i32 = 4;
    const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(400);

    #[derive(Debug, Clone, Copy)]
    struct Win32PinnedDrag {
        start_cursor: (i32, i32),
        start_origin: (i32, i32),
        current_origin: (i32, i32),
        moved_past_threshold: bool,
    }

    fn trigger_pinned_refresh(pinned_weak: slint::Weak<GridOverlay>) {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(pw) = pinned_weak.upgrade() {
                pw.invoke_refresh_requested();
            }
        });
    }

    struct WinitOverlayState {
        radial: OverlayController,
        config: OverlayConfig,
        pin_now: bool,
        grid_popup_layout: Option<GridLayout>,
        grid_popup_opened_at: Option<Instant>,
        pinned_layout: Option<GridLayout>,
        pinned_visible: bool,
        saved_pinned_pos: Option<PinnedPosition>,
        pinned_origin: (i32, i32),
        pinned_drag: Option<Win32PinnedDrag>,
        last_grip_click: Option<Instant>,
    }

    impl WinitOverlayState {
        fn new(ipc_override: Option<IpcEndpoint>, pin_now: bool) -> Self {
            Self {
                radial: OverlayController::new(ipc_override),
                config: OverlayConfig::default(),
                pin_now,
                grid_popup_layout: None,
                grid_popup_opened_at: None,
                pinned_layout: None,
                pinned_visible: false,
                saved_pinned_pos: state::load_pinned_position(),
                pinned_origin: (0, 0),
                pinned_drag: None,
                last_grip_click: None,
            }
        }

        fn is_popup_open(&self) -> bool {
            self.radial.session.is_some() || self.grid_popup_layout.is_some()
        }

        fn open_popup(&mut self, radial_win: &RadialOverlay, grid_win: &GridOverlay) {
            self.close_popup(radial_win, grid_win);
            let resolved_theme = crate::theme::resolve_system();
            crate::theme::apply_to_window(radial_win, &resolved_theme);
            crate::theme::apply_to_window(grid_win, &resolved_theme);
            let cursor = win32::cursor_pos().unwrap_or((600, 400));

            match self.config.style {
                OverlayStyle::Radial => {
                    let scale = radial_win.window().scale_factor().max(1.0);
                    let size_px = (self.radial.geom.window_size * scale).round() as i32;
                    let half_px = (self.radial.geom.half() * scale).round() as i32;

                    let (origin, center) = match win32::monitor_work_area(cursor) {
                        Some(work_area) => clamp_window_origin(cursor, half_px, size_px, work_area),
                        None => ((cursor.0 - half_px, cursor.1 - half_px), cursor),
                    };

                    let items =
                        ipc::load_menu_items(self.radial.ipc_override.as_ref(), &self.config);
                    self.radial.session = Some(RadialSession::open(items, center));
                    self.radial.opened_at = Some(Instant::now());

                    radial_win
                        .window()
                        .set_position(PhysicalPosition::new(origin.0, origin.1));
                    self.radial.sync_ui(radial_win);
                    let _ = radial_win.show();
                    win32::configure_overlay_window(radial_win.window());
                }
                OverlayStyle::Grid | OverlayStyle::SectionedGrid => {
                    let sections =
                        ipc::load_overlay_sections(self.radial.ipc_override.as_ref(), &self.config);
                    let layout =
                        compute_grid_layout(&sections, self.config.style, self.config.columns);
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
                }
            }
        }

        fn close_popup(&mut self, radial_win: &RadialOverlay, grid_win: &GridOverlay) {
            if self.radial.session.take().is_some() {
                self.radial.opened_at = None;
                let _ = radial_win.hide();
            }
            if self.grid_popup_layout.take().is_some() {
                self.grid_popup_opened_at = None;
                let _ = grid_win.hide();
            }
        }

        fn sync_pinned(&mut self, pinned_win: &GridOverlay) {
            let want_pinned = (self.config.enabled && self.config.pinned.enabled) || self.pin_now;
            if !want_pinned {
                if self.pinned_visible {
                    let _ = pinned_win.hide();
                    self.pinned_visible = false;
                }
                self.pinned_layout = None;
                self.pinned_drag = None;
                return;
            }
            if self.pinned_drag.is_some() {
                return;
            }

            let sections =
                ipc::load_overlay_sections(self.radial.ipc_override.as_ref(), &self.config);
            let style = match self.config.pinned.style {
                OverlayStyle::Radial => OverlayStyle::SectionedGrid,
                other => other,
            };
            let layout = compute_pinned_grid_layout(&sections, style, self.config.pinned.columns);
            sync_grid_ui(pinned_win, &layout, true);

            let scale = pinned_win.window().scale_factor().max(1.0);
            let width_px = (layout.width * scale).round() as i32;
            let height_px = (layout.height * scale).round() as i32;
            let origin = if let Some(saved) = self.saved_pinned_pos {
                let work_area = win32::monitor_work_area((saved.x, saved.y))
                    .or_else(win32::primary_monitor_work_area)
                    .unwrap_or((0, 0, 1920, 1080));
                clamp_top_left_origin((saved.x, saved.y), width_px, height_px, work_area)
            } else {
                let margin_px = (self.config.pinned.margin as f32 * scale).round() as i32;
                let work_area = win32::primary_monitor_work_area().unwrap_or((0, 0, 1920, 1080));
                compute_pinned_origin(
                    work_area,
                    width_px,
                    height_px,
                    self.config.pinned.anchor,
                    margin_px,
                )
            };

            self.pinned_origin = origin;
            pinned_win
                .window()
                .set_position(PhysicalPosition::new(origin.0, origin.1));
            if !self.pinned_visible {
                let _ = pinned_win.show();
                self.pinned_visible = true;
            }
            // Non-focus-stealing topmost tool window; never calls SetForegroundWindow.
            win32::configure_pinned_overlay_window(pinned_win.window(), origin.0, origin.1);
            self.pinned_layout = Some(layout);
        }

        fn start_pinned_drag(&mut self) {
            let Some(cursor) = win32::cursor_pos() else {
                return;
            };
            self.pinned_drag = Some(Win32PinnedDrag {
                start_cursor: cursor,
                start_origin: self.pinned_origin,
                current_origin: self.pinned_origin,
                moved_past_threshold: false,
            });
        }

        fn update_pinned_drag(&mut self, pinned_win: &GridOverlay) {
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
                self.pinned_origin = next;
                win32::move_pinned_overlay_window(pinned_win.window(), next.0, next.1);
            }
        }

        fn finish_pinned_drag(&mut self, pinned_win: &GridOverlay) {
            let Some(drag) = self.pinned_drag.take() else {
                return;
            };
            if drag.moved_past_threshold {
                let pos = PinnedPosition {
                    x: drag.current_origin.0,
                    y: drag.current_origin.1,
                };
                self.saved_pinned_pos = Some(pos);
                state::save_pinned_position(Some(pos));
                self.last_grip_click = None;
            } else if self
                .last_grip_click
                .is_some_and(|t| t.elapsed() <= DOUBLE_CLICK_WINDOW)
            {
                self.last_grip_click = None;
                if self.saved_pinned_pos.is_some() {
                    self.saved_pinned_pos = None;
                    state::save_pinned_position(None);
                    self.sync_pinned(pinned_win);
                }
            } else {
                self.last_grip_click = Some(Instant::now());
            }
        }

        fn finish_radial_outcome(
            &mut self,
            radial_win: &RadialOverlay,
            grid_win: &GridOverlay,
            pinned_weak: slint::Weak<GridOverlay>,
            outcome: SessionOutcome,
        ) {
            match outcome {
                SessionOutcome::StayOpen => {
                    self.radial.sync_ui(radial_win);
                }
                SessionOutcome::Confirm(idx) => {
                    let action = self
                        .radial
                        .session
                        .as_ref()
                        .and_then(|s| s.items.get(idx))
                        .map(|item| item.action.clone());
                    self.close_popup(radial_win, grid_win);
                    if let Some(action) = action {
                        let ep = self.radial.ipc_override.clone();
                        ipc::execute_action_with_callback(ep, action, move || {
                            trigger_pinned_refresh(pinned_weak);
                        });
                    }
                }
                SessionOutcome::Cancel => {
                    self.close_popup(radial_win, grid_win);
                }
            }
        }
    }

    pub(crate) fn run(ipc_override: Option<IpcEndpoint>, open_now: bool, pin_now: bool) {
        let radial_window = RadialOverlay::new().expect("failed to create RadialOverlay");
        let grid_window = GridOverlay::new().expect("failed to create popup GridOverlay");
        let pinned_window = GridOverlay::new().expect("failed to create pinned GridOverlay");

        let resolved_theme = crate::theme::resolve_system();
        crate::theme::apply_to_window(&radial_window, &resolved_theme);
        crate::theme::apply_to_window(&grid_window, &resolved_theme);
        crate::theme::apply_to_window(&pinned_window, &resolved_theme);

        let shared_config = Arc::new(Mutex::new(OverlayConfig::default()));
        let state = Rc::new(RefCell::new(WinitOverlayState::new(
            ipc_override.clone(),
            pin_now,
        )));

        // Radial popup callbacks.
        {
            let st = Rc::clone(&state);
            let weak = radial_window.as_weak();
            radial_window.on_pointer_moved(move |dx, dy| {
                let Some(w) = weak.upgrade() else {
                    return;
                };
                let mut s = st.borrow_mut();
                s.radial.on_pointer_moved(dx, dy);
                s.radial.sync_ui(&w);
            });
        }

        {
            let st = Rc::clone(&state);
            let radial_weak = radial_window.as_weak();
            let grid_weak = grid_window.as_weak();
            let pinned_weak = pinned_window.as_weak();
            radial_window.on_pointer_clicked(move |dx, dy| {
                let (Some(rw), Some(gw)) = (radial_weak.upgrade(), grid_weak.upgrade()) else {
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
                s.finish_radial_outcome(&rw, &gw, pinned_weak.clone(), outcome);
            });
        }

        {
            let st = Rc::clone(&state);
            let radial_weak = radial_window.as_weak();
            let grid_weak = grid_window.as_weak();
            radial_window.on_cancel_requested(move || {
                if let (Some(rw), Some(gw)) = (radial_weak.upgrade(), grid_weak.upgrade()) {
                    st.borrow_mut().close_popup(&rw, &gw);
                }
            });
        }

        {
            let st = Rc::clone(&state);
            let radial_weak = radial_window.as_weak();
            let grid_weak = grid_window.as_weak();
            radial_window.on_toggle_requested(move || {
                let (Some(rw), Some(gw)) = (radial_weak.upgrade(), grid_weak.upgrade()) else {
                    return;
                };
                let mut s = st.borrow_mut();
                if let Some(session) = s.radial.session.as_ref() {
                    if session.should_close_on_hotkey_trigger() {
                        s.close_popup(&rw, &gw);
                    }
                } else if s.grid_popup_layout.is_some() {
                    if s.grid_popup_opened_at
                        .is_some_and(|t| t.elapsed() > FOCUS_GRACE_PERIOD)
                    {
                        s.close_popup(&rw, &gw);
                    }
                } else {
                    s.open_popup(&rw, &gw);
                }
            });
        }

        // Grid popup callbacks.
        {
            let st = Rc::clone(&state);
            let radial_weak = radial_window.as_weak();
            let grid_weak = grid_window.as_weak();
            let pinned_weak = pinned_window.as_weak();
            grid_window.on_tile_clicked(move |idx| {
                let (Some(rw), Some(gw)) = (radial_weak.upgrade(), grid_weak.upgrade()) else {
                    return;
                };
                let (action, ep) = {
                    let mut s = st.borrow_mut();
                    let action = s
                        .grid_popup_layout
                        .as_ref()
                        .and_then(|l| usize::try_from(idx).ok().and_then(|i| l.action_at(i)));
                    let ep = s.radial.ipc_override.clone();
                    s.close_popup(&rw, &gw);
                    (action, ep)
                };
                if let Some(action) = action {
                    let pw_cb = pinned_weak.clone();
                    ipc::execute_action_with_callback(ep, action, move || {
                        trigger_pinned_refresh(pw_cb);
                    });
                }
            });
        }

        {
            let st = Rc::clone(&state);
            let radial_weak = radial_window.as_weak();
            let grid_weak = grid_window.as_weak();
            grid_window.on_cancel_requested(move || {
                if let (Some(rw), Some(gw)) = (radial_weak.upgrade(), grid_weak.upgrade()) {
                    st.borrow_mut().close_popup(&rw, &gw);
                }
            });
        }

        // Pinned HUD callbacks: execute action without closing and refresh live state.
        {
            let st = Rc::clone(&state);
            let pinned_weak = pinned_window.as_weak();
            pinned_window.on_tile_clicked(move |idx| {
                let (action, ep) = {
                    let s = st.borrow();
                    let action = s
                        .pinned_layout
                        .as_ref()
                        .and_then(|l| usize::try_from(idx).ok().and_then(|i| l.action_at(i)));
                    (action, s.radial.ipc_override.clone())
                };
                if let Some(action) = action {
                    let pw_cb = pinned_weak.clone();
                    ipc::execute_action_with_callback(ep, action, move || {
                        trigger_pinned_refresh(pw_cb);
                    });
                }
            });
        }

        {
            let st = Rc::clone(&state);
            let cfg_arc = Arc::clone(&shared_config);
            let radial_weak = radial_window.as_weak();
            let grid_weak = grid_window.as_weak();
            let pinned_weak = pinned_window.as_weak();
            pinned_window.on_refresh_requested(move || {
                let latest = cfg_arc.lock().map(|g| g.clone()).unwrap_or_default();
                let mut s = st.borrow_mut();
                s.config = latest;
                if !s.config.enabled
                    && let (Some(rw), Some(gw)) = (radial_weak.upgrade(), grid_weak.upgrade())
                {
                    s.close_popup(&rw, &gw);
                }
                if let Some(pw) = pinned_weak.upgrade() {
                    s.sync_pinned(&pw);
                }
            });
        }

        // Pinned HUD drag callbacks (grip bar and non-tile background).
        {
            let st = Rc::clone(&state);
            pinned_window.on_drag_started(move |_x, _y| {
                st.borrow_mut().start_pinned_drag();
            });
        }
        {
            let st = Rc::clone(&state);
            let pinned_weak = pinned_window.as_weak();
            pinned_window.on_drag_moved(move |_x, _y| {
                if let Some(pw) = pinned_weak.upgrade() {
                    st.borrow_mut().update_pinned_drag(&pw);
                }
            });
        }
        {
            let st = Rc::clone(&state);
            let pinned_weak = pinned_window.as_weak();
            pinned_window.on_drag_ended(move || {
                if let Some(pw) = pinned_weak.upgrade() {
                    st.borrow_mut().finish_pinned_drag(&pw);
                }
            });
        }

        // Listen for global hotkey on Windows.
        let initial_cfg = OverlayConfig::default();
        let hotkey_handle = {
            let weak = radial_window.as_weak();
            win32::spawn_hotkey_listener(initial_cfg.enabled, HotkeySpec::default(), move || {
                let weak_inner = weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = weak_inner.upgrade() {
                        w.invoke_toggle_requested();
                    }
                });
            })
        };

        // Connect to omniput-daemon via omniput-module-sdk for `overlay:` config hot-reload.
        {
            let hk = hotkey_handle.clone();
            let cfg_arc = Arc::clone(&shared_config);
            let pinned_weak = pinned_window.as_weak();
            ipc::spawn_module_worker(ipc_override, move |cfg, spec| {
                hk.update(cfg.enabled, spec);
                if let Ok(mut guard) = cfg_arc.lock() {
                    *guard = cfg;
                }
                trigger_pinned_refresh(pinned_weak.clone());
            });
        }

        // Poll trigger key release, cursor position (Pending/Hold), and focus loss (Toggle / Grid).
        let poll_timer = Timer::default();
        {
            let st = Rc::clone(&state);
            let radial_weak = radial_window.as_weak();
            let grid_weak = grid_window.as_weak();
            let pinned_weak = pinned_window.as_weak();
            let hk = hotkey_handle;
            poll_timer.start(TimerMode::Repeated, Duration::from_millis(16), move || {
                let (Some(rw), Some(gw)) = (radial_weak.upgrade(), grid_weak.upgrade()) else {
                    return;
                };
                let mut s = st.borrow_mut();

                if s.pinned_drag.is_some()
                    && let Some(pw) = pinned_weak.upgrade()
                {
                    if win32::is_left_mouse_button_down() {
                        s.update_pinned_drag(&pw);
                    } else {
                        s.finish_pinned_drag(&pw);
                    }
                }

                if !s.is_popup_open() {
                    return;
                }

                if s.radial.session.is_some() {
                    let geom = s.radial.geom;
                    let opened_at = s.radial.opened_at;
                    let scale = rw.window().scale_factor().max(1.0);
                    let mode = s.radial.session.as_ref().unwrap().mode;
                    match mode {
                        MenuMode::Pending | MenuMode::Hold => {
                            if let Some(session) = s.radial.session.as_mut() {
                                if let Some((cx, cy)) = win32::cursor_pos() {
                                    let dx = (cx - session.center_screen.0) as f32 / scale;
                                    let dy = (cy - session.center_screen.1) as f32 / scale;
                                    session.on_pointer_move(dx, dy, &geom);
                                }
                                if !win32::is_hotkey_held(hk.current_spec()) {
                                    let outcome = session.on_trigger_release();
                                    s.finish_radial_outcome(
                                        &rw,
                                        &gw,
                                        pinned_weak.clone(),
                                        outcome,
                                    );
                                    return;
                                }
                            }
                            s.radial.sync_ui(&rw);
                        }
                        MenuMode::Toggle => {
                            if opened_at.is_some_and(|t| t.elapsed() > FOCUS_GRACE_PERIOD)
                                && !win32::is_overlay_foreground(rw.window())
                            {
                                s.close_popup(&rw, &gw);
                            }
                        }
                    }
                } else if s.grid_popup_layout.is_some()
                    && s.grid_popup_opened_at
                        .is_some_and(|t| t.elapsed() > FOCUS_GRACE_PERIOD)
                    && !win32::is_overlay_foreground(gw.window())
                {
                    s.close_popup(&rw, &gw);
                }
            });
        }

        if pin_now {
            state.borrow_mut().sync_pinned(&pinned_window);
        }
        if open_now {
            state.borrow_mut().open_popup(&radial_window, &grid_window);
        }

        // Keep the event loop running even while the overlay windows are hidden.
        slint::run_event_loop_until_quit().expect("slint event loop failed");
    }
}

fn main() {
    let cli = OverlayCli::parse();

    if cli.toggle {
        #[cfg(target_os = "linux")]
        {
            if let Err(err) = wayland::send_toggle_to_running_instance() {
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
