//! Pure multi-monitor confinement geometry, cursor placement and event-driven
//! tracking of the border parts that lead to another PC.

use omniput_backend::{DesktopRect, Edge, EdgeGate, EdgeHit, arrival_point};

/// Logical/physical monitor rectangle in Windows virtual-screen coordinates
/// (`left <= x < right`, `top <= y < bottom`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorRect {
    pub id: u32,
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub is_primary: bool,
}

impl MonitorRect {
    /// Width in pixels (`>= 0`).
    #[must_use]
    pub const fn width(self) -> i32 {
        let w = self.right - self.left;
        if w > 0 { w } else { 0 }
    }

    /// Height in pixels (`>= 0`).
    #[must_use]
    pub const fn height(self) -> i32 {
        let h = self.bottom - self.top;
        if h > 0 { h } else { 0 }
    }

    /// The monitor as a display rectangle.
    #[must_use]
    pub const fn rect(self) -> DesktopRect {
        DesktopRect {
            x: self.left,
            y: self.top,
            width: self.width(),
            height: self.height(),
        }
    }

    /// Returns `true` if the monitor has non-empty dimensions.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        self.right > self.left && self.bottom > self.top
    }

    /// Returns `true` if `(x, y)` lies inside this monitor's bounds.
    #[must_use]
    pub const fn contains(self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    /// Clamps `(x, y)` to the nearest valid pixel inside this monitor.
    #[must_use]
    pub const fn clamp_point(self, x: i32, y: i32) -> (i32, i32) {
        let cx = if x < self.left {
            self.left
        } else if x >= self.right {
            self.right - 1
        } else {
            x
        };
        let cy = if y < self.top {
            self.top
        } else if y >= self.bottom {
            self.bottom - 1
        } else {
            y
        };
        (cx, cy)
    }
}

/// Finds the monitor index containing `(x, y)`, or the nearest valid monitor
/// if `(x, y)` overshot past the desktop boundary before OS clamping.
#[must_use]
pub fn find_monitor_for_point(monitors: &[MonitorRect], x: i32, y: i32) -> Option<usize> {
    if let Some(idx) = monitors
        .iter()
        .position(|&m| m.is_valid() && m.contains(x, y))
    {
        return Some(idx);
    }

    let mut best: Option<(usize, i64)> = None;
    for (idx, &m) in monitors.iter().enumerate() {
        if !m.is_valid() {
            continue;
        }
        let (cx, cy) = m.clamp_point(x, y);
        let dx = i64::from(x) - i64::from(cx);
        let dy = i64::from(y) - i64::from(cy);
        let dist2 = dx * dx + dy * dy;
        if best.is_none_or(|(_, best_d)| dist2 < best_d) {
            best = Some((idx, dist2));
        }
    }
    best.map(|(idx, _)| idx)
}

/// Computes a parked cursor origin `(cx, cy)` inside a valid monitor (or
/// `(cursor_x, cursor_y)` if `monitors` is empty).
#[must_use]
pub fn confinement_origin(monitors: &[MonitorRect], cursor_x: i32, cursor_y: i32) -> (i32, i32) {
    let Some(idx) = find_monitor_for_point(monitors, cursor_x, cursor_y) else {
        return (cursor_x, cursor_y);
    };
    monitors[idx].clamp_point(cursor_x, cursor_y)
}

/// Computes the center pixel `(monitor_id, (x, y))` of the monitor containing
/// `(cursor_x, cursor_y)` (or the nearest valid monitor if outside all bounds).
#[must_use]
pub fn monitor_center_for_point(
    monitors: &[MonitorRect],
    cursor_x: i32,
    cursor_y: i32,
) -> Option<(u32, (i32, i32))> {
    let idx = find_monitor_for_point(monitors, cursor_x, cursor_y)?;
    let m = monitors[idx];
    let cx = m.left + m.width() / 2;
    let cy = m.top + m.height() / 2;
    Some((m.id, m.clamp_point(cx, cy)))
}

/// Computes the center pixel `(monitor_id, (x, y))` of the monitor containing
/// `cursor_pos` when available, falling back to the primary (or first valid)
/// monitor.
#[must_use]
pub fn center_placement_point(
    monitors: &[MonitorRect],
    cursor_pos: Option<(i32, i32)>,
) -> Option<(u32, (i32, i32))> {
    if let Some((cx, cy)) = cursor_pos
        && let Some(pt) = monitor_center_for_point(monitors, cx, cy)
    {
        return Some(pt);
    }
    let m = monitors
        .iter()
        .copied()
        .find(|m| m.is_valid() && m.is_primary)
        .or_else(|| monitors.iter().copied().find(|m| m.is_valid()))?;
    let cx = m.left + m.width() / 2;
    let cy = m.top + m.height() / 2;
    Some((m.id, m.clamp_point(cx, cy)))
}

