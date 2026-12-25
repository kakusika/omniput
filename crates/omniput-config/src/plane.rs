//! The shared plane: every PC's displays placed in one 2D space.
//!
//! Each PC keeps the arrangement its own OS gives its displays and is placed
//! as one rigid group, by the top-left corner of the group's bounding box. The
//! unit is the pixel in which each PC's own pointer moves (logical pixels on
//! Wayland, physical pixels on Windows). The pointer crosses from one PC to another
//! exactly where a display of one touches a display of the other; the rest of
//! the border is a wall, as between the displays of a single PC.
//!
//! [`Plane::settle`] is the only way to build a plane, so two properties always
//! hold: displays of different PCs never overlap, and the pointer can get from
//! every PC to every other one. Every PC computes the same plane from the same input.

use crate::LayoutDirection;

/// Shortest border two PCs must share to count as touching, unless one of the
/// displays is smaller. Keeps a corner contact from being the only way across.
const MIN_CONTACT: i32 = 64;

/// A rectangle; right and bottom are exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaneRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl PlaneRect {
    const fn right(&self) -> i32 {
        self.x + self.width
    }

    const fn bottom(&self) -> i32 {
        self.y + self.height
    }

    const fn moved(&self, dx: i32, dy: i32) -> Self {
        Self {
            x: self.x + dx,
            y: self.y + dy,
            ..*self
        }
    }

    const fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }

    const fn overlaps(&self, other: &Self) -> bool {
        self.x < other.right()
            && other.x < self.right()
            && self.y < other.bottom()
            && other.y < self.bottom()
    }

    /// The part of this rectangle's `side` that `other` touches, as a range of
    /// y for the left and right sides and of x for the others.
    #[must_use]
    pub fn contact(&self, side: LayoutDirection, other: &Self) -> Option<(i32, i32)> {
        let touches = match side {
            LayoutDirection::Left => other.right() == self.x,
            LayoutDirection::Right => other.x == self.right(),
            LayoutDirection::Up => other.bottom() == self.y,
            LayoutDirection::Down => other.y == self.bottom(),
        };
        let (start, end) = match side {
            LayoutDirection::Left | LayoutDirection::Right => {
                (self.y.max(other.y), self.bottom().min(other.bottom()))
            }
            LayoutDirection::Up | LayoutDirection::Down => {
                (self.x.max(other.x), self.right().min(other.right()))
            }
        };
        (touches && start < end).then_some((start, end))
    }
}

pub const SIDES: [LayoutDirection; 4] = [
    LayoutDirection::Left,
    LayoutDirection::Right,
    LayoutDirection::Up,
    LayoutDirection::Down,
];

fn bounds<'a>(rects: impl IntoIterator<Item = &'a PlaneRect>) -> Option<PlaneRect> {
    rects.into_iter().copied().reduce(|a, b| {
        let (x, y) = (a.x.min(b.x), a.y.min(b.y));
        PlaneRect {
            x,
            y,
            width: a.right().max(b.right()) - x,
            height: a.bottom().max(b.bottom()) - y,
        }
    })
}

/// A PC to be placed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcDisplays {
    /// Stable identity (fingerprint).
    pub pc: String,
    /// Displays in the PC's own desktop coordinates.
    pub displays: Vec<PlaneRect>,
    /// Chosen top-left corner in the plane, or `None` if never placed.
    pub position: Option<(i32, i32)>,
}

/// A PC in the plane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacedPc {
    pub pc: String,
    /// Displays in plane coordinates, in the order they were given.
    pub displays: Vec<PlaneRect>,
    /// What to add to the PC's own coordinates to get plane coordinates.
    offset: (i32, i32),
}

impl PlacedPc {
    fn shift(&mut self, dx: i32, dy: i32) {
        for display in &mut self.displays {
            *display = display.moved(dx, dy);
        }
        self.offset = (self.offset.0 + dx, self.offset.1 + dy);
    }

