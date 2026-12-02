//! Pure multi-monitor outer-edge detection, confinement geometry, inward
//! nudge calculation, and post-release re-trigger avoidance.

use std::time::{Duration, Instant};

use omniput_backend::{Edge, EdgeHit};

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

/// Computes an outer-edge placement point `(monitor_id, (x, y))` for `edge` at
/// normalized `position` (`[0.0, 1.0]`) across `monitors` (physical coordinates
/// for `SetCursorPos`).
#[must_use]
pub fn edge_placement_point(
    monitors: &[MonitorRect],
    edge: Edge,
    position: f64,
) -> Option<(u32, (i32, i32))> {
    let m = pick_outer_monitor(monitors, edge)?;
    Some((m.id, inward_nudge_on_monitor(m, edge, position, 0)))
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
    let m = preferred_monitor_id
        .and_then(|id| {
            monitors
                .iter()
                .copied()
                .find(|m| m.is_valid() && m.id == id)
        })
        .or_else(|| pick_outer_monitor(monitors, edge))?;
    Some((m.id, inward_nudge_on_monitor(m, edge, position, nudge_px)))
}

fn pick_outer_monitor(monitors: &[MonitorRect], edge: Edge) -> Option<MonitorRect> {
    let valid: Vec<MonitorRect> = monitors.iter().copied().filter(|m| m.is_valid()).collect();
    if valid.is_empty() {
        return None;
    }

    let mut candidates: Vec<MonitorRect> = valid
        .iter()
        .enumerate()
        .filter(|&(idx, &m)| {
            let (px, py) = match edge {
                Edge::Left => (m.left, m.top + m.height() / 2),
                Edge::Right => (m.right - 1, m.top + m.height() / 2),
                Edge::Top => (m.left + m.width() / 2, m.top),
                Edge::Bottom => (m.left + m.width() / 2, m.bottom - 1),
            };
            is_outer_edge_at(&valid, idx, edge, px, py)
        })
        .map(|(_, &m)| m)
        .collect();

    if candidates.is_empty() {
        candidates = valid;
    }

    match edge {
        Edge::Left => candidates
            .into_iter()
            .min_by_key(|m| (m.left, !m.is_primary, m.top)),
        Edge::Right => candidates
            .into_iter()
            .max_by_key(|m| (m.right, m.is_primary, -m.top)),
        Edge::Top => candidates
            .into_iter()
            .min_by_key(|m| (m.top, !m.is_primary, m.left)),
        Edge::Bottom => candidates
            .into_iter()
            .max_by_key(|m| (m.bottom, m.is_primary, -m.left)),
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
    let nudge_x = nudge_px.max(0).min((w - 1) / 2);
    let nudge_y = nudge_px.max(0).min((h - 1) / 2);

    let px_along_x = m.left + (pos * f64::from(w - 1)).round() as i32;
    let px_along_y = m.top + (pos * f64::from(h - 1)).round() as i32;

    let (nx, ny) = match edge {
        Edge::Left => (m.left + nudge_x, px_along_y),
        Edge::Right => (m.right - 1 - nudge_x, px_along_y),
        Edge::Top => (px_along_x, m.top + nudge_y),
        Edge::Bottom => (px_along_x, m.bottom - 1 - nudge_y),
    };
    m.clamp_point(nx, ny)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EdgeKey {
    monitor_id: u32,
    edge: Edge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EdgeTarget {
    Any,
    Edge(Edge),
    MonitorEdge(EdgeKey),
}

impl EdgeTarget {
    fn matches(self, key: EdgeKey) -> bool {
        match self {
            Self::Any => true,
            Self::Edge(edge) => key.edge == edge,
            Self::MonitorEdge(k) => k == key,
        }
    }
}

/// Post-release re-trigger avoidance state machine (mirrors Wayland's
/// `RetriggerGuard`).
#[derive(Debug, Clone, Copy)]
struct RetriggerGuard {
    target: EdgeTarget,
    deadline: Instant,
    latched_until_leave: bool,
}

impl RetriggerGuard {
    fn arm(target: EdgeTarget, now: Instant, cooldown: Duration, latched: bool) -> Self {
        Self {
            target,
            deadline: now + cooldown,
            latched_until_leave: latched,
        }
    }

    fn should_suppress(&mut self, key: EdgeKey, now: Instant) -> bool {
        if !self.target.matches(key) {
            return false;
        }
        if self.latched_until_leave {
            return true;
        }
        if now < self.deadline {
            self.latched_until_leave = true;
            return true;
        }
        false
    }

    fn on_leave(&mut self, key: EdgeKey) {
        if self.target.matches(key) && self.latched_until_leave {
            self.latched_until_leave = false;
        }
    }

    fn is_expired(&self, now: Instant) -> bool {
        !self.latched_until_leave && now >= self.deadline
    }
}

/// Stateful edge-entry detector over `WH_MOUSE_LL` pointer coordinates.
#[derive(Debug)]
pub struct EdgeTracker {
    monitored_edges: Vec<Edge>,
    active_edge: Option<EdgeKey>,
    last_hit: Option<EdgeHit>,
    retrigger_guard: Option<RetriggerGuard>,
    retrigger_cooldown: Duration,
}

impl EdgeTracker {
    /// Creates a new tracker with the given post-release cooldown.
    #[must_use]
    pub fn new(retrigger_cooldown: Duration) -> Self {
        Self {
            monitored_edges: Vec::with_capacity(4),
            active_edge: None,
            last_hit: None,
            retrigger_guard: None,
            retrigger_cooldown,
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

    /// Arms the post-release re-trigger guard and clears active-edge latch so
    /// leaving or staying on the edge behaves cleanly after release.
    pub fn arm_retrigger_guard(&mut self, hit: Option<EdgeHit>, now: Instant) {
        let target = match hit {
            Some(h) => EdgeTarget::MonitorEdge(EdgeKey {
                monitor_id: h.output_id,
                edge: h.edge,
            }),
            None => EdgeTarget::Any,
        };
        self.active_edge = None;
        self.retrigger_guard = Some(RetriggerGuard::arm(
            target,
            now,
            self.retrigger_cooldown,
            false,
        ));
    }

    /// Arms the post-release re-trigger guard for an explicit `(monitor_id, edge)`.
    pub fn arm_retrigger_guard_for_edge(
        &mut self,
        monitor_id: Option<u32>,
        edge: Edge,
        now: Instant,
    ) {
        let target = match monitor_id {
            Some(id) => EdgeTarget::MonitorEdge(EdgeKey {
                monitor_id: id,
                edge,
            }),
            None => EdgeTarget::Edge(edge),
        };
        self.active_edge = None;
        self.retrigger_guard = Some(RetriggerGuard::arm(
            target,
            now,
            self.retrigger_cooldown,
            false,
        ));
    }

    /// Prepares edge tracking when entering remote-controlled mode, arming
    /// entry-edge hysteresis on `entry_edge` so placement never bounces back.
    pub fn enter_controlled(&mut self, entry_edge: Option<Edge>, now: Instant) {
        self.active_edge = None;
        self.last_hit = None;
        self.retrigger_guard = entry_edge.map(|edge| {
            RetriggerGuard::arm(EdgeTarget::Edge(edge), now, self.retrigger_cooldown, false)
        });
    }

    /// Transitions edge tracking back to local control, arming hysteresis on
    /// the last controlled hit edge so returning home never starts a local grab.
    pub fn exit_controlled(&mut self, now: Instant) {
        if let Some(hit) = self.last_hit.take() {
            let key = EdgeKey {
                monitor_id: hit.output_id,
                edge: hit.edge,
            };
            let latched = self.active_edge == Some(key);
            self.active_edge = None;
            self.retrigger_guard = Some(RetriggerGuard::arm(
                EdgeTarget::MonitorEdge(key),
                now,
                self.retrigger_cooldown,
                latched,
            ));
        } else if self
            .retrigger_guard
            .as_ref()
            .is_some_and(|g| g.is_expired(now))
        {
            self.retrigger_guard = None;
        }
    }

    /// Evaluates a pointer position `(x, y)` against `monitors`, returning an
    /// [`EdgeHit`] on entry into a monitored outer edge.
    pub fn on_pointer_move(
        &mut self,
        monitors: &[MonitorRect],
        x: i32,
        y: i32,
        now: Instant,
    ) -> Option<EdgeHit> {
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
            if let Some(guard) = &mut self.retrigger_guard {
                guard.on_leave(prev);
                if guard.is_expired(now) {
                    self.retrigger_guard = None;
                }
            }
        }

        let edge_key = candidate?;
        self.active_edge = Some(edge_key);

        if let Some(guard) = &mut self.retrigger_guard {
            if guard.should_suppress(edge_key, now) {
                return None;
            }
            if guard.is_expired(now) {
                self.retrigger_guard = None;
            }
        }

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
        let mut tracker = EdgeTracker::new(Duration::from_millis(250));
        tracker.set_monitored_edges(&[Edge::Left, Edge::Right]);
        let t0 = Instant::now();

        // Interior point -> no hit.
        assert_eq!(tracker.on_pointer_move(&mons, 500, 500, t0), None);
        // Crossing shared seam -> no hit.
        assert_eq!(tracker.on_pointer_move(&mons, 1919, 500, t0), None);
        assert_eq!(tracker.on_pointer_move(&mons, 1920, 500, t0), None);

        // Overshooting past outer right edge -> single hit on monitor 2 Right.
        let hit = tracker
            .on_pointer_move(&mons, 4485, 720, t0)
            .expect("should hit outer right edge");
        assert_eq!(hit.edge, Edge::Right);
        assert_eq!(hit.output_id, 2);
        assert!((hit.position - (720.0 / 1439.0)).abs() < 1e-6);

        // Moving along the edge does not spam duplicate hits.
        assert_eq!(tracker.on_pointer_move(&mons, 4479, 730, t0), None);

        // Leaving edge and re-entering triggers a new hit.
        assert_eq!(tracker.on_pointer_move(&mons, 4400, 730, t0), None);
        let hit2 = tracker.on_pointer_move(&mons, 4479, 730, t0);
        assert!(hit2.is_some());
    }

    #[test]
    fn retrigger_guard_suppresses_immediate_reentry_and_expires_after_nudge() {
        let mons = dual_monitors();
        let mut tracker = EdgeTracker::new(Duration::from_millis(250));
        tracker.set_monitored_edges(&[Edge::Right]);
        let t0 = Instant::now();

        let hit = tracker.on_pointer_move(&mons, 4479, 720, t0).unwrap();
        let nudged = inward_nudge_point(&mons, hit, 8).unwrap();
        assert_eq!(nudged, (4471, 720));

        // Case 1: cursor stayed on edge during cooldown -> suppressed and latched until leave.
        tracker.arm_retrigger_guard(Some(hit), t0);
        assert_eq!(
            tracker.on_pointer_move(&mons, 4479, 720, t0 + Duration::from_millis(10)),
            None
        );
        // Even after cooldown, still latched until cursor leaves edge.
        assert_eq!(
            tracker.on_pointer_move(&mons, 4479, 721, t0 + Duration::from_secs(1)),
            None
        );
        // Leaving clears latch; subsequent entry triggers.
        assert_eq!(
            tracker.on_pointer_move(&mons, 4470, 721, t0 + Duration::from_secs(1)),
            None
        );
        assert!(
            tracker
                .on_pointer_move(&mons, 4479, 721, t0 + Duration::from_secs(1))
                .is_some()
        );

        // Case 2: cursor nudged away -> guard expires automatically after cooldown.
        tracker.arm_retrigger_guard(Some(hit), t0);
        assert_eq!(
            tracker.on_pointer_move(&mons, nudged.0, nudged.1, t0 + Duration::from_millis(10)),
            None
        );
        assert!(
            tracker
                .on_pointer_move(&mons, 4479, 720, t0 + Duration::from_millis(260))
                .is_some()
        );
    }

    #[test]
    fn confinement_origin_clamps_to_valid_monitor_pixel() {
        let mons = dual_monitors();
        assert_eq!(confinement_origin(&mons, 5000, 720), (4479, 720));
        assert_eq!(confinement_origin(&mons, -10, -5), (0, 0));
    }

    #[test]
    fn controlled_entry_and_exit_hysteresis_and_edge_placement() {
        let mons = dual_monitors();
        let (id_l, pt_l) = edge_placement_point(&mons, Edge::Left, 0.5).unwrap();
        assert_eq!(id_l, 1);
        assert_eq!(pt_l, (0, 540));

        let (id_r, pt_r) = edge_placement_point(&mons, Edge::Right, 0.5).unwrap();
        assert_eq!(id_r, 2);
        assert_eq!(pt_r, (4479, 720));

        let mut tracker = EdgeTracker::new(Duration::from_millis(250));
        tracker.set_monitored_edges(&[Edge::Left, Edge::Right, Edge::Top, Edge::Bottom]);
        let t0 = Instant::now();

        // Entering controlled on Left suppresses immediate bounce on Left, while allowing Right.
        tracker.enter_controlled(Some(Edge::Left), t0);
        assert_eq!(
            tracker.on_pointer_move(&mons, 0, 540, t0 + Duration::from_millis(10)),
            None
        );
        // Move inward, wait past cooldown, return to Left -> fires return hit.
        assert_eq!(
            tracker.on_pointer_move(&mons, 40, 540, t0 + Duration::from_millis(100)),
            None
        );
        let ret_hit = tracker
            .on_pointer_move(&mons, 0, 540, t0 + Duration::from_millis(300))
            .expect("return edge hit after leaving and cooldown");
        assert_eq!(ret_hit.edge, Edge::Left);

        // Exiting controlled while cursor still rests on Left latches until leave.
        tracker.exit_controlled(t0 + Duration::from_millis(305));
        assert_eq!(
            tracker.on_pointer_move(&mons, 0, 540, t0 + Duration::from_secs(2)),
            None
        );
        assert_eq!(
            tracker.on_pointer_move(&mons, 20, 540, t0 + Duration::from_secs(2)),
            None
        );
        assert!(
            tracker
                .on_pointer_move(&mons, 0, 540, t0 + Duration::from_secs(2))
                .is_some()
        );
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
}
