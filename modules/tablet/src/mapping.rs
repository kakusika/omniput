//! Pure pen-to-desktop geometry.
//!
//! A compositor spreads an absolute input device over the bounding box of all
//! displays. [`PenMap`] rewrites `ABS_X`/`ABS_Y` so that, after that spreading,
//! the pen covers exactly the chosen target. It works the same for the virtual
//! pen and the virtual mouse, and needs no compositor setting.

use std::cmp::Ordering;
use std::collections::BTreeSet;

use crate::config::{DisplayRef, Fit, MapTarget};

/// Distance kept from the outer border of the desktop, in logical pixels. The
/// core watches a 1 px strip there to notice the pointer leaving for another
/// PC, which an absolute pen must never do by accident.
const BORDER_CLEARANCE: f64 = 2.0;

/// The outermost reachable positions are the centers of the border pixels, so
/// rounding to device units cannot tip a point over to the next display.
const HALF_PIXEL: f64 = 0.5;

/// Axis-aligned rectangle in logical desktop pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    /// Left to right, then top to bottom.
    fn reading_order(&self, other: &Self) -> Ordering {
        self.x.total_cmp(&other.x).then(self.y.total_cmp(&other.y))
    }

    fn right(&self) -> f64 {
        self.x + self.w
    }

    fn bottom(&self) -> f64 {
        self.y + self.h
    }

    fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }

    /// The nearest point at least `inset` inside every border.
    fn clamp(&self, x: f64, y: f64, inset: f64) -> (f64, f64) {
        (
            x.clamp(self.x + inset, self.right() - inset),
            y.clamp(self.y + inset, self.bottom() - inset),
        )
    }

    fn distance_sq(&self, x: f64, y: f64) -> f64 {
        let (cx, cy) = self.clamp(x, y, HALF_PIXEL);
        (cx - x).powi(2) + (cy - y).powi(2)
    }
}

/// One display of this PC.
#[derive(Debug, Clone, PartialEq)]
pub struct Display {
    pub name: String,
    pub rect: Rect,
}

/// A display of any PC of the group, in the plane all PCs share.
#[derive(Debug, Clone, PartialEq)]
pub struct PlacedDisplay {
    pub pc_name: String,
    pub fingerprint: String,
    pub is_local: bool,
    pub display: Display,
}

/// The displays the pen can go to, and which local one has focus.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Desktop {
    pub pc_name: String,
    displays: Vec<Display>,
    pub focused: Option<String>,
    /// All placed displays of the group, or none without a group.
    placed: Vec<PlacedDisplay>,
    /// PCs that currently accept the pen, by fingerprint.
    reachable: BTreeSet<String>,
}

impl Desktop {
    /// Replaces the displays, ordered left to right, then top to bottom: the
    /// order in which the next/previous actions walk them.
    pub fn set_displays(&mut self, mut displays: Vec<Display>) {
        displays.retain(|d| d.rect.w > 0.0 && d.rect.h > 0.0);
        displays.sort_by(|a, b| a.rect.reading_order(&b.rect));
        self.displays = displays;
    }

    pub fn set_layout(&mut self, mut placed: Vec<PlacedDisplay>) {
        placed.retain(|p| p.display.rect.w > 0.0 && p.display.rect.h > 0.0);
        placed.sort_by(|a, b| a.display.rect.reading_order(&b.display.rect));
        self.placed = placed;
    }

    /// Records whether a PC accepts the pen. Returns `true` if that changed.
    pub fn set_reachable(&mut self, fingerprint: &str, reachable: bool) -> bool {
        if reachable {
            self.reachable.insert(fingerprint.to_string())
        } else {
            self.reachable.remove(fingerprint)
        }
    }

    /// The displays of other PCs that `display` may mean.
    pub fn remote(&self, display: &DisplayRef) -> Option<&PlacedDisplay> {
        let pc = display.pc.as_ref()?;
        self.placed.iter().find(|p| {
            !p.is_local
                && (p.fingerprint == *pc || p.pc_name == *pc)
                && p.display.name == display.name
        })
    }

    pub fn is_reachable(&self, fingerprint: &str) -> bool {
        self.reachable.contains(fingerprint)
    }