    /// Whether the pointer can comfortably cross between the two PCs.
    fn touches(&self, other: &Self) -> bool {
        self.displays.iter().any(|a| {
            other.displays.iter().any(|b| {
                SIDES.into_iter().any(|side| {
                    let shorter = match side {
                        LayoutDirection::Left | LayoutDirection::Right => a.height.min(b.height),
                        LayoutDirection::Up | LayoutDirection::Down => a.width.min(b.width),
                    };
                    a.contact(side, b)
                        .is_some_and(|(start, end)| end - start >= MIN_CONTACT.min(shorter))
                })
            })
        })
    }

    /// Bounding box of the PC's displays in the plane.
    #[must_use]
    pub fn bounds(&self) -> Option<PlaneRect> {
        bounds(&self.displays)
    }

    /// Top-left corner of the PC's displays in the plane.
    #[must_use]
    pub fn position(&self) -> (i32, i32) {
        self.bounds().map_or((0, 0), |b| (b.x, b.y))
    }
}

/// Part of a display border through which the pointer reaches another PC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gate {
    /// Index of the display the pointer leaves.
    pub display: usize,
    pub side: LayoutDirection,
    /// Range along the border, in the leaving PC's own coordinates: y for the
    /// left and right sides, x for the others. The end is exclusive.
    pub start: i32,
    pub end: i32,
    /// The PC on the other side.
    pub to: String,
}

/// Where the pointer arrives on another PC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Landing {
    pub pc: String,
    /// Index of the display entered.
    pub display: usize,
    /// First pixel inside it, in that PC's own coordinates.
    pub x: i32,
    pub y: i32,
}

/// All placed PCs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plane {
    pcs: Vec<PlacedPc>,
}

impl Plane {
    /// Places `pcs` as close as possible to their chosen positions.
    ///
    /// Earlier PCs take precedence. First each PC in turn moves just far enough
    /// not to overlap the ones before it. Then every group that touches nothing
    /// moves as a whole, just far enough to touch the group of the first PC. A
    /// PC without a position goes to the right end. PCs without known displays
    /// are left out.
    #[must_use]
    pub fn settle(pcs: &[PcDisplays]) -> Self {
        let mut plane = Self::default();
        for pc in pcs {
            let Some(own) = bounds(&pc.displays) else {
                continue;
            };
            let wanted = pc.position.unwrap_or_else(|| {
                bounds(plane.rects()).map_or((0, 0), |all| (all.right(), all.y))
            });
            let group: Vec<PlaneRect> = pc
                .displays
                .iter()
                .map(|d| d.moved(-own.x, -own.y))
                .collect();
            let (x, y) = if plane.fits(&group, wanted.0, wanted.1) {
                wanted
            } else {
                plane.nearest_fit(&group, wanted)
            };
            plane.pcs.push(PlacedPc {
                pc: pc.pc.clone(),
                displays: group.iter().map(|d| d.moved(x, y)).collect(),
                offset: (x - own.x, y - own.y),
            });
        }
        plane.join_groups();
        plane
    }

    /// Moves groups of PCs that touch no other PC up to the first group.
    fn join_groups(&mut self) {
        let mut rest = std::mem::take(&mut self.pcs);
        let order: Vec<String> = rest.iter().map(|p| p.pc.clone()).collect();
        while !rest.is_empty() {
            let mut group = vec![rest.remove(0)];
            while let Some(idx) = rest
                .iter()
                .position(|p| group.iter().any(|member| member.touches(p)))
            {
                group.push(rest.remove(idx));
            }
            let rects: Vec<PlaneRect> = group.iter().flat_map(|p| &p.displays).copied().collect();
            let (dx, dy) = if self.pcs.is_empty() {
                (0, 0)
            } else {
                self.nearest_fit(&rects, (0, 0))
            };
            for pc in &mut group {
                pc.shift(dx, dy);
            }
            self.pcs.append(&mut group);
        }
        self.pcs
            .sort_by_key(|p| order.iter().position(|name| *name == p.pc));
    }

