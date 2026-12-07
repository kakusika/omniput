//! OS-independent polar menu state machine and geometry helpers.
//!
//! Supports hybrid hold-or-toggle interaction for both circular radial wheels
//! ([`RadialGeometry`]) and orbiting pill-card pie menus ([`PieGeometry`]):
//! - Opening starts in [`MenuMode::Pending`].
//! - Moving outside the center dead-zone while the trigger key is still held
//!   locks into [`MenuMode::Hold`]; releasing the trigger key then confirms
//!   the hovered sector (or cancels if back inside the center circle).
//! - Releasing the trigger key while still inside the center dead-zone locks
//!   into [`MenuMode::Toggle`]; the menu stays open until the user clicks a
//!   sector (confirm) or clicks the center / cancels.

#[allow(unused_imports)]
pub use origiri_overlay::{
    DEFAULT_COMPACT_LABEL_THRESHOLD, DEFAULT_HUB_RIM_WIDTH, PieGeometry, RADIAL_WINDOW_MARGIN,
    RadialGeometry,
};

use crate::config::{OverlayAction, PieOverlayConfig, RadialOverlayConfig};

/// Default logical height of a pie menu pill card.
pub const DEFAULT_PIE_ITEM_HEIGHT: f32 = 34.0;

/// Builds [`RadialGeometry`] from a validated [`RadialOverlayConfig`].
pub fn radial_geometry_from_config(cfg: &RadialOverlayConfig) -> RadialGeometry {
    RadialGeometry::from_radii(
        cfg.center_radius as f32,
        cfg.inner_radius as f32,
        cfg.outer_radius as f32,
        cfg.sector_gap as f32,
    )
}

/// Builds [`PieGeometry`] from a validated [`PieOverlayConfig`].
pub fn pie_geometry_from_config(cfg: &PieOverlayConfig) -> PieGeometry {
    PieGeometry::new(
        cfg.center_radius as f32,
        cfg.orbit_radius as f32,
        cfg.item_width as f32,
        DEFAULT_PIE_ITEM_HEIGHT,
    )
    .with_gap(cfg.item_gap as f32)
}

/// Polar geometry shared by both circular radial wheels and orbiting pie menus.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PopupPolarGeometry {
    Radial(RadialGeometry),
    Pie(PieGeometry),
}

impl Default for PopupPolarGeometry {
    fn default() -> Self {
        Self::Radial(RadialGeometry::default())
    }
}

impl PopupPolarGeometry {
    /// Returns the sector index for pointer offset `(dx, dy)` from the center,
    /// or `None` if inside the center dead-zone or `count == 0`.
    pub fn sector_at(&self, dx: f32, dy: f32, count: usize) -> Option<usize> {
        match self {
            Self::Radial(g) => g.sector_at(dx, dy, count),
            Self::Pie(g) => g.sector_at(dx, dy, count),
        }
    }

    /// Center dead-zone radius in logical pixels.
    #[allow(dead_code)]
    pub fn center_radius(&self) -> f32 {
        match self {
            Self::Radial(g) => g.center_radius,
            Self::Pie(g) => g.center_radius,
        }
    }

    /// Logical canvas `(width, height)` for `count` items.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn canvas_size_for(&self, count: usize) -> (f32, f32) {
        match self {
            Self::Radial(g) => (g.window_size, g.window_size),
            Self::Pie(g) => g.canvas_size_for(count),
        }
    }

    /// Logical canvas center `(cx, cy)` for `count` items.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn center_for(&self, count: usize) -> (f32, f32) {
        let (w, h) = self.canvas_size_for(count);
        (w * 0.5, h * 0.5)
    }

    /// Generates the continuous pointer-tracking directional rim arc SVG path
    /// for `(dx, dy)` relative to the hub center.
    pub fn indicator_arc_svg(&self, dx: f32, dy: f32, count: usize) -> String {
        match self {
            Self::Radial(g) => g.indicator_arc_svg(dx, dy, count),
            Self::Pie(g) => g.indicator_arc_svg_for(dx, dy, count),
        }
    }
}

/// Interaction mode of an open polar menu session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuMode {
    /// Opened with trigger held; waiting for pointer to leave center or key to release.
    Pending,
    /// Pointer left center while trigger was held; releasing trigger confirms/cancels.
    Hold,
    /// Trigger was released inside center; stays open until click or explicit cancel.
    Toggle,
}

/// Single selectable item in a radial or pie menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuItem {
    pub label: String,
    pub subtitle: String,
    pub icon: Option<String>,
    pub action: OverlayAction,
}

