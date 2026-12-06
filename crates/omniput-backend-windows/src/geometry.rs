//! Pure multi-monitor outer-edge detection, confinement geometry, inward
//! nudge calculation, and event-driven edge tracking.

use omniput_backend::{Edge, EdgeHit};

/// Inward physical pixel offset used when placing the cursor on controlled
/// entry (`SetCursorPos`) so it starts strictly off every outer edge.
pub const DEFAULT_ENTRY_NUDGE_PX: i32 = 8;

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

/// Returns `true` if `edge` of `monitors[idx]` at `(x, y)` lies on the outer
/// desktop perimeter (no other monitor abuts that point on the outside).
#[must_use]
pub fn is_outer_edge_at(monitors: &[MonitorRect], idx: usize, edge: Edge, x: i32, y: i32) -> bool {
    let Some(&cur) = monitors.get(idx) else {
        return false;
    };
    if !cur.is_valid() {
        return false;
    }

    let (clamped_x, clamped_y) = cur.clamp_point(x, y);
    let (probe_x, probe_y) = match edge {
        Edge::Left => (cur.left.saturating_sub(1), clamped_y),
        Edge::Right => (cur.right, clamped_y),
        Edge::Top => (clamped_x, cur.top.saturating_sub(1)),
        Edge::Bottom => (clamped_x, cur.bottom),
    };

    !monitors.iter().enumerate().any(|(other_idx, &other)| {
        other_idx != idx && other.is_valid() && other.contains(probe_x, probe_y)
    })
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

/// Computes normalized `[0.0, 1.0]` position along `edge` of `monitor`.
#[must_use]
pub fn edge_position_ratio(monitor: MonitorRect, edge: Edge, x: i32, y: i32) -> f64 {
    let (offset, span) = match edge {
        Edge::Left | Edge::Right => (y - monitor.top, monitor.height()),
        Edge::Top | Edge::Bottom => (x - monitor.left, monitor.width()),
    };
    if span <= 1 {
        return 0.5;
    }
    (f64::from(offset) / f64::from(span - 1)).clamp(0.0, 1.0)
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

/// Computes an inward cursor position nudged `nudge_px` pixels away from the
/// triggered `hit.edge` inside the monitor matching `hit.output_id`.
#[must_use]
pub fn inward_nudge_point(
    monitors: &[MonitorRect],
    hit: EdgeHit,
    nudge_px: i32,
) -> Option<(i32, i32)> {
    let m = monitors
        .iter()
        .copied()
        .find(|m| m.is_valid() && m.id == hit.output_id)?;
    Some(inward_nudge_on_monitor(m, hit.edge, hit.position, nudge_px))
}

/// Computes an outer-edge entry placement point `(monitor_id, (x, y))` nudged
/// inward off `edge` at normalized `position` (`[0.0, 1.0]`) across `monitors`
/// (physical coordinates for `SetCursorPos`) using per-segment outer-edge
/// mapping.
#[must_use]
pub fn edge_placement_point(
    monitors: &[MonitorRect],
    edge: Edge,
    position: f64,
) -> Option<(u32, (i32, i32))> {
    per_segment_edge_placement(monitors, edge, position, DEFAULT_ENTRY_NUDGE_PX)
}

/// Computes an inward-nudged return point `(monitor_id, (x, y))` for `edge` at
/// normalized `position` (`[0.0, 1.0]`), preferring `preferred_monitor_id` if
/// present and valid.
#[must_use]
pub fn inward_nudge_for_edge(
    monitors: &[MonitorRect],
    edge: Edge,
    position: f64,
    preferred_monitor_id: Option<u32>,
    nudge_px: i32,
) -> Option<(u32, (i32, i32))> {
    if let Some(m) = preferred_monitor_id.and_then(|id| {
        monitors
            .iter()
            .copied()
            .find(|m| m.is_valid() && m.id == id)
    }) {
        return Some((m.id, inward_nudge_on_monitor(m, edge, position, nudge_px)));
    }
    per_segment_edge_placement(monitors, edge, position, nudge_px)
}

fn per_segment_edge_placement(
    monitors: &[MonitorRect],
    edge: Edge,
    position: f64,
    nudge_px: i32,
) -> Option<(u32, (i32, i32))> {
    let valid: Vec<MonitorRect> = monitors.iter().copied().filter(|m| m.is_valid()).collect();
    if valid.is_empty() {
        return None;
    }

    let is_horizontal_edge = matches!(edge, Edge::Top | Edge::Bottom);
    let is_far_side = matches!(edge, Edge::Right | Edge::Bottom);
    let perp_interval = |m: MonitorRect| {
        if is_horizontal_edge {
            (m.left, m.right)
        } else {
            (m.top, m.bottom)
        }
    };
    let outer_coord = |m: MonitorRect| match edge {
        Edge::Left => m.left,
        Edge::Right => m.right,
        Edge::Top => m.top,
        Edge::Bottom => m.bottom,
    };

    // Collect every monitor whose `edge` has at least one exposed outer segment.
    let exposed: Vec<(MonitorRect, i32, i32)> = valid
        .iter()
        .enumerate()
        .flat_map(|(idx, &m)| exposed_edge_segments(&valid, idx, m, edge))
        .collect();

    if exposed.is_empty() {
        let fallback = if is_far_side {
            valid
                .into_iter()
                .max_by_key(|&m| (outer_coord(m), m.is_primary))
        } else {
            valid
                .into_iter()
                .min_by_key(|&m| (outer_coord(m), !m.is_primary))
        }?;
        return Some((
            fallback.id,
            inward_nudge_on_monitor(fallback, edge, position, nudge_px),
        ));
    }

    let extreme = if is_far_side {
        exposed.iter().map(|&(m, _, _)| outer_coord(m)).max()
    } else {
        exposed.iter().map(|&(m, _, _)| outer_coord(m)).min()
    }?;

    let mut segs: Vec<(MonitorRect, i32, i32)> = exposed
        .into_iter()
        .filter(|&(m, _, _)| outer_coord(m) == extreme)
        .collect();
    segs.sort_by_key(|&(_, s, e)| (s, e));

    let seg_start = segs[0].1;
    let mut seg_end = segs[0].2;
    for &(_, s, e) in &segs[1..] {
        if s <= seg_end + 1 {
            seg_end = seg_end.max(e);
        } else {
            break;
        }
    }

    let pos = if position.is_finite() {
        position.clamp(0.0, 1.0)
    } else {
        0.5
    };
    let span = (seg_end - seg_start).max(1);
    let margin_along = axis_clearance_margin(span);
    let min_along = seg_start + margin_along;
    let max_along = (seg_end - 1 - margin_along).max(min_along);
    let along = (seg_start + (pos * f64::from((span - 1).max(0))).round() as i32)
        .clamp(min_along, max_along);

    let target = segs
        .iter()
        .find(|&&(_, s, e)| along >= s && along < e)
        .map(|&(m, _, _)| m)
        .or_else(|| {
            segs.iter()
                .find(|&&(m, _, _)| {
                    let (s, e) = perp_interval(m);
                    along >= s && along < e
                })
                .map(|&(m, _, _)| m)
        })
        .unwrap_or(segs[0].0);

    let local_pos = {
        let (ms, me) = perp_interval(target);
        let m_span = (me - ms).max(1);
        if m_span <= 1 {
            0.5
        } else {
            (f64::from(along - ms) / f64::from(m_span - 1)).clamp(0.0, 1.0)
        }
    };
    let (mut nx, mut ny) = inward_nudge_on_monitor(target, edge, local_pos, nudge_px);
    if is_horizontal_edge {
        nx = target.clamp_point(along, ny).0;
    } else {
        ny = target.clamp_point(nx, along).1;
    }
    Some((target.id, target.clamp_point(nx, ny)))
}

fn exposed_edge_segments(
    monitors: &[MonitorRect],
    idx: usize,
    cur: MonitorRect,
    edge: Edge,
) -> Vec<(MonitorRect, i32, i32)> {
    let (start, end, probe_fixed) = match edge {
        Edge::Left => (cur.top, cur.bottom, cur.left.saturating_sub(1)),
        Edge::Right => (cur.top, cur.bottom, cur.right),
        Edge::Top => (cur.left, cur.right, cur.top.saturating_sub(1)),
        Edge::Bottom => (cur.left, cur.right, cur.bottom),
    };
    let mut covered: Vec<(i32, i32)> = monitors
        .iter()
        .enumerate()
        .filter_map(|(other_idx, &other)| {
            if other_idx == idx || !other.is_valid() {
                return None;
            }
            match edge {
                Edge::Left | Edge::Right => {
                    if probe_fixed >= other.left && probe_fixed < other.right {
                        let s = other.top.max(start);
                        let e = other.bottom.min(end);
                        (s < e).then_some((s, e))
                    } else {
                        None
                    }
                }
                Edge::Top | Edge::Bottom => {
                    if probe_fixed >= other.top && probe_fixed < other.bottom {
                        let s = other.left.max(start);
                        let e = other.right.min(end);
                        (s < e).then_some((s, e))
                    } else {
                        None
                    }
                }
            }
        })
        .collect();
    covered.sort_unstable();

    let mut out = Vec::new();
    let mut cursor = start;
    for (cs, ce) in covered {
        if cs > cursor {
            out.push((cur, cursor, cs));
        }
        cursor = cursor.max(ce);
    }
    if cursor < end {
        out.push((cur, cursor, end));
    }
    out
}

fn axis_clearance_margin(span: i32) -> i32 {
    if span >= 5 {
        2
    } else if span >= 3 {
        1
    } else {
        0
    }
}

fn inward_nudge_on_monitor(m: MonitorRect, edge: Edge, position: f64, nudge_px: i32) -> (i32, i32) {
    let w = m.width();
    let h = m.height();
    let pos = if position.is_finite() {
        position.clamp(0.0, 1.0)
    } else {
        0.5
    };
    let margin_x = axis_clearance_margin(w);
    let margin_y = axis_clearance_margin(h);
    let max_inward_x = ((w - 1) / 2).max(margin_x);
    let max_inward_y = ((h - 1) / 2).max(margin_y);
    let nudge_x = nudge_px.max(margin_x).min(max_inward_x);
    let nudge_y = nudge_px.max(margin_y).min(max_inward_y);

    let min_along_x = m.left + margin_x;
    let max_along_x = (m.right - 1 - margin_x).max(min_along_x);
    let min_along_y = m.top + margin_y;
    let max_along_y = (m.bottom - 1 - margin_y).max(min_along_y);

    let px_along_x =
        (m.left + (pos * f64::from((w - 1).max(0))).round() as i32).clamp(min_along_x, max_along_x);
    let px_along_y =
        (m.top + (pos * f64::from((h - 1).max(0))).round() as i32).clamp(min_along_y, max_along_y);

    let (nx, ny) = match edge {
        Edge::Left => (
            (m.left + nudge_x).clamp(min_along_x, max_along_x),
            px_along_y,
        ),
        Edge::Right => (
            (m.right - 1 - nudge_x).clamp(min_along_x, max_along_x),
            px_along_y,
        ),
        Edge::Top => (
            px_along_x,
            (m.top + nudge_y).clamp(min_along_y, max_along_y),
        ),
        Edge::Bottom => (
            px_along_x,
            (m.bottom - 1 - nudge_y).clamp(min_along_y, max_along_y),
        ),
    };
    m.clamp_point(nx, ny)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EdgeKey {
    monitor_id: u32,
    edge: Edge,
}

/// Stateful edge-entry detector over `WH_MOUSE_LL` pointer coordinates.
#[derive(Debug, Default)]
pub struct EdgeTracker {
    monitored_edges: Vec<Edge>,
    active_edge: Option<EdgeKey>,
    last_hit: Option<EdgeHit>,
    expected_placement: Option<(i32, i32)>,
}

impl EdgeTracker {
    /// Creates a new edge tracker.
    #[must_use]
    pub fn new() -> Self {
        Self {
            monitored_edges: Vec::with_capacity(4),
            active_edge: None,
            last_hit: None,
            expected_placement: None,
        }
    }

    /// Replaces the set of monitored edges without reallocating.
    pub fn set_monitored_edges(&mut self, edges: &[Edge]) {
        self.monitored_edges.clear();
        for &edge in edges {
            if !self.monitored_edges.contains(&edge) {
                self.monitored_edges.push(edge);
            }
        }
        if let Some(active) = self.active_edge
            && !self.monitored_edges.contains(&active.edge)
        {
            self.active_edge = None;
        }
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
        self.active_edge = None;
        self.expected_placement = placed_pos;
    }

    /// Prepares edge tracking when entering remote-controlled mode.
    pub fn enter_controlled(&mut self) {
        self.active_edge = None;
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
    /// [`EdgeHit`] on entry into a monitored outer edge.
    pub fn on_pointer_move(&mut self, monitors: &[MonitorRect], x: i32, y: i32) -> Option<EdgeHit> {
        if let Some((px, py)) = self.expected_placement.take()
            && x == px
            && y == py
        {
            return None;
        }

        if self.monitored_edges.is_empty() {
            self.active_edge = None;
            return None;
        }

        let Some(m_idx) = find_monitor_for_point(monitors, x, y) else {
            self.active_edge = None;
            return None;
        };
        let m = monitors[m_idx];

        let candidate = self.pick_edge_at(monitors, m_idx, m, x, y);

        if let Some(prev) = self.active_edge {
            if candidate == Some(prev) {
                // Still resting/sliding along the same edge; do not spam hits.
                return None;
            }
            self.active_edge = None;
        }

        let edge_key = candidate?;
        self.active_edge = Some(edge_key);

        let hit = EdgeHit {
            edge: edge_key.edge,
            position: edge_position_ratio(m, edge_key.edge, x, y),
            output_id: m.id,
        };
        self.last_hit = Some(hit);
        Some(hit)
    }

    fn pick_edge_at(
        &self,
        monitors: &[MonitorRect],
        m_idx: usize,
        m: MonitorRect,
        x: i32,
        y: i32,
    ) -> Option<EdgeKey> {
        let checks = [
            (Edge::Left, x <= m.left),
            (Edge::Right, x >= m.right - 1),
            (Edge::Top, y <= m.top),
            (Edge::Bottom, y >= m.bottom - 1),
        ];

        for (edge, touching) in checks {
            if touching
                && self.monitored_edges.contains(&edge)
                && is_outer_edge_at(monitors, m_idx, edge, x, y)
            {
                return Some(EdgeKey {
                    monitor_id: m.id,
                    edge,
                });
            }
        }
        None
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

    #[test]
    fn multi_monitor_outer_edges_exclude_shared_interior_seam() {
        let mons = dual_monitors();

        // Shared seam at y=500 between monitor 1 right and monitor 2 left.
        assert!(!is_outer_edge_at(&mons, 0, Edge::Right, 1919, 500));
        assert!(!is_outer_edge_at(&mons, 1, Edge::Left, 1920, 500));

        // Below monitor 1 (y=1200), monitor 2's left edge IS an outer edge.
        assert!(is_outer_edge_at(&mons, 1, Edge::Left, 1920, 1200));

        // Outer perimeter edges.
        assert!(is_outer_edge_at(&mons, 0, Edge::Left, 0, 500));
        assert!(is_outer_edge_at(&mons, 1, Edge::Right, 4479, 500));
        assert!(is_outer_edge_at(&mons, 0, Edge::Top, 500, 0));
        assert!(is_outer_edge_at(&mons, 1, Edge::Bottom, 2500, 1439));
    }

    #[test]
    fn edge_tracker_triggers_once_per_entry_and_handles_overshoot() {
        let mons = dual_monitors();
        let mut tracker = EdgeTracker::new();
        tracker.set_monitored_edges(&[Edge::Left, Edge::Right]);

        // Interior point -> no hit.
        assert_eq!(tracker.on_pointer_move(&mons, 500, 500), None);
        // Crossing shared seam -> no hit.
        assert_eq!(tracker.on_pointer_move(&mons, 1919, 500), None);
        assert_eq!(tracker.on_pointer_move(&mons, 1920, 500), None);

        // Overshooting past outer right edge -> single hit on monitor 2 Right.
        let hit = tracker
            .on_pointer_move(&mons, 4485, 720)
            .expect("should hit outer right edge");
        assert_eq!(hit.edge, Edge::Right);
        assert_eq!(hit.output_id, 2);
        assert!((hit.position - (720.0 / 1439.0)).abs() < 1e-6);

        // Moving along the edge does not spam duplicate hits.
        assert_eq!(tracker.on_pointer_move(&mons, 4479, 730), None);

        // Leaving edge and re-entering triggers a new hit.
        assert_eq!(tracker.on_pointer_move(&mons, 4400, 730), None);
        let hit2 = tracker.on_pointer_move(&mons, 4479, 730);
        assert!(hit2.is_some());
    }

    #[test]
    fn fast_reentry_after_release_and_exact_placement_ignore() {
        let mons = dual_monitors();
        let mut tracker = EdgeTracker::new();
        tracker.set_monitored_edges(&[Edge::Right]);

        let hit = tracker.on_pointer_move(&mons, 4479, 720).unwrap();
        let nudged = inward_nudge_point(&mons, hit, 8).unwrap();
        assert_eq!(nudged, (4471, 720));

        // Simulate SetCursorPos reporting the exact placed position -> ignored once,
        // and immediate next edge hit triggers with zero cooldown/wait.
        tracker.reset_for_release(Some(nudged));
        assert_eq!(tracker.on_pointer_move(&mons, nudged.0, nudged.1), None);
        let hit2 = tracker
            .on_pointer_move(&mons, 4479, 720)
            .expect("immediate re-entry after placement must trigger");
        assert_eq!(hit2.edge, Edge::Right);

        // If SetCursorPos did NOT synthesize a hook move, the first real user move
        // directly to the edge still triggers immediately (expected_placement cleared).
        let nudged2 = inward_nudge_point(&mons, hit2, 8).unwrap();
        tracker.reset_for_release(Some(nudged2));
        let hit3 = tracker
            .on_pointer_move(&mons, 4479, 720)
            .expect("direct edge hit without synthetic SetCursorPos move must trigger");
        assert_eq!(hit3.edge, Edge::Right);
    }

    #[test]
    fn confinement_origin_clamps_to_valid_monitor_pixel() {
        let mons = dual_monitors();
        assert_eq!(confinement_origin(&mons, 5000, 720), (4479, 720));
        assert_eq!(confinement_origin(&mons, -10, -5), (0, 0));
    }

    #[test]
    fn controlled_entry_places_off_edge_and_triggers_return_immediately() {
        let mons = dual_monitors();
        let (id_l, pt_l) = edge_placement_point(&mons, Edge::Left, 0.5).unwrap();
        assert_eq!(id_l, 1);
        assert_eq!(pt_l, (8, 540));

        let (id_r, pt_r) = edge_placement_point(&mons, Edge::Right, 0.5).unwrap();
        assert_eq!(id_r, 2);
        assert_eq!(pt_r, (4471, 720));

        let mut tracker = EdgeTracker::new();
        tracker.set_monitored_edges(&[Edge::Left, Edge::Right, Edge::Top, Edge::Bottom]);

        // Entering controlled places cursor off edge; vertical drift does not bounce,
        // and immediate move onto Left triggers return with no cooldown or latch.
        tracker.enter_controlled();
        assert_eq!(tracker.on_pointer_move(&mons, pt_l.0, pt_l.1), None);
        assert_eq!(tracker.on_pointer_move(&mons, pt_l.0, pt_l.1 + 5), None);
        let ret_hit = tracker
            .on_pointer_move(&mons, 0, 540)
            .expect("immediate return hit must trigger without cooldown");
        assert_eq!(ret_hit.edge, Edge::Left);

        // Exiting controlled leaves no cooldown or latch-until-leave.
        tracker.exit_controlled();
        assert_eq!(tracker.on_pointer_move(&mons, 20, 540), None);
        assert!(tracker.on_pointer_move(&mons, 0, 540).is_some());
    }

    #[test]
    fn placements_never_land_on_outer_edges_across_multi_monitor_and_dpi_layouts() {
        // Mixed-DPI physical virtual screen layouts (e.g. 150% 4K 3840x2160 + 100% 1920x1080,
        // negative coords, and portrait monitor).
        let layouts: Vec<Vec<MonitorRect>> = vec![
            dual_monitors().to_vec(),
            vec![
                MonitorRect {
                    id: 1,
                    left: -3840,
                    top: 0,
                    right: 0,
                    bottom: 2160,
                    is_primary: false,
                },
                MonitorRect {
                    id: 2,
                    left: 0,
                    top: 300,
                    right: 1920,
                    bottom: 1380,
                    is_primary: true,
                },
            ],
            vec![
                MonitorRect {
                    id: 10,
                    left: 0,
                    top: 0,
                    right: 1080,
                    bottom: 1920,
                    is_primary: true,
                },
                MonitorRect {
                    id: 20,
                    left: 1080,
                    top: 0,
                    right: 3640,
                    bottom: 1440,
                    is_primary: false,
                },
            ],
        ];

        for mons in &layouts {
            let mut tracker = EdgeTracker::new();
            tracker.set_monitored_edges(&[Edge::Left, Edge::Right, Edge::Top, Edge::Bottom]);

            for &edge in &[Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
                for &pos in &[0.0, 0.0001, 0.25, 0.5, 0.75, 0.9999, 1.0, f64::NAN] {
                    // Entry placement off every edge.
                    let (_, (ex, ey)) = edge_placement_point(mons, edge, pos).unwrap();
                    tracker.enter_controlled();
                    assert_eq!(
                        tracker.on_pointer_move(mons, ex, ey),
                        None,
                        "entry placement ({ex}, {ey}) hit an edge for {edge:?} pos={pos}"
                    );

                    // Return nudge off every edge for every monitor.
                    for m in mons {
                        let (_, (rx, ry)) =
                            inward_nudge_for_edge(mons, edge, pos, Some(m.id), 8).unwrap();
                        tracker.reset_for_release(None);
                        assert_eq!(
                            tracker.on_pointer_move(mons, rx, ry),
                            None,
                            "return nudge ({rx}, {ry}) hit an edge for monitor {} {edge:?} pos={pos}",
                            m.id
                        );
                    }
                }
            }
        }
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
    fn per_segment_outer_edge_mapping_spans_multi_monitor_and_staggered_edges() {
        let mons = dual_monitors();

        // Top edge spans [0, 4480) across both monitors.
        let (top_left_id, top_left_pt) = edge_placement_point(&mons, Edge::Top, 0.1).unwrap();
        assert_eq!(top_left_id, 1);
        assert!(top_left_pt.0 < 1920 && top_left_pt.1 == 8);

        let (top_right_id, top_right_pt) = edge_placement_point(&mons, Edge::Top, 0.8).unwrap();
        assert_eq!(top_right_id, 2);
        assert!(top_right_pt.0 > 1920 && top_right_pt.1 == 8);

        // Staggered monitors where monitor 2's midpoint on Left is covered by monitor 1,
        // while [0, 200) and [1080, 1440) remain exposed outer segments.
        let staggered = [
            MonitorRect {
                id: 1,
                left: -1920,
                top: 200,
                right: 0,
                bottom: 1080,
                is_primary: true,
            },
            MonitorRect {
                id: 2,
                left: 0,
                top: 0,
                right: 2560,
                bottom: 1440,
                is_primary: false,
            },
        ];
        // Extreme Left is monitor 1 at left = -1920; extreme Top is monitor 2 at top = 0.
        let (l_id, l_pt) = edge_placement_point(&staggered, Edge::Left, 0.5).unwrap();
        assert_eq!(l_id, 1);
        assert_eq!(l_pt, (-1912, 640));

        // If monitor 2 is the leftmost monitor (covering [0, 200) and [1080, 1440) outside mon 1
        // sitting on its left? No, mon 1 covers [200, 1080) of mon 2 at left=0 when mon 1 is at x=-1920,
        // so on Left at x=0, only monitor 2's exposed segments [0,200) and [1080,1440) exist if mon 1 is removed;
        // check exposed_edge_segments directly on monitor 2!
        let exposed = exposed_edge_segments(&staggered, 1, staggered[1], Edge::Left);
        assert_eq!(
            exposed,
            vec![(staggered[1], 0, 200), (staggered[1], 1080, 1440)]
        );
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
        assert_eq!(
            center_placement_point(&mons, None),
            Some((1, (960, 540)))
        );
        // Empty monitor list -> None.
        assert_eq!(center_placement_point(&[], None), None);
    }
}
