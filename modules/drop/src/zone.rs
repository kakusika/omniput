//! What the zone at the screen edge shows, and when it comes and goes. The same
//! on every platform; the backends only provide the window.

use std::time::{Duration, Instant};

use omniput_module_sdk::LayoutDirection;
use slint::SharedString;

use crate::engine::{DropUiSnapshot, EdgeSpot};
use crate::{DropEdgeZone, ZonePhase, ZoneSide};

/// How long "Sent" stays.
const DONE_FOR: Duration = Duration::from_millis(900);
/// How long an error stays.
const FAILED_FOR: Duration = Duration::from_secs(5);
/// A drag leaves the zone for a moment whenever the crossing strip of the daemon
/// comes back below it. The zone does not react to that.
const HOVER_GAP: Duration = Duration::from_millis(150);
/// How long a drop may take to show up in the engine's state.
const DROP_ACCEPTED_WITHIN: Duration = Duration::from_secs(1);

/// Window size away from the edge and along it. The panel is a little smaller,
/// which leaves room for its movement.
const DEPTH: i32 = 212;
const BREADTH: i32 = 232;

/// Size of the zone's window at `spot`.
pub fn window_size(spot: &EdgeSpot) -> (i32, i32) {
    match spot.edge.side {
        LayoutDirection::Left | LayoutDirection::Right => (DEPTH, BREADTH),
        LayoutDirection::Up | LayoutDirection::Down => (BREADTH, DEPTH),
    }
}

pub fn zone_side(side: LayoutDirection) -> ZoneSide {
    match side {
        LayoutDirection::Left => ZoneSide::Left,
        LayoutDirection::Right => ZoneSide::Right,
        LayoutDirection::Up => ZoneSide::Up,
        LayoutDirection::Down => ZoneSide::Down,
    }
}

/// Durations of the movements, from the theme.
#[derive(Debug, Clone, Copy)]
pub struct Motion {
    /// Time to disappear into the edge.
    pub exit: Duration,
    /// Time a file takes to fly out.
    pub flight: Duration,
}

#[derive(Debug)]
pub struct Zone {
    motion: Motion,
    /// Where the window is; `None` when there is none.
    spot: Option<EdgeSpot>,
    /// `None` while it is in the edge or on its way there.
    phase: Option<ZonePhase>,
    since: Instant,
    dropped: Option<Instant>,
    last_hover: Option<Instant>,
    /// The window has shown its first, empty frame, from which it can move.
    ready: bool,
}

impl Zone {
    pub fn new(motion: Motion) -> Self {
        Self {
            motion,
            spot: None,
            phase: None,
            since: Instant::now(),
            dropped: None,
            last_hover: None,
            ready: false,
        }
    }

    /// Where the window has to be; `None` for no window.
    pub fn spot(&self) -> Option<&EdgeSpot> {
        self.spot.as_ref()
    }

    /// The window at [`Self::spot`] has been drawn once.
    pub fn window_ready(&mut self) {
        self.ready = true;
    }

    /// Files were dropped on the zone or the edge it belongs to.
    pub fn files_dropped(&mut self, now: Instant) {
        self.dropped = Some(now);
    }

    /// Follows the engine. Returns `true` when the zone has shown its result
    /// long enough and the engine should close it.
    #[must_use]
    pub fn update(&mut self, snap: &DropUiSnapshot, hover: bool, now: Instant) -> bool {
        let wanted = snap.sender_spot.as_ref().filter(|_| snap.sender_open);
        if let Some(spot) = wanted {
            if self.spot.as_ref() != Some(spot) {
                self.spot = Some(spot.clone());
                self.phase = None;
                self.since = now;
                self.ready = false;
                self.last_hover = None;
            }
        } else if self.phase.is_none() && now >= self.since + self.motion.exit {
            self.spot = None;
        }
        if self.spot.is_none() {
            return false;
        }

        let settled = snap.is_sending || snap.sent || !snap.status_error.is_empty();
        let late = |at: Instant| now >= at + DROP_ACCEPTED_WITHIN;
        if self.dropped.is_some_and(|at| settled || late(at)) {
            self.dropped = None;
        }
        if hover {
            self.last_hover = Some(now);
        }
        let hover = self.last_hover.is_some_and(|at| now < at + HOVER_GAP);
        let next = if wanted.is_none() || !self.ready {
            None
        } else if !snap.status_error.is_empty() {
            Some(ZonePhase::Failed)
        } else if snap.is_sending || self.dropped.is_some() {
            Some(ZonePhase::Sending)
        } else if snap.sent {
            // A small file arrives before it has visibly left.
            let flown = match self.phase {
                Some(ZonePhase::Sending) => now >= self.since + self.motion.flight,
                Some(ZonePhase::Done) => true,
                _ => false,
            };
            Some(if flown {
                ZonePhase::Done
            } else {
                ZonePhase::Sending
            })
        } else if hover {
            Some(ZonePhase::Hover)
        } else {
            Some(ZonePhase::Ready)
        };
        if next != self.phase {
            self.phase = next;
            self.since = now;
        }
        match self.phase {
            Some(ZonePhase::Done) => now >= self.since + DONE_FOR,
            Some(ZonePhase::Failed) => now >= self.since + FAILED_FOR,
            _ => false,
        }
    }