    /// Every display the pen can go to right now, in the order the
    /// next/previous actions walk them.
    pub fn walk(&self) -> Vec<DisplayRef> {
        let local = |name: &str| DisplayRef {
            pc: None,
            name: name.to_string(),
        };
        let connected = |name: &str| self.displays.iter().any(|d| d.name == name);
        let placed: Vec<DisplayRef> = self
            .placed
            .iter()
            .filter_map(|p| {
                if p.is_local {
                    connected(&p.display.name).then(|| local(&p.display.name))
                } else {
                    self.is_reachable(&p.fingerprint).then(|| DisplayRef {
                        pc: Some(p.fingerprint.clone()),
                        name: p.display.name.clone(),
                    })
                }
            })
            .collect();
        // Without a group, or before it knows this PC, only local displays count.
        if placed.iter().any(|d| d.pc.is_none()) {
            placed
        } else {
            self.displays.iter().map(|d| local(&d.name)).collect()
        }
    }

    pub fn displays(&self) -> &[Display] {
        &self.displays
    }

    /// The single display `target` stands for. `None` for the whole desktop,
    /// and for a display that is not connected.
    pub fn display_for(&self, target: &MapTarget) -> Option<&Display> {
        let name = match target {
            MapTarget::All => return None,
            MapTarget::Focused => self.focused.as_deref()?,
            MapTarget::Display(d) if self.is_local(d) => d.name.as_str(),
            MapTarget::Display(_) => return None,
        };
        self.displays.iter().find(|d| d.name == name)
    }

    /// Whether `display` names a display of this PC rather than of another one.
    pub fn is_local(&self, display: &DisplayRef) -> bool {
        display.pc.as_ref().is_none_or(|pc| *pc == self.pc_name)
    }

    /// Desktop position of a share of a local display. `None` if there is no
    /// such display.
    pub fn pixel(&self, display: &str, x: f64, y: f64) -> Option<(f64, f64)> {
        let d = self.displays.iter().find(|d| d.name == display)?.rect;
        Some((d.x + x * d.w, d.y + y * d.h))
    }

    /// The same as a share of the bounding box of all local displays.
    pub fn locate(&self, display: &str, x: f64, y: f64) -> Option<(f64, f64)> {
        let (x, y) = self.pixel(display, x, y)?;
        let all = self.bounds()?;
        Some(((x - all.x) / all.w, (y - all.y) / all.h))
    }

    fn bounds(&self) -> Option<Rect> {
        let mut rects = self.displays.iter().map(|d| d.rect);
        let first = rects.next()?;
        Some(rects.fold(first, |a, b| {
            let x = a.x.min(b.x);
            let y = a.y.min(b.y);
            Rect {
                x,
                y,
                w: a.right().max(b.right()) - x,
                h: a.bottom().max(b.bottom()) - y,
            }
        }))
    }
}

/// Range of one evdev axis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Axis {
    pub min: i32,
    pub max: i32,
    /// Units per millimetre; `0` when the device does not report it.
    pub resolution: i32,
}

impl Axis {
    fn span(&self) -> f64 {
        f64::from((self.max - self.min).max(1))
    }

    /// Fraction of the axis at `value`.
    fn fraction(&self, value: i32) -> f64 {
        f64::from(value - self.min) / self.span()
    }

    fn value_at(&self, fraction: f64) -> i32 {
        (f64::from(self.min) + fraction * self.span()).round() as i32
    }
}

/// Width / height of the tablet surface.
fn surface_aspect(x: Axis, y: Axis) -> f64 {
    if x.resolution > 0 && y.resolution > 0 {
        (x.span() / f64::from(x.resolution)) / (y.span() / f64::from(y.resolution))
    } else {
        x.span() / y.span()
    }
}

/// Ready-to-use transform from raw to rewritten axis values.
#[derive(Debug, Clone, PartialEq)]
pub struct PenMap {
    x: Axis,
    y: Axis,
    /// Used part of the tablet surface, as fractions of it.
    active: Rect,
    /// Desktop area the used part covers.
    area: Rect,
    bounds: Rect,
    displays: Vec<Rect>,
}