/// Clamps the square overlay window origin inside `work_area = (left, top, right, bottom)`
/// in physical pixels, returning `(window_origin, actual_center_screen)`.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub fn clamp_window_origin(
    cursor: (i32, i32),
    half_px: i32,
    size_px: i32,
    work_area: (i32, i32, i32, i32),
) -> ((i32, i32), (i32, i32)) {
    let (left, top, right, bottom) = work_area;
    let max_x = (right - size_px).max(left);
    let max_y = (bottom - size_px).max(top);
    let origin_x = (cursor.0 - half_px).clamp(left, max_x);
    let origin_y = (cursor.1 - half_px).clamp(top, max_y);
    (
        (origin_x, origin_y),
        (origin_x + half_px, origin_y + half_px),
    )
}

/// Outcome produced by a polar menu event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionOutcome {
    /// Keep the menu open.
    StayOpen,
    /// User confirmed the item at the given index.
    Confirm(usize),
    /// User cancelled the menu.
    Cancel,
}

/// State of an active radial or pie menu invocation.
#[derive(Debug, Clone)]
pub struct RadialSession {
    pub mode: MenuMode,
    pub items: Vec<MenuItem>,
    pub selected: Option<usize>,
    pub pointer_pos: Option<(f32, f32)>,
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub center_screen: (i32, i32),
}

impl RadialSession {
    /// Starts a new polar menu session in [`MenuMode::Pending`].
    pub fn open(items: Vec<MenuItem>, center_screen: (i32, i32)) -> Self {
        Self {
            mode: MenuMode::Pending,
            items,
            selected: None,
            pointer_pos: None,
            center_screen,
        }
    }