    #[must_use]
    pub fn pcs(&self) -> &[PlacedPc] {
        &self.pcs
    }

    #[must_use]
    pub fn pc(&self, pc: &str) -> Option<&PlacedPc> {
        self.pcs.iter().find(|p| p.pc == pc)
    }

    fn rects(&self) -> impl Iterator<Item = &PlaneRect> {
        self.pcs.iter().flat_map(|p| &p.displays)
    }

    /// The position closest to `wanted` at which `group` touches a placed
    /// display and overlaps none.
    fn nearest_fit(&self, group: &[PlaneRect], wanted: (i32, i32)) -> (i32, i32) {
        // Along the shared border the best position is the wanted one, or one
        // where the group lines up with or just clears a placed display.
        let mut xs = vec![wanted.0];
        let mut ys = vec![wanted.1];
        for placed in self.rects() {
            for own in group {
                xs.extend([
                    placed.x - own.x,
                    placed.right() - own.right(),
                    placed.right() - own.x,
                    placed.x - own.right(),
                ]);
                ys.extend([
                    placed.y - own.y,
                    placed.bottom() - own.bottom(),
                    placed.bottom() - own.y,
                    placed.y - own.bottom(),
                ]);
            }
        }

        let mut best: Option<(i64, (i32, i32))> = None;
        let mut consider = |x: i32, y: i32| {
            let (dx, dy) = (i64::from(x - wanted.0), i64::from(y - wanted.1));
            // The position itself breaks ties, so every PC picks the same one.
            let candidate = (dx * dx + dy * dy, (x, y));
            if best.is_none_or(|b| candidate < b) && self.fits(group, x, y) {
                best = Some(candidate);
            }
        };
        for placed in self.rects() {
            for own in group {
                let along_y = contact_range(placed.y, placed.height, own.y, own.height);
                for x in [placed.x - own.right(), placed.right() - own.x] {
                    consider(x, wanted.1.clamp(along_y.0, along_y.1));
                    ys.iter()
                        .filter(|y| (along_y.0..=along_y.1).contains(y))
                        .for_each(|&y| consider(x, y));
                }
                let along_x = contact_range(placed.x, placed.width, own.x, own.width);
                for y in [placed.y - own.bottom(), placed.bottom() - own.y] {
                    consider(wanted.0.clamp(along_x.0, along_x.1), y);
                    xs.iter()
                        .filter(|x| (along_x.0..=along_x.1).contains(x))
                        .for_each(|&x| consider(x, y));
                }
            }
        }
        best.map_or(wanted, |(_, position)| position)
    }

    fn fits(&self, group: &[PlaneRect], x: i32, y: i32) -> bool {
        group
            .iter()
            .map(|own| own.moved(x, y))
            .all(|own| self.rects().all(|placed| !placed.overlaps(&own)))
    }

    /// Every border part of `pc` that leads to another PC.
    #[must_use]
    pub fn gates(&self, pc: &str) -> Vec<Gate> {
        let Some(from) = self.pc(pc) else {
            return Vec::new();
        };
        let mut gates = Vec::new();
        for (display, rect) in from.displays.iter().enumerate() {
            for side in SIDES {
                let shift = match side {
                    LayoutDirection::Left | LayoutDirection::Right => from.offset.1,
                    LayoutDirection::Up | LayoutDirection::Down => from.offset.0,
                };
                for to in self.pcs.iter().filter(|p| p.pc != pc) {
                    for other in &to.displays {
                        if let Some((start, end)) = rect.contact(side, other) {
                            gates.push(Gate {
                                display,
                                side,
                                start: start - shift,
                                end: end - shift,
                                to: to.pc.clone(),
                            });
                        }
                    }
                }
            }
        }
        gates
    }