impl PenMap {
    /// Returns `None` while the displays are unknown; the axes then pass through.
    ///
    /// A target that is not connected falls back to the whole desktop, so the
    /// pen always works.
    pub fn new(x: Axis, y: Axis, desktop: &Desktop, target: &MapTarget, fit: Fit) -> Option<Self> {
        let bounds = desktop.bounds()?;
        let area = desktop.display_for(target).map_or(bounds, |d| d.rect);
        let displays = desktop.displays.iter().map(|d| d.rect).collect();
        Some(Self::over(x, y, area, bounds, displays, fit))
    }

    /// Transform onto a single display of another PC, away from its borders:
    /// the pointer would leave that PC there.
    pub fn onto_display(x: Axis, y: Axis, display: Rect, fit: Fit) -> Self {
        Self::over(x, y, display, display, vec![display], fit)
    }

    fn over(x: Axis, y: Axis, area: Rect, bounds: Rect, displays: Vec<Rect>, fit: Fit) -> Self {
        let active = match fit {
            Fit::Stretch => (1.0, 1.0),
            Fit::Contain => {
                let ratio = (area.w / area.h) / surface_aspect(x, y);
                if ratio >= 1.0 {
                    (1.0, 1.0 / ratio)
                } else {
                    (ratio, 1.0)
                }
            }
        };
        Self {
            x,
            y,
            active: Rect {
                x: (1.0 - active.0) / 2.0,
                y: (1.0 - active.1) / 2.0,
                w: active.0,
                h: active.1,
            },
            area,
            bounds,
            displays,
        }
    }

    pub fn map(&self, raw_x: i32, raw_y: i32) -> (i32, i32) {
        let (x, y) = self.fraction(raw_x, raw_y);
        (self.x.value_at(x), self.y.value_at(y))
    }

    /// The mapped position as fractions of the bounding box of all displays
    /// this map knows.
    pub fn fraction(&self, raw_x: i32, raw_y: i32) -> (f64, f64) {
        let tx = ((self.x.fraction(raw_x) - self.active.x) / self.active.w).clamp(0.0, 1.0);
        let ty = ((self.y.fraction(raw_y) - self.active.y) / self.active.h).clamp(0.0, 1.0);
        let (px, py) = self.keep_on_display(
            self.area.x + HALF_PIXEL + tx * (self.area.w - 1.0),
            self.area.y + HALF_PIXEL + ty * (self.area.h - 1.0),
        );
        (
            (px - self.bounds.x) / self.bounds.w,
            (py - self.bounds.y) / self.bounds.h,
        )
    }

