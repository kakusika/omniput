//! OS-independent radial menu state machine and polar geometry.
//!
//! Supports hybrid hold-or-toggle interaction:
//! - Opening starts in [`MenuMode::Pending`].
//! - Moving outside the center dead-zone while the trigger key is still held
//!   locks into [`MenuMode::Hold`]; releasing the trigger key then confirms
//!   the hovered sector (or cancels if back inside the center circle).
//! - Releasing the trigger key while still inside the center dead-zone locks
//!   into [`MenuMode::Toggle`]; the menu stays open until the user clicks a
//!   sector (confirm) or clicks the center / cancels.

use std::f32::consts::{PI, TAU};

use crate::config::{OverlayAction, RadialOverlayConfig};

/// Margin in logical pixels around the outer radial wedge ring on each side of
/// the square overlay window (`window_size = outer_radius * 2 + margin * 2`).
pub const RADIAL_WINDOW_MARGIN: f32 = 10.0;

/// Interaction mode of an open radial menu session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuMode {
    /// Opened with trigger held; waiting for pointer to leave center or key to release.
    Pending,
    /// Pointer left center while trigger was held; releasing trigger confirms/cancels.
    Hold,
    /// Trigger was released inside center; stays open until click or explicit cancel.
    Toggle,
}

/// Single selectable item in the radial wheel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuItem {
    pub label: String,
    pub subtitle: String,
    pub action: OverlayAction,
}

/// Geometry of the circular radial menu in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RadialGeometry {
    pub window_size: f32,
    pub center_radius: f32,
    pub inner_wedge_radius: f32,
    pub outer_wedge_radius: f32,
    pub item_ring_radius: f32,
    pub sector_gap: f32,
}

impl Default for RadialGeometry {
    fn default() -> Self {
        Self::from_config(&RadialOverlayConfig::default())
    }
}

impl RadialGeometry {
    /// Builds [`RadialGeometry`] from a validated [`RadialOverlayConfig`].
    pub fn from_config(cfg: &RadialOverlayConfig) -> Self {
        let center_radius = cfg.center_radius as f32;
        let inner_wedge_radius = cfg.inner_radius as f32;
        let outer_wedge_radius = cfg.outer_radius as f32;
        let sector_gap = cfg.sector_gap as f32;
        let item_ring_radius = (inner_wedge_radius + outer_wedge_radius) * 0.5;
        let window_size = outer_wedge_radius * 2.0 + RADIAL_WINDOW_MARGIN * 2.0;
        Self {
            window_size,
            center_radius,
            inner_wedge_radius,
            outer_wedge_radius,
            item_ring_radius,
            sector_gap,
        }
    }

    /// Half of the square window size (center coordinate).
    pub fn half(&self) -> f32 {
        self.window_size * 0.5
    }

    /// Returns the sector index for pointer offset `(dx, dy)` from the center,
    /// or `None` if inside the center dead-zone or `count == 0`.
    ///
    /// Sector 0 is centered at 12 o'clock (top), increasing clockwise.
    pub fn sector_at(&self, dx: f32, dy: f32, count: usize) -> Option<usize> {
        if count == 0 {
            return None;
        }
        let dist_sq = dx * dx + dy * dy;
        if dist_sq <= self.center_radius * self.center_radius {
            return None;
        }
        let sector_angle = TAU / (count as f32);
        let mut angle = dx.atan2(-dy);
        if angle < 0.0 {
            angle += TAU;
        }
        let shifted = (angle + sector_angle * 0.5) % TAU;
        Some(((shifted / sector_angle).floor() as usize) % count)
    }

    /// Center `(x, y)` in logical pixels for item `index` out of `count`.
    pub fn item_center(&self, index: usize, count: usize) -> (f32, f32) {
        let half = self.half();
        if count == 0 {
            return (half, half);
        }
        let angle = (index as f32) * (TAU / (count as f32));
        (
            half + self.item_ring_radius * angle.sin(),
            half - self.item_ring_radius * angle.cos(),
        )
    }

    /// Maximum label box width in logical pixels that fits inside a sector
    /// without overlapping neighboring labels.
    pub fn item_label_width(&self, count: usize) -> f32 {
        let ring_thickness = (self.outer_wedge_radius - self.inner_wedge_radius).max(0.0);
        let max_width = (ring_thickness - 30.0).clamp(56.0, 120.0);
        if count <= 1 {
            return max_width;
        }
        let chord = 2.0 * self.item_ring_radius * (PI / (count as f32)).sin();
        (chord - self.sector_gap - 8.0).clamp(44.0, max_width)
    }