    /// Every border part of `pc` that leads to another PC, in plane
    /// coordinates: a rectangle without extent across the border.
    #[must_use]
    pub fn borders(&self, pc: &str) -> Vec<(LayoutDirection, PlaneRect)> {
        let Some(from) = self.pc(pc) else {
            return Vec::new();
        };
        self.gates(pc)
            .into_iter()
            .map(|gate| {
                let d = from.displays[gate.display];
                let length = gate.end - gate.start;
                let (dx, dy) = from.offset;
                let (x, y, width, height) = match gate.side {
                    LayoutDirection::Left => (d.x, gate.start + dy, 0, length),
                    LayoutDirection::Right => (d.right(), gate.start + dy, 0, length),
                    LayoutDirection::Up => (gate.start + dx, d.y, length, 0),
                    LayoutDirection::Down => (gate.start + dx, d.bottom(), length, 0),
                };
                let rect = PlaneRect {
                    x,
                    y,
                    width,
                    height,
                };
                (gate.side, rect)
            })
            .collect()
    }

    /// Where a pointer leaving `pc` across `side` from its border pixel
    /// `(x, y)` (own coordinates) arrives, or `None` at a wall.
    #[must_use]
    pub fn cross(&self, pc: &str, side: LayoutDirection, x: i32, y: i32) -> Option<Landing> {
        let from = self.pc(pc)?;
        let (dx, dy) = match side {
            LayoutDirection::Left => (-1, 0),
            LayoutDirection::Right => (1, 0),
            LayoutDirection::Up => (0, -1),
            LayoutDirection::Down => (0, 1),
        };
        let (px, py) = (x + from.offset.0 + dx, y + from.offset.1 + dy);
        self.pcs.iter().filter(|p| p.pc != pc).find_map(|to| {
            let display = to.displays.iter().position(|d| d.contains(px, py))?;
            Some(Landing {
                pc: to.pc.clone(),
                display,
                x: px - to.offset.0,
                y: py - to.offset.1,
            })
        })
    }

    /// The PC a "switch to the PC on this side" hotkey goes to: the one sharing
    /// the longest border on that side.
    #[must_use]
    pub fn neighbor(&self, pc: &str, side: LayoutDirection) -> Option<&str> {
        let gates = self.gates(pc);
        let shared = |to: &str| -> i32 {
            gates
                .iter()
                .filter(|g| g.side == side && g.to == to)
                .map(|g| g.end - g.start)
                .sum()
        };
        self.pcs
            .iter()
            .map(|p| (shared(&p.pc), p.pc.as_str()))
            .filter(|&(length, _)| length > 0)
            // Longest first, then by identity so every PC agrees.
            .min_by_key(|&(length, name)| (-length, name))
            .map(|(_, name)| name)
    }
}