    /// Moves a point off gaps between displays and away from every border that
    /// no other display adjoins.
    fn keep_on_display(&self, x: f64, y: f64) -> (f64, f64) {
        let Some(d) = self
            .displays
            .iter()
            .min_by(|a, b| a.distance_sq(x, y).total_cmp(&b.distance_sq(x, y)))
        else {
            return (x, y);
        };
        let (mut x, mut y) = d.clamp(x, y, HALF_PIXEL);
        let open = |px: f64, py: f64| self.displays.iter().any(|o| o.contains(px, py));
        let (at_x, at_y) = (x, y);
        if !open(d.x - 1.0, at_y) {
            x = x.max(d.x + BORDER_CLEARANCE);
        }
        if !open(d.right(), at_y) {
            x = x.min(d.right() - BORDER_CLEARANCE);
        }
        if !open(at_x, d.y - 1.0) {
            y = y.max(d.y + BORDER_CLEARANCE);
        }
        if !open(at_x, d.bottom()) {
            y = y.min(d.bottom() - BORDER_CLEARANCE);
        }
        (x, y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Wacom Intuos Pro L: 311 x 216 mm at 200 units/mm.
    const X: Axis = Axis {
        min: 0,
        max: 62_200,
        resolution: 200,
    };
    const Y: Axis = Axis {
        min: 0,
        max: 43_200,
        resolution: 200,
    };

    fn display(name: &str, x: f64, y: f64, w: f64, h: f64) -> Display {
        Display {
            name: name.into(),
            rect: Rect { x, y, w, h },
        }
    }

    fn local(name: &str) -> MapTarget {
        MapTarget::Display(DisplayRef {
            pc: None,
            name: name.into(),
        })
    }

    fn two_displays() -> Desktop {
        let mut desktop = Desktop::default();
        desktop.set_displays(vec![
            display("HDMI-A-1", 3840.0, 0.0, 1920.0, 1080.0),
            display("DP-3", 1920.0, 0.0, 1920.0, 1080.0),
        ]);
        desktop
    }

    fn map(desktop: &Desktop, target: MapTarget, fit: Fit) -> PenMap {
        PenMap::new(X, Y, desktop, &target, fit).unwrap()
    }

    /// Where the compositor puts the pointer for a rewritten position.
    fn on_desktop(m: &PenMap, raw: (i32, i32)) -> (f64, f64) {
        let (x, y) = m.map(raw.0, raw.1);
        (
            m.bounds.x + m.x.fraction(x) * m.bounds.w,
            m.bounds.y + m.y.fraction(y) * m.bounds.h,
        )
    }

    #[test]
    fn a_single_display_target_covers_that_display_only() {
        let desktop = two_displays();
        let m = map(&desktop, local("HDMI-A-1"), Fit::Stretch);
        let (x0, y0) = on_desktop(&m, (0, 0));
        let (x1, y1) = on_desktop(&m, (X.max, Y.max));
        // The left border adjoins DP-3, the others are the edge of the desktop.
        assert!((x0 - 3840.5).abs() < 0.1, "{x0}");
        assert!((y0 - 2.0).abs() < 0.1, "{y0}");
        assert!((x1 - 5758.0).abs() < 0.1, "{x1}");
        assert!((y1 - 1078.0).abs() < 0.1, "{y1}");
    }

    #[test]
    fn contain_keeps_a_circle_round() {
        let desktop = two_displays();
        for target in [local("DP-3"), MapTarget::All] {
            let m = map(&desktop, target, Fit::Contain);
            let center = (X.max / 2, Y.max / 2);
            let (cx, cy) = on_desktop(&m, center);
            // The same 20 mm in both directions.
            let (rx, _) = on_desktop(&m, (center.0 + 4000, center.1));
            let (_, ry) = on_desktop(&m, (center.0, center.1 + 4000));
            let ratio = (rx - cx) / (ry - cy);
            assert!((ratio - 1.0).abs() < 0.01, "{ratio}");
        }
    }

    #[test]
    fn stretch_uses_the_whole_surface() {
        let desktop = two_displays();
        let m = map(&desktop, MapTarget::All, Fit::Stretch);
        assert_eq!(m.active.w, 1.0);
        assert_eq!(m.active.h, 1.0);
        let (x, y) = on_desktop(&m, (X.max / 2, Y.max / 2));
        assert!((x - 3840.0).abs() < 1.0 && (y - 540.0).abs() < 1.0);
    }

    #[test]
    fn a_missing_display_falls_back_to_the_whole_desktop() {
        let desktop = two_displays();
        assert_eq!(
            map(&desktop, local("DP-9"), Fit::Contain),
            map(&desktop, MapTarget::All, Fit::Contain)
        );
        assert!(PenMap::new(X, Y, &Desktop::default(), &MapTarget::All, Fit::Contain).is_none());
    }

    #[test]
    fn points_in_a_gap_land_on_the_nearest_display_off_its_border() {
        let mut desktop = Desktop::default();
        desktop.set_displays(vec![
            display("A", 0.0, 0.0, 1000.0, 1000.0),
            display("B", 1000.0, 0.0, 1000.0, 500.0),
        ]);
        let m = map(&desktop, MapTarget::All, Fit::Stretch);
        // Below B there is no display.
        let (x, y) = m.keep_on_display(1500.0, 700.0);
        assert_eq!((x, y), (1500.0, 498.0));
        // A's right border adjoins B only in its upper half.
        assert_eq!(m.keep_on_display(999.0, 200.0), (999.0, 200.0));
        assert_eq!(m.keep_on_display(999.0, 800.0), (998.0, 800.0));
    }

    #[test]
    fn focused_follows_the_reported_display() {
        let mut desktop = two_displays();
        assert!(desktop.display_for(&MapTarget::Focused).is_none());
        desktop.focused = Some("DP-3".into());
        assert_eq!(
            desktop.display_for(&MapTarget::Focused).unwrap().name,
            "DP-3"
        );
        assert_eq!(desktop.displays()[0].name, "DP-3");
    }
}
