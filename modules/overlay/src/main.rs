//! `omniput-overlay`: radial menu overlay module for omniput.
//!
//! Runs as an independent process alongside `omniput-daemon`, registering as the
//! `"overlay"` module via `omniput-module-sdk` for `overlay:` configuration
//! (`enabled`, `hotkey`).
//!
//! - On Linux, renders a native `zwlr_layer_surface_v1` overlay using Slint's
//!   `MinimalSoftwareWindow` over safe `wl_shm` buffers and listens on a local
//!   Unix control socket for instant `omniput-overlay --toggle` commands.
//! - On Windows, listens for the global hotkey via Win32 `RegisterHotKey` and
//!   pops up a transparent Slint radial wheel centered at the cursor.

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod config;
mod ipc;
mod radial;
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

use crate::radial::{MenuMode, RadialAction, RadialGeometry, RadialSession, SessionOutcome};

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
    about = "Radial menu overlay module for omniput"
)]
struct OverlayCli {
    /// Override local IPC socket (Unix) or named pipe (Windows).
    #[arg(long, value_name = "PATH")]
    ipc: Option<PathBuf>,
    /// Open the radial menu immediately at startup for testing.
    #[arg(long)]
    open_now: bool,
    /// Toggle a running omniput-overlay instance open or closed and exit.
    #[arg(long)]
    toggle: bool,
}

slint::include_modules!();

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
    pub(crate) fn on_hotkey_released(&mut self) -> Option<(SessionOutcome, Option<RadialAction>)> {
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
    use std::time::{Duration, Instant};

    use omniput_ipc::IpcEndpoint;
    use slint::{ComponentHandle, PhysicalPosition, Timer, TimerMode};

    use crate::config::{HotkeySpec, OverlayConfig};
    use crate::radial::{MenuMode, RadialSession, SessionOutcome, clamp_window_origin};
    use crate::{OverlayController, RadialOverlay, ipc, win32};

    const FOCUS_GRACE_PERIOD: Duration = Duration::from_millis(150);

    impl OverlayController {
        fn open(&mut self, window: &RadialOverlay) {
            let cursor = win32::cursor_pos().unwrap_or((600, 400));
            let scale = window.window().scale_factor().max(1.0);
            let size_px = (self.geom.window_size * scale).round() as i32;
            let half_px = (self.geom.half() * scale).round() as i32;

            let (origin, center) = match win32::monitor_work_area(cursor) {
                Some(work_area) => clamp_window_origin(cursor, half_px, size_px, work_area),
                None => ((cursor.0 - half_px, cursor.1 - half_px), cursor),
            };

            let items = ipc::load_menu_items(self.ipc_override.as_ref());
            self.session = Some(RadialSession::open(items, center));
            self.opened_at = Some(Instant::now());

            window
                .window()
                .set_position(PhysicalPosition::new(origin.0, origin.1));
            self.sync_ui(window);
            let _ = window.show();
            win32::configure_overlay_window(window.window());
        }

        fn close(&mut self, window: &RadialOverlay) {
            self.session = None;
            self.opened_at = None;
            let _ = window.hide();
        }

        fn finish_outcome(&mut self, window: &RadialOverlay, outcome: SessionOutcome) {
            match outcome {
                SessionOutcome::StayOpen => {
                    self.sync_ui(window);
                }
                SessionOutcome::Confirm(idx) => {
                    let action = self
                        .session
                        .as_ref()
                        .and_then(|s| s.items.get(idx))
                        .map(|item| item.action.clone());
                    self.close(window);
                    if let Some(action) = action {
                        ipc::execute_action(self.ipc_override.clone(), action);
                    }
                }
                SessionOutcome::Cancel => {
                    self.close(window);
                }
            }
        }
    }

    pub(crate) fn run(ipc_override: Option<IpcEndpoint>, open_now: bool) {
        let window = RadialOverlay::new().expect("failed to create RadialOverlay");
        let controller = Rc::new(RefCell::new(OverlayController::new(ipc_override.clone())));

        {
            let ctrl = Rc::clone(&controller);
            let weak = window.as_weak();
            window.on_pointer_moved(move |dx, dy| {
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
            let weak = window.as_weak();
            window.on_pointer_clicked(move |dx, dy| {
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
                c.finish_outcome(&w, outcome);
            });
        }

        {
            let ctrl = Rc::clone(&controller);
            let weak = window.as_weak();
            window.on_cancel_requested(move || {
                if let Some(w) = weak.upgrade() {
                    ctrl.borrow_mut().close(&w);
                }
            });
        }

        {
            let ctrl = Rc::clone(&controller);
            let weak = window.as_weak();
            window.on_toggle_requested(move || {
                if let Some(w) = weak.upgrade() {
                    let mut c = ctrl.borrow_mut();
                    match c.session.as_ref() {
                        None => c.open(&w),
                        Some(session) if session.should_close_on_hotkey_trigger() => c.close(&w),
                        Some(_) => {}
                    }
                }
            });
        }

        // Listen for global hotkey on Windows.
        let initial_cfg = OverlayConfig::default();
        let hotkey_handle = {
            let weak = window.as_weak();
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
            let weak = window.as_weak();
            ipc::spawn_module_worker(ipc_override, move |cfg, spec| {
                hk.update(cfg.enabled, spec);
                if !cfg.enabled {
                    let weak_inner = weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = weak_inner.upgrade() {
                            w.invoke_cancel_requested();
                        }
                    });
                }
            });
        }

        // Poll trigger key release, cursor position (Pending/Hold), and focus loss (Toggle).
        let poll_timer = Timer::default();
        {
            let ctrl = Rc::clone(&controller);
            let weak = window.as_weak();
            let hk = hotkey_handle;
            poll_timer.start(TimerMode::Repeated, Duration::from_millis(16), move || {
                let Some(w) = weak.upgrade() else {
                    return;
                };
                let mut c = ctrl.borrow_mut();
                let geom = c.geom;
                let opened_at = c.opened_at;
                let scale = w.window().scale_factor().max(1.0);
                let Some(session) = c.session.as_mut() else {
                    return;
                };
                match session.mode {
                    MenuMode::Pending | MenuMode::Hold => {
                        if let Some((cx, cy)) = win32::cursor_pos() {
                            let dx = (cx - session.center_screen.0) as f32 / scale;
                            let dy = (cy - session.center_screen.1) as f32 / scale;
                            session.on_pointer_move(dx, dy, &geom);
                        }
                        if !win32::is_hotkey_held(hk.current_spec()) {
                            let outcome = session.on_trigger_release();
                            c.finish_outcome(&w, outcome);
                            return;
                        }
                        c.sync_ui(&w);
                    }
                    MenuMode::Toggle => {
                        if opened_at.is_some_and(|t| t.elapsed() > FOCUS_GRACE_PERIOD)
                            && !win32::is_overlay_foreground(w.window())
                        {
                            c.close(&w);
                        }
                    }
                }
            });
        }

        if open_now {
            controller.borrow_mut().open(&window);
        }

        // Keep the event loop running even while the overlay window is hidden.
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
    wayland::run(ipc_override, cli.open_now);

    #[cfg(not(target_os = "linux"))]
    winit_app::run(ipc_override, cli.open_now);
}