/// Offsets at which `own` shares a long enough border with `placed`, given the
/// start and length of both along that border.
fn contact_range(placed: i32, placed_len: i32, own: i32, own_len: i32) -> (i32, i32) {
    let contact = MIN_CONTACT.min(placed_len).min(own_len);
    (
        placed + contact - (own + own_len),
        placed + placed_len - contact - own,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use LayoutDirection::{Down, Left, Right, Up};

    const fn rect(x: i32, y: i32, width: i32, height: i32) -> PlaneRect {
        PlaneRect {
            x,
            y,
            width,
            height,
        }
    }

    fn pc(name: &str, displays: &[PlaneRect], position: Option<(i32, i32)>) -> PcDisplays {
        PcDisplays {
            pc: name.into(),
            displays: displays.to_vec(),
            position,
        }
    }

    /// Two displays whose own coordinates do not start at zero.
    fn hypr() -> PcDisplays {
        pc(
            "hypr",
            &[rect(3840, 0, 1920, 1080), rect(1920, 0, 1920, 1080)],
            Some((0, 0)),
        )
    }

    fn assert_sound(plane: &Plane) {
        for (i, a) in plane.pcs.iter().enumerate() {
            for b in &plane.pcs[i + 1..] {
                for (x, y) in a
                    .displays
                    .iter()
                    .flat_map(|x| b.displays.iter().map(move |y| (x, y)))
                {
                    assert!(!x.overlaps(y), "{} overlaps {}", a.pc, b.pc);
                }
            }
            assert!(plane.pcs.len() == 1 || !plane.gates(&a.pc).is_empty());
        }
    }

    #[test]
    fn crossing_keeps_the_height_and_returns_to_the_same_pixel() {
        let plane = Plane::settle(&[
            hypr(),
            pc("win", &[rect(0, 0, 2560, 1440)], Some((3840, -200))),
        ]);
        assert_sound(&plane);
        let there = plane.cross("hypr", Right, 5759, 500).unwrap();
        assert_eq!((there.pc.as_str(), there.x, there.y), ("win", 0, 700));
        let back = plane.cross("win", Left, there.x, there.y).unwrap();
        assert_eq!((back.pc.as_str(), back.display), ("hypr", 0));
        assert_eq!((back.x, back.y), (5759, 500));
        // Above hypr's display there is only a wall.
        assert_eq!(plane.cross("win", Left, 0, 100), None);
    }

    #[test]
    fn a_pc_can_sit_next_to_one_display_only() {
        let plane = Plane::settle(&[
            hypr(),
            pc("laptop", &[rect(0, 0, 1280, 800)], Some((2200, 1080))),
        ]);
        assert_sound(&plane);
        assert_eq!(
            plane.gates("hypr"),
            vec![Gate {
                display: 0,
                side: Down,
                start: 4120,
                end: 5400,
                to: "laptop".into(),
            }]
        );
        assert_eq!(plane.cross("hypr", Down, 2000, 1079), None);
        assert_eq!(plane.neighbor("hypr", Down), Some("laptop"));
        assert_eq!(plane.neighbor("laptop", Up), Some("hypr"));
        assert_eq!(plane.neighbor("laptop", Left), None);
    }

    #[test]
    fn overlaps_and_gaps_are_closed_with_the_smallest_move() {
        // 100 px too far left, then 300 px too far right.
        for x in [3740, 4140] {
            let plane =
                Plane::settle(&[hypr(), pc("win", &[rect(0, 0, 1920, 1080)], Some((x, 50)))]);
            assert_sound(&plane);
            assert_eq!(plane.pc("win").unwrap().position(), (3840, 50));
        }
    }

    #[test]
    fn a_pc_between_two_others_can_be_moved_without_them() {
        let screen = [rect(0, 0, 1920, 1080)];
        let row = |middle| {
            let plane = Plane::settle(&[
                pc("a", &screen, Some((0, 0))),
                pc("c", &screen, Some((3840, 0))),
                pc("b", &screen, Some(middle)),
            ]);
            assert_sound(&plane);
            ["a", "b", "c"].map(|name| plane.pc(name).unwrap().position())
        };
        // Down a little, and sideways into a neighbor: the row stays.
        assert_eq!(row((1920, 200)), [(0, 0), (1920, 200), (3840, 0)]);
        assert_eq!(row((2000, 0)), [(0, 0), (1920, 0), (3840, 0)]);
        // Taken out of the row: the rest closes up.
        assert_eq!(row((0, 1080)), [(0, 0), (0, 1080), (1920, 0)]);
    }

    #[test]
    fn a_corner_contact_is_widened() {
        let plane = Plane::settle(&[
            pc("a", &[rect(0, 0, 1000, 1000)], Some((0, 0))),
            pc("b", &[rect(0, 0, 1000, 1000)], Some((1000, 1000))),
        ]);
        let gate = &plane.gates("a")[0];
        assert_eq!(gate.end - gate.start, MIN_CONTACT);
    }

    #[test]
    fn a_growing_display_pushes_its_neighbor_away() {
        let win = pc("win", &[rect(0, 0, 1920, 1080)], Some((1920, 0)));
        let small = pc("a", &[rect(0, 0, 1920, 1080)], Some((0, 0)));
        let large = pc("a", &[rect(0, 0, 3840, 2160)], Some((0, 0)));
        let position = |a: PcDisplays| {
            let plane = Plane::settle(&[a, win.clone()]);
            assert_sound(&plane);
            plane.pc("win").unwrap().position()
        };
        assert_eq!(position(small.clone()), (1920, 0));
        assert_ne!(position(large), (1920, 0));
        // The chosen position is kept, so shrinking back restores it.
        assert_eq!(position(small), (1920, 0));
    }

    #[test]
    fn unplaced_pcs_line_up_and_unknown_ones_are_left_out() {
        let plane = Plane::settle(&[
            pc("a", &[rect(0, 0, 1920, 1080)], None),
            pc("offline", &[], Some((0, 0))),
            pc(
                "b",
                &[rect(-1280, 0, 1280, 720), rect(0, 0, 800, 600)],
                None,
            ),
            pc("c", &[rect(0, 0, 1920, 1080)], None),
        ]);
        assert_sound(&plane);
        assert_eq!(plane.pcs().len(), 3);
        assert_eq!(plane.pc("b").unwrap().position(), (1920, 0));
        assert_eq!(plane.neighbor("b", Left), Some("a"));
        assert_eq!(plane.neighbor("b", Right), Some("c"));
    }

    #[test]
    fn a_pc_fits_into_the_notch_of_an_uneven_group() {
        // The placed PC leaves a notch below its second display.
        let uneven = pc(
            "a",
            &[rect(0, 0, 1000, 1000), rect(1000, 0, 1000, 500)],
            Some((0, 0)),
        );
        let plane = Plane::settle(&[uneven, pc("b", &[rect(0, 0, 800, 400)], Some((950, 450)))]);
        assert_sound(&plane);
        assert_eq!(plane.pc("b").unwrap().position(), (1000, 500));
        assert_eq!(plane.neighbor("b", Up), Some("a"));
        assert_eq!(plane.neighbor("b", Left), Some("a"));
    }

    #[test]
    fn random_arrangements_stay_sound_and_crossings_are_reversible() {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut random = |limit: i32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % limit as u64) as i32
        };
        const SIZES: [(i32, i32); 4] = [(1920, 1080), (1080, 1920), (2560, 1440), (1280, 800)];
        for _ in 0..300 {
            let mut pcs = Vec::new();
            for i in 0..2 + random(4) {
                let (w, h) = SIZES[random(4) as usize];
                let mut displays = vec![rect(random(3000) - 1500, random(2000), w, h)];
                if random(2) == 0 {
                    let (w2, h2) = SIZES[random(4) as usize];
                    let first = displays[0];
                    displays.push(rect(first.right(), first.y + random(800) - 400, w2, h2));
                }
                let position = (random(8000) - 4000, random(6000) - 3000);
                pcs.push(pc(&format!("pc{i}"), &displays, Some(position)));
            }
            let plane = Plane::settle(&pcs);
            assert_eq!(plane.pcs().len(), pcs.len());
            assert_sound(&plane);

            for from in &pcs {
                for gate in plane.gates(&from.pc) {
                    let d = from.displays[gate.display];
                    let along = gate.start + (gate.end - gate.start) / 2;
                    let (x, y, back_side) = match gate.side {
                        Left => (d.x, along, Right),
                        Right => (d.right() - 1, along, Left),
                        Up => (along, d.y, Down),
                        Down => (along, d.bottom() - 1, Up),
                    };
                    let there = plane.cross(&from.pc, gate.side, x, y).unwrap();
                    assert_eq!(there.pc, gate.to);
                    let back = plane.cross(&there.pc, back_side, there.x, there.y).unwrap();
                    assert_eq!((back.pc.as_str(), back.x, back.y), (from.pc.as_str(), x, y));
                }
            }
        }
    }
}