/// Where the pointer is put when it comes in through `edge` at `(x, y)`.
#[must_use]
pub fn arrival_on_monitors(
    monitors: &[MonitorRect],
    edge: Edge,
    x: i32,
    y: i32,
) -> Option<(i32, i32)> {
    arrival_point(monitors.iter().map(|m| m.rect()), edge, x, y)
}

/// Stateful edge-entry detector over `WH_MOUSE_LL` pointer coordinates.
#[derive(Debug, Default)]
pub struct EdgeTracker {
    gates: Vec<EdgeGate>,
    /// Gate the pointer is resting on, already reported.
    active_gate: Option<EdgeGate>,
    last_hit: Option<EdgeHit>,
    expected_placement: Option<(i32, i32)>,
}

impl EdgeTracker {
    /// Creates a new edge tracker.
    #[must_use]
    pub fn new() -> Self {
        Self {
            gates: Vec::new(),
            active_gate: None,
            last_hit: None,
            expected_placement: None,
        }
    }

    /// Replaces the set of monitored gates.
    pub fn set_gates(&mut self, gates: &[EdgeGate]) {
        self.gates.clear();
        self.gates.extend_from_slice(gates);
        self.active_gate = self.active_gate.filter(|g| gates.contains(g));
    }

    /// Returns the most recent [`EdgeHit`] that triggered an edge entry, if any.
    #[must_use]
    pub fn last_hit(&self) -> Option<EdgeHit> {
        self.last_hit
    }

    /// Takes and clears the most recent [`EdgeHit`].
    pub fn take_last_hit(&mut self) -> Option<EdgeHit> {
        self.last_hit.take()
    }

    /// Clears any pending [`EdgeHit`] before a non-edge-initiated grab.
    pub fn clear_last_hit(&mut self) {
        self.last_hit = None;
    }

    /// Resets active-edge state on grab release and optionally records the
    /// exact coordinate placed by `SetCursorPos` so a hook move reporting that
    /// exact placement is ignored once without suppressing subsequent edge hits.
    pub fn reset_for_release(&mut self, placed_pos: Option<(i32, i32)>) {
        self.active_gate = None;
        self.expected_placement = placed_pos;
    }

    /// Prepares edge tracking when entering remote-controlled mode.
    pub fn enter_controlled(&mut self) {
        self.active_gate = None;
        self.last_hit = None;
        self.expected_placement = None;
    }

    /// Transitions edge tracking back to local control without arming any
    /// time-based cooldown or latch-until-leave.
    pub fn exit_controlled(&mut self) {
        self.last_hit = None;
        self.expected_placement = None;
    }