    /// Starts a new polar menu session directly in [`MenuMode::Toggle`]
    /// (used when summoned by a one-shot compositor toggle command).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn open_toggle(items: Vec<MenuItem>, center_screen: (i32, i32)) -> Self {
        Self {
            mode: MenuMode::Toggle,
            items,
            selected: None,
            pointer_pos: None,
            center_screen,
        }
    }

    /// Updates pointer offset `(dx, dy)` relative to center and hovered sector.
    ///
    /// Always records `pointer_pos` so callers can update `indicator_arc_path`
    /// continuously, and returns `true` when the hovered sector index changed.
    pub fn on_pointer_move(&mut self, dx: f32, dy: f32, geom: &PopupPolarGeometry) -> bool {
        self.pointer_pos = Some((dx, dy));
        let sector = geom.sector_at(dx, dy, self.items.len());
        let changed = self.selected != sector;
        self.selected = sector;
        if self.mode == MenuMode::Pending && sector.is_some() {
            self.mode = MenuMode::Hold;
        }
        changed
    }

    /// Computes the directional hub rim arc SVG path for the last pointer
    /// position, or an empty string if the pointer has not moved or is inside
    /// the center dead-zone.
    pub fn indicator_arc_svg(&self, geom: &PopupPolarGeometry) -> String {
        match self.pointer_pos {
            Some((dx, dy)) => geom.indicator_arc_svg(dx, dy, self.items.len()),
            None => String::new(),
        }
    }

    /// Handles release of the trigger key.
    pub fn on_trigger_release(&mut self) -> SessionOutcome {
        match self.mode {
            MenuMode::Pending => {
                self.mode = MenuMode::Toggle;
                SessionOutcome::StayOpen
            }
            MenuMode::Hold => match self.selected {
                Some(idx) => SessionOutcome::Confirm(idx),
                None => SessionOutcome::Cancel,
            },
            MenuMode::Toggle => SessionOutcome::StayOpen,
        }
    }

    /// Returns whether a repeated hotkey trigger while this session is open
    /// should close the menu.
    ///
    /// In [`MenuMode::Pending`] and [`MenuMode::Hold`], the trigger key is still
    /// held down, so OS or synthetic key repeats (such as `WM_HOTKEY` fired by
    /// `SendInput` repeats on Windows) must be ignored rather than toggling the
    /// menu closed.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub fn should_close_on_hotkey_trigger(&self) -> bool {
        matches!(self.mode, MenuMode::Toggle)
    }

    /// Handles a primary mouse click at `(dx, dy)` relative to center.
    pub fn on_click(&mut self, dx: f32, dy: f32, geom: &PopupPolarGeometry) -> SessionOutcome {
        match geom.sector_at(dx, dy, self.items.len()) {
            Some(idx) => {
                self.selected = Some(idx);
                SessionOutcome::Confirm(idx)
            }
            None => SessionOutcome::Cancel,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::PI;

    use super::*;
    use crate::OverlayController;

    fn sample_items(n: usize) -> Vec<MenuItem> {
        (0..n)
            .map(|i| MenuItem {
                label: format!("Item {i}"),
                subtitle: String::new(),
                icon: Some("star".to_string()),
                action: OverlayAction::Demo(format!("item-{i}")),
            })
            .collect()
    }

    #[test]
    fn center_dead_zone_returns_none() {
        let geom = RadialGeometry::default();
        assert_eq!(geom.sector_at(0.0, 0.0, 4), None);
        assert_eq!(geom.sector_at(20.0, -20.0, 4), None);
        assert_eq!(geom.sector_at(0.0, -44.0, 4), None);
        assert_eq!(geom.sector_at(0.0, -45.0, 4), Some(0));
    }

    #[test]
    fn four_sectors_map_clockwise_from_top() {
        let geom = RadialGeometry::default();
        assert_eq!(geom.sector_at(0.0, -100.0, 4), Some(0));
        assert_eq!(geom.sector_at(100.0, 0.0, 4), Some(1));
        assert_eq!(geom.sector_at(0.0, 100.0, 4), Some(2));
        assert_eq!(geom.sector_at(-100.0, 0.0, 4), Some(3));
    }

    #[test]
    fn hold_mode_confirms_on_release_and_cancels_if_returned_to_center() {
        let geom = PopupPolarGeometry::default();
        let mut s = RadialSession::open(sample_items(4), (500, 500));
        assert_eq!(s.mode, MenuMode::Pending);

        assert!(s.on_pointer_move(100.0, 0.0, &geom));
        assert_eq!(s.mode, MenuMode::Hold);
        assert_eq!(s.selected, Some(1));
        assert_eq!(s.on_trigger_release(), SessionOutcome::Confirm(1));

        let mut s2 = RadialSession::open(sample_items(4), (500, 500));
        assert!(s2.on_pointer_move(100.0, 0.0, &geom));
        assert_eq!(s2.mode, MenuMode::Hold);
        assert!(s2.on_pointer_move(0.0, 0.0, &geom));
        assert_eq!(s2.selected, None);
        assert_eq!(s2.on_trigger_release(), SessionOutcome::Cancel);
    }

    #[test]
    fn toggle_mode_activates_when_released_inside_center() {
        let geom = PopupPolarGeometry::default();
        let mut s = RadialSession::open(sample_items(4), (500, 500));

        assert_eq!(s.on_trigger_release(), SessionOutcome::StayOpen);
        assert_eq!(s.mode, MenuMode::Toggle);

        assert!(s.on_pointer_move(0.0, 100.0, &geom));
        assert_eq!(s.selected, Some(2));
        assert_eq!(s.on_click(0.0, 100.0, &geom), SessionOutcome::Confirm(2));
        assert_eq!(s.on_click(0.0, 0.0, &geom), SessionOutcome::Cancel);
    }

    #[test]
    fn sector_wedge_svg_builds_valid_annular_paths() {
        let geom = RadialGeometry::default();
        let p4 = geom.sector_wedge_svg(0, 4);
        assert!(p4.starts_with("M "));
        assert!(p4.contains(" A 170.00 170.00 0 0 1 "));
        assert!(p4.ends_with(" Z"));

        let p1 = geom.sector_wedge_svg(0, 1);
        assert!(p1.contains(" A 170.00 170.00 0 1 1 "));
        assert!(p1.ends_with(" Z"));

        // Label width stays 92px for sparse wheels and shrinks to prevent overlap on dense wheels.
        assert_eq!(geom.item_label_width(4), 92.0);
        assert!(geom.item_label_width(8) < 85.0);
        assert!(geom.item_label_width(12) >= 44.0);
    }

    #[test]
    fn clamp_window_origin_keeps_wheel_inside_work_area() {
        let (origin, center) = clamp_window_origin((10, 10), 180, 360, (0, 0, 1920, 1080));
        assert_eq!(origin, (0, 0));
        assert_eq!(center, (180, 180));

        let (origin2, center2) = clamp_window_origin((1910, 1070), 180, 360, (0, 0, 1920, 1080));
        assert_eq!(origin2, (1560, 720));
        assert_eq!(center2, (1740, 900));
    }

    #[test]
    fn hotkey_trigger_closes_only_in_toggle_mode() {
        let geom = PopupPolarGeometry::default();
        let mut s = RadialSession::open(sample_items(4), (500, 500));
        assert_eq!(s.mode, MenuMode::Pending);
        assert!(!s.should_close_on_hotkey_trigger());

        s.on_pointer_move(100.0, 0.0, &geom);
        assert_eq!(s.mode, MenuMode::Hold);
        assert!(!s.should_close_on_hotkey_trigger());

        let mut s_toggle = RadialSession::open(sample_items(4), (500, 500));
        assert_eq!(s_toggle.on_trigger_release(), SessionOutcome::StayOpen);
        assert_eq!(s_toggle.mode, MenuMode::Toggle);
        assert!(s_toggle.should_close_on_hotkey_trigger());
    }

    #[test]
    fn from_config_computes_dynamic_geometry_and_dead_zone() {
        let cfg = RadialOverlayConfig {
            center_radius: 64,
            inner_radius: 72,
            outer_radius: 220,
            sector_gap: 10,
        };
        let geom = radial_geometry_from_config(&cfg);
        assert_eq!(geom.center_radius, 64.0);
        assert_eq!(geom.inner_wedge_radius, 72.0);
        assert_eq!(geom.outer_wedge_radius, 220.0);
        assert_eq!(geom.sector_gap, 10.0);
        assert_eq!(geom.item_ring_radius, 146.0);
        assert_eq!(geom.window_size, 220.0 * 2.0 + RADIAL_WINDOW_MARGIN * 2.0);
        assert_eq!(geom.half(), 230.0);

        // Custom center dead-zone radius applies to hit-testing.
        assert_eq!(geom.sector_at(0.0, -64.0, 4), None);
        assert_eq!(geom.sector_at(0.0, -65.0, 4), Some(0));
        assert_eq!(geom.sector_at(64.0, 0.0, 4), None);
        assert_eq!(geom.sector_at(65.0, 0.0, 4), Some(1));
    }

    #[test]
    fn sector_wedge_svg_respects_custom_and_zero_sector_gap() {
        let zero_cfg = RadialOverlayConfig {
            center_radius: 40,
            inner_radius: 50,
            outer_radius: 150,
            sector_gap: 0,
        };
        let wide_cfg = RadialOverlayConfig {
            sector_gap: 16,
            ..zero_cfg
        };
        let g_zero = radial_geometry_from_config(&zero_cfg);
        let g_wide = radial_geometry_from_config(&wide_cfg);

        let p_zero = g_zero.sector_wedge_svg(0, 4);
        let p_wide = g_wide.sector_wedge_svg(0, 4);
        assert!(p_zero.contains(" A 150.00 150.00 0 0 1 "));
        assert!(p_zero.contains(" A 50.00 50.00 0 0 0 "));
        assert_ne!(p_zero, p_wide);

        // With sector_gap == 0 and 4 sectors, sector 0 starts at -45 deg (top-left).
        let half = g_zero.half();
        let expected_ox0 = half + 150.0 * (-PI / 4.0).sin();
        let expected_oy0 = half - 150.0 * (-PI / 4.0).cos();
        let expected_prefix = format!("M {expected_ox0:.2} {expected_oy0:.2} ");
        assert!(
            p_zero.starts_with(&expected_prefix),
            "expected zero-gap path to start with '{expected_prefix}', got '{p_zero}'"
        );
    }

    #[test]
    fn pie_controller_tracks_continuous_pointer_arc_and_hover_changes() {
        let pie_cfg = PieOverlayConfig {
            center_radius: 24,
            orbit_radius: 80,
            item_width: 136,
            item_gap: 10,
        };
        let pie_geom = pie_geometry_from_config(&pie_cfg);
        assert_eq!(pie_geom.center_radius, 24.0);
        assert_eq!(pie_geom.orbit_radius, 80.0);
        assert_eq!(pie_geom.item_width, 136.0);
        assert_eq!(pie_geom.item_height, DEFAULT_PIE_ITEM_HEIGHT);
        assert_eq!(pie_geom.item_gap, 10.0);

        let mut ctrl = OverlayController::new(None);
        ctrl.set_geometry(PopupPolarGeometry::Pie(pie_geom));
        ctrl.session = Some(RadialSession::open(sample_items(4), (400, 300)));

        // Inside center dead-zone -> no arc, no selection change.
        assert!(!ctrl.on_pointer_moved(0.0, -24.0));
        assert!(ctrl.indicator_arc_svg().is_empty());

        // Move north outside dead-zone -> selects sector 0, produces arc.
        assert!(ctrl.on_pointer_moved(0.0, -80.0));
        assert_eq!(ctrl.session.as_ref().unwrap().selected, Some(0));
        let arc_north = ctrl.indicator_arc_svg();
        assert!(arc_north.starts_with("M "));
        assert!(arc_north.contains(" A 22.00 22.00 0 0 1 "));

        // Move slightly east within sector 0 -> selection unchanged (returns false),
        // yet indicator_arc_svg() updates continuously!
        assert!(!ctrl.on_pointer_moved(15.0, -80.0));
        assert_eq!(ctrl.session.as_ref().unwrap().selected, Some(0));
        let arc_slightly_east = ctrl.indicator_arc_svg();
        assert!(!arc_slightly_east.is_empty());
        assert_ne!(arc_north, arc_slightly_east);

        // Move east -> selects sector 1 (returns true).
        assert!(ctrl.on_pointer_moved(80.0, 0.0));
        assert_eq!(ctrl.session.as_ref().unwrap().selected, Some(1));

        // Return inside center -> clears selection and arc.
        assert!(ctrl.on_pointer_moved(0.0, 0.0));
        assert_eq!(ctrl.session.as_ref().unwrap().selected, None);
        assert!(ctrl.indicator_arc_svg().is_empty());
    }
}
