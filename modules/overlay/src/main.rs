//! `omniput-overlay`: Windows-first radial menu overlay module for omniput.
//!
//! Runs as an independent process alongside `omniput-daemon` and `omniput-gui`,
//! listening for a global hotkey (`Ctrl+Alt+Space` on Windows) to pop up a
//! transparent Slint radial wheel centered at the cursor.

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod ipc;
mod radial;
#[cfg_attr(target_os = "windows", allow(unsafe_code))]
mod win32;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, ModelRc, PhysicalPosition, SharedString, Timer, TimerMode, VecModel};

use crate::radial::{MenuMode, RadialGeometry, RadialSession, SessionOutcome, clamp_window_origin};

slint::include_modules!();

const FOCUS_GRACE_PERIOD: Duration = Duration::from_millis(150);

struct OverlayController {
    geom: RadialGeometry,
    session: Option<RadialSession>,
    opened_at: Option<Instant>,
}

impl OverlayController {
    fn new() -> Self {
        Self {
            geom: RadialGeometry::default(),
            session: None,
            opened_at: None,
        }
    }

    fn sync_ui(&self, window: &RadialOverlay) {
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

        if let Some(idx) = session.selected {
            if let Some(item) = session.items.get(idx) {
                window.set_has_selection(true);
                window.set_center_title(SharedString::from(item.label.as_str()));
                let hint = match session.mode {
                    MenuMode::Hold => "Release to go",
                    MenuMode::Toggle | MenuMode::Pending => "Click to go",
                };
                window.set_center_hint(SharedString::from(hint));
                return;
            }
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

    fn open(&mut self, window: &RadialOverlay) {
        let cursor = win32::cursor_pos().unwrap_or((600, 400));
        let scale = window.window().scale_factor().max(1.0);
        let size_px = (self.geom.window_size * scale).round() as i32;
        let half_px = (self.geom.half() * scale).round() as i32;

        let (origin, center) = match win32::monitor_work_area(cursor) {
            Some(work_area) => clamp_window_origin(cursor, half_px, size_px, work_area),
            None => (
                (cursor.0 - half_px, cursor.1 - half_px),
                cursor,
            ),
        };

        let items = ipc::load_menu_items();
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
                    ipc::execute_action(action);
                }
            }
            SessionOutcome::Cancel => {
                self.close(window);
            }
        }
    }
}

fn main() {
    let open_now = std::env::args().any(|a| a == "--open-now");

    let window = RadialOverlay::new().expect("failed to create RadialOverlay");
    let controller = Rc::new(RefCell::new(OverlayController::new()));

    {
        let ctrl = Rc::clone(&controller);
        let weak = window.as_weak();
        window.on_pointer_moved(move |dx, dy| {
            let Some(w) = weak.upgrade() else {
                return;
            };
            let mut c = ctrl.borrow_mut();
            let geom = c.geom;
            if let Some(session) = c.session.as_mut() {
                session.on_pointer_move(dx, dy, &geom);
            }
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
                if c.session.is_none() {
                    c.open(&w);
                } else {
                    c.close(&w);
                }
            }
        });
    }

    // Poll trigger key release, cursor position (Pending/Hold), and focus loss (Toggle).
    let poll_timer = Timer::default();
    {
        let ctrl = Rc::clone(&controller);
        let weak = window.as_weak();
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
                    if !win32::is_hotkey_held() {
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

    // Listen for global hotkey on Windows.
    {
        let weak = window.as_weak();
        win32::spawn_hotkey_listener(move || {
            let weak_inner = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = weak_inner.upgrade() {
                    w.invoke_toggle_requested();
                }
            });
        });
    }

    if open_now {
        controller.borrow_mut().open(&window);
    }

    // Keep the event loop running even while the overlay window is hidden.
    slint::run_event_loop_until_quit().expect("slint event loop failed");
}