    /// Generates an SVG path string for the annular sector wedge of `index` out of `count`.
    pub fn sector_wedge_svg(&self, index: usize, count: usize) -> String {
        if count == 0 {
            return String::new();
        }
        let half = self.half();
        let r_in = self.inner_wedge_radius;
        let r_out = self.outer_wedge_radius;

        if count == 1 {
            return format!(
                "M {half:.2} {top_out:.2} A {r_out:.2} {r_out:.2} 0 1 1 {half:.2} {bot_out:.2} \
                 A {r_out:.2} {r_out:.2} 0 1 1 {half:.2} {top_out:.2} \
                 M {half:.2} {top_in:.2} A {r_in:.2} {r_in:.2} 0 1 0 {half:.2} {bot_in:.2} \
                 A {r_in:.2} {r_in:.2} 0 1 0 {half:.2} {top_in:.2} Z",
                top_out = half - r_out,
                bot_out = half + r_out,
                top_in = half - r_in,
                bot_in = half + r_in,
            );
        }

        let step = TAU / (count as f32);
        let center_angle = (index as f32) * step;
        // Leave a uniform physical gap between adjacent sectors so wedges and
        // selection strokes never overlap (or zero inset when sector_gap == 0).
        let (gap_out, gap_in) = if self.sector_gap <= 0.0 {
            (0.0, 0.0)
        } else {
            (
                (self.sector_gap / r_out).min(step * 0.15),
                (self.sector_gap / r_in).min(step * 0.25),
            )
        };
        let ao0 = center_angle - (step - gap_out) * 0.5;
        let ao1 = center_angle + (step - gap_out) * 0.5;
        let ai0 = center_angle - (step - gap_in) * 0.5;
        let ai1 = center_angle + (step - gap_in) * 0.5;
        let large_arc_out = usize::from((ao1 - ao0) > PI);
        let large_arc_in = usize::from((ai1 - ai0) > PI);

        let pt = |r: f32, a: f32| -> (f32, f32) { (half + r * a.sin(), half - r * a.cos()) };
        let (ox0, oy0) = pt(r_out, ao0);
        let (ox1, oy1) = pt(r_out, ao1);
        let (ix1, iy1) = pt(r_in, ai1);
        let (ix0, iy0) = pt(r_in, ai0);

        format!(
            "M {ox0:.2} {oy0:.2} A {r_out:.2} {r_out:.2} 0 {large_arc_out} 1 {ox1:.2} {oy1:.2} \
             L {ix1:.2} {iy1:.2} A {r_in:.2} {r_in:.2} 0 {large_arc_in} 0 {ix0:.2} {iy0:.2} Z"
        )
    }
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

/// Outcome produced by a radial menu event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionOutcome {
    /// Keep the menu open.
    StayOpen,
    /// User confirmed the item at the given index.
    Confirm(usize),
    /// User cancelled the menu.
    Cancel,
}

/// State of an active radial menu invocation.
#[derive(Debug, Clone)]
pub struct RadialSession {
    pub mode: MenuMode,
    pub items: Vec<MenuItem>,
    pub selected: Option<usize>,
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub center_screen: (i32, i32),
}

impl RadialSession {
    /// Starts a new radial menu session in [`MenuMode::Pending`].
    pub fn open(items: Vec<MenuItem>, center_screen: (i32, i32)) -> Self {
        Self {
            mode: MenuMode::Pending,
            items,
            selected: None,
            center_screen,
        }
    }

    /// Starts a new radial menu session directly in [`MenuMode::Toggle`]
    /// (used when summoned by a one-shot compositor toggle command).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn open_toggle(items: Vec<MenuItem>, center_screen: (i32, i32)) -> Self {
        Self {
            mode: MenuMode::Toggle,
            items,
            selected: None,
            center_screen,
        }
    }

    /// Updates hovered selection from pointer offset `(dx, dy)` relative to center.
    pub fn on_pointer_move(&mut self, dx: f32, dy: f32, geom: &RadialGeometry) {
        let sector = geom.sector_at(dx, dy, self.items.len());
        self.selected = sector;
        if self.mode == MenuMode::Pending && sector.is_some() {
            self.mode = MenuMode::Hold;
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
    pub fn on_click(&mut self, dx: f32, dy: f32, geom: &RadialGeometry) -> SessionOutcome {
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
    use super::*;

    fn sample_items(n: usize) -> Vec<MenuItem> {
        (0..n)
            .map(|i| MenuItem {
                label: format!("Item {i}"),
                subtitle: String::new(),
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
        let geom = RadialGeometry::default();
        let mut s = RadialSession::open(sample_items(4), (500, 500));
        assert_eq!(s.mode, MenuMode::Pending);

        s.on_pointer_move(100.0, 0.0, &geom);
        assert_eq!(s.mode, MenuMode::Hold);
        assert_eq!(s.selected, Some(1));
        assert_eq!(s.on_trigger_release(), SessionOutcome::Confirm(1));

        let mut s2 = RadialSession::open(sample_items(4), (500, 500));
        s2.on_pointer_move(100.0, 0.0, &geom);
        assert_eq!(s2.mode, MenuMode::Hold);
        s2.on_pointer_move(0.0, 0.0, &geom);
        assert_eq!(s2.selected, None);
        assert_eq!(s2.on_trigger_release(), SessionOutcome::Cancel);
    }

    #[test]
    fn toggle_mode_activates_when_released_inside_center() {
        let geom = RadialGeometry::default();
        let mut s = RadialSession::open(sample_items(4), (500, 500));

        assert_eq!(s.on_trigger_release(), SessionOutcome::StayOpen);
        assert_eq!(s.mode, MenuMode::Toggle);

        s.on_pointer_move(0.0, 100.0, &geom);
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
        let geom = RadialGeometry::default();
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
        let geom = RadialGeometry::from_config(&cfg);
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
        let g_zero = RadialGeometry::from_config(&zero_cfg);
        let g_wide = RadialGeometry::from_config(&wide_cfg);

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
}