    /// Hands the state to the window.
    pub fn show(&self, ui: &DropEdgeZone, snap: &DropUiSnapshot) {
        let Some(spot) = &self.spot else {
            return;
        };
        ui.set_side(zone_side(spot.edge.side));
        ui.set_still(!self.ready);
        ui.set_peer_name(SharedString::from(spot.edge.peer.name.as_str()));
        ui.set_progress(if snap.sent {
            1.0
        } else {
            snap.sending_progress
        });
        // Keep the text while the zone leaves with it.
        if !snap.status_error.is_empty() {
            ui.set_error(SharedString::from(snap.status_error.as_str()));
        }
        ui.set_open(self.phase.is_some());
        match self.phase {
            Some(phase) => ui.set_phase(phase),
            // On its way back it keeps what it showed; a new one starts over.
            None if !self.ready => ui.set_phase(ZonePhase::Ready),
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{DisplayArea, DropEdge, DropPeer};

    const MOTION: Motion = Motion {
        exit: Duration::from_millis(180),
        flight: Duration::from_millis(360),
    };

    fn open_at(at: i32) -> DropUiSnapshot {
        DropUiSnapshot {
            sender_open: true,
            sender_spot: Some(EdgeSpot {
                edge: DropEdge {
                    peer: DropPeer {
                        name: "win".into(),
                        fingerprint: "fp".into(),
                    },
                    side: LayoutDirection::Right,
                    display: DisplayArea {
                        name: "DP-3".into(),
                        x: 0,
                        y: 0,
                        width: 1920,
                        height: 1080,
                    },
                    start: 0,
                    length: 1080,
                },
                at,
            }),
            ..DropUiSnapshot::default()
        }
    }

    /// A zone and a clock in milliseconds.
    struct Stage(Zone, Instant);

    impl Stage {
        fn new() -> Self {
            Self(Zone::new(MOTION), Instant::now())
        }

        fn at(&mut self, ms: u64, snap: &DropUiSnapshot, hover: bool) -> (Option<ZonePhase>, bool) {
            let close = self
                .0
                .update(snap, hover, self.1 + Duration::from_millis(ms));
            (self.0.phase, close)
        }
    }

    #[test]
    fn a_small_file_still_flies_out_before_it_is_reported_as_sent() {
        let mut stage = Stage::new();
        let mut snap = open_at(500);
        assert_eq!(stage.at(0, &snap, true), (None, false));
        stage.0.window_ready();
        assert_eq!(stage.at(10, &snap, true), (Some(ZonePhase::Hover), false));
        // The drop shows at once, before the engine has seen it.
        stage.0.files_dropped(stage.1 + Duration::from_millis(100));
        assert_eq!(
            stage.at(100, &snap, false),
            (Some(ZonePhase::Sending), false)
        );
        snap.sent = true;
        assert_eq!(
            stage.at(140, &snap, false),
            (Some(ZonePhase::Sending), false)
        );
        assert_eq!(stage.at(460, &snap, false), (Some(ZonePhase::Done), false));
        assert_eq!(stage.at(1360, &snap, false), (Some(ZonePhase::Done), true));
        // Closed: it leaves first, then the window goes.
        snap.sender_open = false;
        assert_eq!(stage.at(1400, &snap, false).0, None);
        assert!(stage.0.spot().is_some());
        let _ = stage.at(1580, &snap, false);
        assert!(stage.0.spot().is_none());
    }

    #[test]
    fn a_zone_that_moves_elsewhere_starts_hidden_again() {
        let mut stage = Stage::new();
        let _ = stage.at(0, &open_at(100), true);
        stage.0.window_ready();
        assert_eq!(stage.at(10, &open_at(100), true).0, Some(ZonePhase::Hover));
        assert_eq!(stage.at(20, &open_at(900), true).0, None);
        assert_eq!(stage.at(30, &open_at(900), true).0, None);
        stage.0.window_ready();
        assert_eq!(stage.at(200, &open_at(900), false).0, Some(ZonePhase::Ready));
    }

    #[test]
    fn a_blink_of_the_drag_does_not_move_the_zone() {
        let mut stage = Stage::new();
        let snap = open_at(500);
        let _ = stage.at(0, &snap, true);
        stage.0.window_ready();
        assert_eq!(stage.at(500, &snap, true).0, Some(ZonePhase::Hover));
        assert_eq!(stage.at(560, &snap, false).0, Some(ZonePhase::Hover));
        assert_eq!(stage.at(580, &snap, true).0, Some(ZonePhase::Hover));
        assert_eq!(stage.at(730, &snap, false).0, Some(ZonePhase::Ready));
    }
}
