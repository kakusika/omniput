//! Display borders through which the pointer passes to another PC.
//!
//! All coordinates are those of this PC's own desktop, as its pointer uses
//! them, so a point means the same to the core, to both backends and, sent over
//! the network, to the PC on the other side.

use crate::Edge;

/// Distance from the crossed border at which the pointer is put down, so that
/// it does not sit on the border it would immediately leave through again.
const INWARD_PX: i32 = 8;

/// Distance kept from the other borders of the display.
const CLEARANCE_PX: i32 = 2;

/// One display of this PC; right and bottom are exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesktopRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl DesktopRect {
    /// The pixel of this display closest to `(x, y)`.
    #[must_use]
    pub fn clamp(&self, x: i32, y: i32) -> (i32, i32) {
        (
            x.clamp(self.x, self.x + self.width.max(1) - 1),
            y.clamp(self.y, self.y + self.height.max(1) - 1),
        )
    }
}

/// A run of border pixels that leads to another PC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EdgeGate {
    /// Border of the display the pixels belong to.
    pub edge: Edge,
    /// First pixel: the topmost for a left or right border, the leftmost for a
    /// top or bottom one.
    pub x: i32,
    pub y: i32,
    /// Number of pixels.
    pub length: i32,
}

impl EdgeGate {
    /// The pixels of `display`'s `edge` from `start` to `end` (exclusive): y
    /// for a left or right border, x for a top or bottom one.
    #[must_use]
    pub const fn along(display: DesktopRect, edge: Edge, start: i32, end: i32) -> Self {
        let (x, y) = match edge {
            Edge::Left => (display.x, start),
            Edge::Right => (display.x + display.width - 1, start),
            Edge::Top => (start, display.y),
            Edge::Bottom => (start, display.y + display.height - 1),
        };
        Self {
            edge,
            x,
            y,
            length: end - start,
        }
    }

    /// All pixels of `display`'s `edge`.
    #[must_use]
    pub const fn whole(display: DesktopRect, edge: Edge) -> Self {
        let (start, end) = match edge {
            Edge::Left | Edge::Right => (display.y, display.y + display.height),
            Edge::Top | Edge::Bottom => (display.x, display.x + display.width),
        };
        Self::along(display, edge, start, end)
    }

    /// Whether the border pixel `(x, y)` belongs to this gate.
    #[must_use]
    pub const fn contains(&self, x: i32, y: i32) -> bool {
        match self.edge {
            Edge::Left | Edge::Right => x == self.x && y >= self.y && y < self.y + self.length,
            Edge::Top | Edge::Bottom => y == self.y && x >= self.x && x < self.x + self.length,
        }
    }

    /// Width and height of the gate as a rectangle one pixel thick.
    #[must_use]
    pub const fn size(&self) -> (i32, i32) {
        match self.edge {
            Edge::Left | Edge::Right => (1, self.length),
            Edge::Top | Edge::Bottom => (self.length, 1),
        }
    }
}

/// Where to put the pointer when it arrives through `edge` at `(x, y)`: a few
/// pixels inside the display, clear of all its borders. `None` without displays.
#[must_use]
pub fn arrival_point(
    displays: impl IntoIterator<Item = DesktopRect>,
    edge: Edge,
    x: i32,
    y: i32,
) -> Option<(i32, i32)> {
    let distance = |d: &DesktopRect| {
        let (cx, cy) = d.clamp(x, y);
        let (dx, dy) = (i64::from(x) - i64::from(cx), i64::from(y) - i64::from(cy));
        // Points come from other PCs and may be anything.
        dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy))
    };
    let d = displays
        .into_iter()
        .filter(|d| d.width > 0 && d.height > 0)
        .min_by_key(distance)?;
    let (x, y) = match edge {
        Edge::Left => (d.x + INWARD_PX, y),
        Edge::Right => (d.x + d.width - 1 - INWARD_PX, y),
        Edge::Top => (x, d.y + INWARD_PX),
        Edge::Bottom => (x, d.y + d.height - 1 - INWARD_PX),
    };
    let inside = |v: i32, start: i32, length: i32| {
        let margin = CLEARANCE_PX.min((length - 1) / 2);
        v.clamp(start + margin, start + length - 1 - margin)
    };
    Some((inside(x, d.x, d.width), inside(y, d.y, d.height)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEFT: DesktopRect = DesktopRect {
        x: 1920,
        y: 0,
        width: 1920,
        height: 1080,
    };
    const RIGHT: DesktopRect = DesktopRect {
        x: 3840,
        y: -200,
        width: 2560,
        height: 1440,
    };

    #[test]
    fn arrival_is_inside_the_display_that_was_entered() {
        let at = |edge, x, y| arrival_point([LEFT, RIGHT], edge, x, y).unwrap();
        assert_eq!(at(Edge::Left, 1920, 500), (1928, 500));
        assert_eq!(at(Edge::Right, 6399, 1100), (6391, 1100));
        assert_eq!(at(Edge::Top, 4000, -200), (4000, -192));
        assert_eq!(at(Edge::Bottom, 2000, 1079), (2000, 1071));
        assert_eq!(arrival_point([], Edge::Left, 0, 0), None);
    }

    #[test]
    fn arrival_never_touches_a_border() {
        for d in [
            LEFT,
            RIGHT,
            DesktopRect {
                x: -5,
                y: 7,
                width: 5,
                height: 3,
            },
        ] {
            for edge in [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
                for (x, y) in [
                    (d.x, d.y),
                    (d.x + d.width - 1, d.y + d.height - 1),
                    (i32::MIN, i32::MAX),
                ] {
                    let (px, py) = arrival_point([d], edge, x, y).unwrap();
                    assert!(px > d.x && px < d.x + d.width - 1, "{px} in {d:?}");
                    assert!(py > d.y && py < d.y + d.height - 1, "{py} in {d:?}");
                }
            }
        }
    }

    #[test]
    fn a_gate_contains_exactly_its_pixels() {
        let gate = EdgeGate::along(LEFT, Edge::Right, 100, 150);
        assert!(gate.contains(3839, 100) && gate.contains(3839, 149));
        assert!(!gate.contains(3839, 99) && !gate.contains(3839, 150));
        assert!(!gate.contains(3838, 120));
        assert_eq!(gate.size(), (1, 50));
    }
}