    /// Evaluates a pointer position `(x, y)` against `monitors`, returning an
    /// [`EdgeHit`] when it comes to a monitored gate.
    pub fn on_pointer_move(&mut self, monitors: &[MonitorRect], x: i32, y: i32) -> Option<EdgeHit> {
        if let Some((px, py)) = self.expected_placement.take()
            && x == px
            && y == py
        {
            return None;
        }

        // The hook reports positions beyond the border before the OS clamps them.
        let border = find_monitor_for_point(monitors, x, y)
            .map(|idx| monitors[idx].clamp_point(x, y))
            .and_then(|(x, y)| {
                let gate = self.gates.iter().copied().find(|g| g.contains(x, y))?;
                Some((gate, x, y))
            });
        let Some((gate, x, y)) = border else {
            self.active_gate = None;
            return None;
        };
        if self.active_gate == Some(gate) {
            // Still resting on or sliding along the same gate.
            return None;
        }
        self.active_gate = Some(gate);
        let hit = EdgeHit {
            edge: gate.edge,
            x,
            y,
        };
        self.last_hit = Some(hit);
        Some(hit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dual_monitors() -> [MonitorRect; 2] {
        [
            MonitorRect {
                id: 1,
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
                is_primary: true,
            },
            MonitorRect {
                id: 2,
                left: 1920,
                top: 0,
                right: 4480,
                bottom: 1440,
                is_primary: false,
            },
        ]
    }

    /// The right border of monitor 2, and its left border below monitor 1.
    const GATES: [EdgeGate; 2] = [
        EdgeGate {
            edge: Edge::Right,
            x: 4479,
            y: 0,
            length: 1440,
        },
        EdgeGate {
            edge: Edge::Left,
            x: 1920,
            y: 1080,
            length: 360,
        },
    ];

    fn tracker() -> EdgeTracker {
        let mut tracker = EdgeTracker::new();
        tracker.set_gates(&GATES);
        tracker
    }

    #[test]
    fn a_gate_is_reported_once_per_visit_even_when_overshot() {
        let mons = dual_monitors();
        let mut tracker = tracker();
        let hit = |x, y| {
            Some(EdgeHit {
                edge: Edge::Right,
                x,
                y,
            })
        };
        assert_eq!(tracker.on_pointer_move(&mons, 500, 500), None);
        assert_eq!(tracker.on_pointer_move(&mons, 4485, 720), hit(4479, 720));
        assert_eq!(tracker.on_pointer_move(&mons, 4479, 730), None);
        assert_eq!(tracker.on_pointer_move(&mons, 4400, 730), None);
        assert_eq!(tracker.on_pointer_move(&mons, 4479, 730), hit(4479, 730));
    }

    #[test]
    fn only_the_part_that_leads_elsewhere_reacts() {
        let mons = dual_monitors();
        let mut tracker = tracker();
        // Between the monitors, and on borders without a gate.
        for (x, y) in [(1920, 500), (0, 500), (2500, 0), (2500, 1439)] {
            assert_eq!(tracker.on_pointer_move(&mons, x, y), None, "({x}, {y})");
        }
        let hit = tracker.on_pointer_move(&mons, 1920, 1200).unwrap();
        assert_eq!((hit.edge, hit.x, hit.y), (Edge::Left, 1920, 1200));
    }

    #[test]
    fn leaving_again_right_after_a_placement_works_without_a_cooldown() {
        let mons = dual_monitors();
        let mut tracker = tracker();
        let hit = tracker.on_pointer_move(&mons, 4479, 720).unwrap();
        let placed = arrival_on_monitors(&mons, hit.edge, hit.x, hit.y).unwrap();
        assert_eq!(placed, (4471, 720));

        // The move reported for the placement itself is ignored.
        tracker.reset_for_release(Some(placed));
        assert_eq!(tracker.on_pointer_move(&mons, placed.0, placed.1), None);
        assert!(tracker.on_pointer_move(&mons, 4479, 720).is_some());

        // Without such a report the first real move still counts.
        tracker.reset_for_release(Some(placed));
        assert!(tracker.on_pointer_move(&mons, 4479, 720).is_some());

        // The same holds when another PC takes control.
        tracker.enter_controlled();
        assert_eq!(tracker.on_pointer_move(&mons, placed.0, placed.1), None);
        assert!(tracker.on_pointer_move(&mons, 4479, 720).is_some());
        tracker.exit_controlled();
        assert_eq!(tracker.on_pointer_move(&mons, 4000, 720), None);
        assert!(tracker.on_pointer_move(&mons, 4479, 720).is_some());
    }

    #[test]
    fn confinement_origin_clamps_to_valid_monitor_pixel() {
        let mons = dual_monitors();
        assert_eq!(confinement_origin(&mons, 5000, 720), (4479, 720));
        assert_eq!(confinement_origin(&mons, -10, -5), (0, 0));
    }

    #[test]
    fn monitor_center_resolves_multi_monitor_and_negative_layouts() {
        let mons = [
            MonitorRect {
                id: 10,
                left: -1920,
                top: 0,
                right: 0,
                bottom: 1080,
                is_primary: false,
            },
            MonitorRect {
                id: 20,
                left: 0,
                top: 0,
                right: 2560,
                bottom: 1440,
                is_primary: true,
            },
        ];

        assert_eq!(
            monitor_center_for_point(&mons, -100, 500),
            Some((10, (-960, 540)))
        );
        assert_eq!(
            monitor_center_for_point(&mons, 2559, 1439),
            Some((20, (1280, 720)))
        );
        // Overshoot past outer right edge resolves to nearest monitor (id=20).
        assert_eq!(
            monitor_center_for_point(&mons, 3000, 700),
            Some((20, (1280, 720)))
        );
        assert_eq!(monitor_center_for_point(&[], 0, 0), None);
    }

    #[test]
    fn center_placement_prefers_current_monitor_and_falls_back_to_primary() {
        let mons = dual_monitors();
        // Cursor on secondary monitor -> centers on secondary monitor.
        assert_eq!(
            center_placement_point(&mons, Some((2500, 100))),
            Some((2, (3200, 720)))
        );
        // No cursor position -> centers on primary monitor.
        assert_eq!(center_placement_point(&mons, None), Some((1, (960, 540))));
        // Empty monitor list -> None.
        assert_eq!(center_placement_point(&[], None), None);
    }
}
