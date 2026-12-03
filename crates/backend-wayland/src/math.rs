//! Pure math, fractional remainder accumulators, geometry, and fixed-size
//! bitset helpers used by the Wayland capture and emit backends.

use omniput_backend::Edge;
use omniput_proto::{Event, SCROLL_DETENT};

/// Standard Wayland `wl_pointer::axis` distance (in surface-local coordinates)
/// corresponding to one discrete mouse wheel detent (`SCROLL_DETENT = 120`).
pub const WAYLAND_AXIS_PIXELS_PER_DETENT: f64 = 15.0;

/// Inward distance in logical pixels used when placing the virtual pointer on
/// controlled entry so it starts strictly off every 1-pixel edge strip.
pub const DEFAULT_ENTRY_NUDGE_PX: f64 = 8.0;

/// Fixed-capacity stack bitset covering Linux evdev codes `0..1024`
/// (`KEY_MAX` is `767` and `BTN_*` codes sit in `0x100..=0x15f`).
///
/// Using a fixed `[u64; 16]` array avoids any heap allocation on the hot path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EvdevBitset {
    words: [u64; 16],
}

impl EvdevBitset {
    /// Maximum number of evdev codes representable (`1024`).
    pub const CAPACITY: usize = 16 * 64;

    /// Creates an empty bitset.
    #[must_use]
    pub const fn new() -> Self {
        Self { words: [0; 16] }
    }

    /// Returns `true` if `code` is currently set. Codes `>= 1024` return `false`.
    #[must_use]
    pub const fn contains(&self, code: u16) -> bool {
        let idx = code as usize;
        if idx >= Self::CAPACITY {
            return false;
        }
        let word = idx / 64;
        let bit = idx % 64;
        (self.words[word] & (1u64 << bit)) != 0
    }

    /// Marks `code` as set. Returns `true` if it was newly inserted.
    pub fn insert(&mut self, code: u16) -> bool {
        let idx = code as usize;
        if idx >= Self::CAPACITY {
            return false;
        }
        let word = idx / 64;
        let bit = idx % 64;
        let mask = 1u64 << bit;
        let was_set = (self.words[word] & mask) != 0;
        self.words[word] |= mask;
        !was_set
    }

    /// Clears `code`. Returns `true` if it had been set.
    pub fn remove(&mut self, code: u16) -> bool {
        let idx = code as usize;
        if idx >= Self::CAPACITY {
            return false;
        }
        let word = idx / 64;
        let bit = idx % 64;
        let mask = 1u64 << bit;
        let was_set = (self.words[word] & mask) != 0;
        self.words[word] &= !mask;
        was_set
    }

    /// Returns `true` if no codes are currently set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.words.iter().all(|&w| w == 0)
    }

    /// Clears all codes.
    pub fn clear(&mut self) {
        self.words = [0; 16];
    }

    /// Iterates over all set codes in ascending order without allocating.
    pub fn for_each(&self, mut f: impl FnMut(u16)) {
        for (word_idx, &word) in self.words.iter().enumerate() {
            let mut bits = word;
            while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                let code = (word_idx * 64 + tz) as u16;
                f(code);
                bits &= bits - 1;
            }
        }
    }
}

/// Accumulates sub-pixel unaccelerated relative motion deltas across Wayland
/// `zwp_relative_pointer_v1::relative_motion` events, emitting integer `i32`
/// steps while carrying the fractional remainder.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MotionAccumulator {
    rem_x: f64,
    rem_y: f64,
}

impl MotionAccumulator {
    /// Creates a zeroed accumulator.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            rem_x: 0.0,
            rem_y: 0.0,
        }
    }

    /// Resets any carried sub-pixel remainder to zero.
    pub fn reset(&mut self) {
        self.rem_x = 0.0;
        self.rem_y = 0.0;
    }

    /// Adds `(dx, dy)` and returns an integer delta `(ix, iy)` if either axis
    /// reached at least `1.0` unit in magnitude, retaining the fractional remainder.
    ///
    /// Non-finite inputs (`NaN`/`inf`) are ignored.
    pub fn push(&mut self, dx: f64, dy: f64) -> Option<(i32, i32)> {
        if !dx.is_finite() || !dy.is_finite() {
            return None;
        }
        self.rem_x += dx;
        self.rem_y += dy;

        let ix = trunc_clamped_i32(self.rem_x);
        let iy = trunc_clamped_i32(self.rem_y);
        self.rem_x -= f64::from(ix);
        self.rem_y -= f64::from(iy);

        if ix != 0 || iy != 0 {
            Some((ix, iy))
        } else {
            None
        }
    }
}

/// Accumulates `wl_pointer` scroll events within a single `wl_pointer::frame`,
/// preferring `axis_value120` > `axis_discrete` > continuous `axis` pixels,
/// and carries fractional 1/120-detent remainders across frames.
#[derive(Debug, Clone, Copy, Default)]
pub struct ScrollCaptureAccumulator {
    frame_v_120: Option<i32>,
    frame_h_120: Option<i32>,
    frame_v_discrete: Option<i32>,
    frame_h_discrete: Option<i32>,
    frame_v_axis: f64,
    frame_h_axis: f64,
    has_v_axis: bool,
    has_h_axis: bool,
    rem_v: f64,
    rem_h: f64,
}

impl ScrollCaptureAccumulator {
    /// Creates a zeroed scroll capture accumulator.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            frame_v_120: None,
            frame_h_120: None,
            frame_v_discrete: None,
            frame_h_discrete: None,
            frame_v_axis: 0.0,
            frame_h_axis: 0.0,
            has_v_axis: false,
            has_h_axis: false,
            rem_v: 0.0,
            rem_h: 0.0,
        }
    }

    /// Resets per-frame and carried fractional state.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Records a `wl_pointer::axis` delta (in surface coordinates) in the current frame.
    pub fn record_axis(&mut self, vertical: bool, value: f64) {
        if !value.is_finite() {
            return;
        }
        if vertical {
            self.frame_v_axis += value;
            self.has_v_axis = true;
        } else {
            self.frame_h_axis += value;
            self.has_h_axis = true;
        }
    }

    /// Records a `wl_pointer::axis_discrete` count in the current frame.
    pub fn record_discrete(&mut self, vertical: bool, steps: i32) {
        if vertical {
            self.frame_v_discrete = Some(self.frame_v_discrete.unwrap_or(0).saturating_add(steps));
        } else {
            self.frame_h_discrete = Some(self.frame_h_discrete.unwrap_or(0).saturating_add(steps));
        }
    }

    /// Records a `wl_pointer::axis_value120` value in the current frame.
    pub fn record_value120(&mut self, vertical: bool, value120: i32) {
        if vertical {
            self.frame_v_120 = Some(self.frame_v_120.unwrap_or(0).saturating_add(value120));
        } else {
            self.frame_h_120 = Some(self.frame_h_120.unwrap_or(0).saturating_add(value120));
        }
    }

    /// Finalizes the current `wl_pointer::frame`, returning an [`Event::Scroll`]
    /// if any non-zero 1/120-detent delta accumulated.
    ///
    /// Wayland vertical scroll is positive downward (increasing surface Y),
    /// whereas [`Event::Scroll`] is positive upward (away from user), so the
    /// vertical sign is inverted here.
    pub fn finish_frame(&mut self) -> Option<Event> {
        let v_delta = self.resolve_axis(
            self.frame_v_120,
            self.frame_v_discrete,
            self.has_v_axis,
            self.frame_v_axis,
            true,
        );
        let h_delta = self.resolve_axis(
            self.frame_h_120,
            self.frame_h_discrete,
            self.has_h_axis,
            self.frame_h_axis,
            false,
        );

        self.frame_v_120 = None;
        self.frame_h_120 = None;
        self.frame_v_discrete = None;
        self.frame_h_discrete = None;
        self.frame_v_axis = 0.0;
        self.frame_h_axis = 0.0;
        self.has_v_axis = false;
        self.has_h_axis = false;

        if v_delta != 0 || h_delta != 0 {
            Some(Event::Scroll {
                vertical: v_delta,
                horizontal: h_delta,
            })
        } else {
            None
        }
    }

    fn resolve_axis(
        &mut self,
        value120: Option<i32>,
        discrete: Option<i32>,
        has_axis: bool,
        axis_pixels: f64,
        invert_sign: bool,
    ) -> i32 {
        let raw_120 = if let Some(v120) = value120 {
            // Exact high-res wheel units; clear any stale continuous remainder on this axis.
            if invert_sign {
                self.rem_v = 0.0;
            } else {
                self.rem_h = 0.0;
            }
            v120
        } else if let Some(steps) = discrete {
            if invert_sign {
                self.rem_v = 0.0;
            } else {
                self.rem_h = 0.0;
            }
            steps.saturating_mul(SCROLL_DETENT)
        } else if has_axis {
            let scaled = (axis_pixels / WAYLAND_AXIS_PIXELS_PER_DETENT) * f64::from(SCROLL_DETENT);
            let rem = if invert_sign {
                &mut self.rem_v
            } else {
                &mut self.rem_h
            };
            *rem += scaled;
            let whole = trunc_clamped_i32(*rem);
            *rem -= f64::from(whole);
            whole
        } else {
            0
        };

        if invert_sign {
            raw_120.saturating_neg()
        } else {
            raw_120
        }
    }
}

/// Output of [`ScrollEmitAccumulator::push`] for one Wayland scroll axis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WaylandScrollStep {
    /// Continuous axis value in Wayland surface coordinates.
    pub value: f64,
    /// Non-zero number of full discrete wheel detents accumulated by this step, if any.
    pub discrete: Option<i32>,
}

/// Accumulates incoming `omniput-proto` 1/120-detent scroll deltas for
/// `zwlr_virtual_pointer_v1` emission.
///
/// Each non-zero incoming delta produces a proportional Wayland `axis` value
/// (`delta_120 / 120.0 * 15.0`) so smooth-scrolling clients receive every
/// sub-detent increment. When the signed 1/120-unit accumulator crosses a full
/// detent (`±120`), `discrete` is `Some(steps)` so the caller emits
/// `axis_discrete` instead of `axis` (avoiding double-counting `value` while
/// still delivering discrete ticks to legacy/XWayland clients).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScrollEmitAccumulator {
    rem_v_120: i32,
    rem_h_120: i32,
}

impl ScrollEmitAccumulator {
    /// Creates a zeroed scroll emit accumulator.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            rem_v_120: 0,
            rem_h_120: 0,
        }
    }

    /// Resets accumulated remainders.
    pub fn reset(&mut self) {
        self.rem_v_120 = 0;
        self.rem_h_120 = 0;
    }

    /// Converts an [`Event::Scroll`] `(vertical, horizontal)` into optional
    /// `(vertical_step, horizontal_step)` requests in Wayland coordinates.
    pub fn push(
        &mut self,
        vertical: i32,
        horizontal: i32,
    ) -> (Option<WaylandScrollStep>, Option<WaylandScrollStep>) {
        let v_step = if vertical != 0 {
            // Proto +vertical is up; Wayland +vertical is down.
            let wl_120 = vertical.saturating_neg();
            Some(Self::step_axis(&mut self.rem_v_120, wl_120))
        } else {
            None
        };
        let h_step = if horizontal != 0 {
            Some(Self::step_axis(&mut self.rem_h_120, horizontal))
        } else {
            None
        };
        (v_step, h_step)
    }

    fn step_axis(rem_120: &mut i32, delta_120: i32) -> WaylandScrollStep {
        *rem_120 = rem_120.saturating_add(delta_120);
        let detents = *rem_120 / SCROLL_DETENT;
        *rem_120 -= detents * SCROLL_DETENT;

        let value =
            (f64::from(delta_120) / f64::from(SCROLL_DETENT)) * WAYLAND_AXIS_PIXELS_PER_DETENT;
        let discrete = if detents != 0 { Some(detents) } else { None };
        WaylandScrollStep { value, discrete }
    }
}

/// Logical output geometry in compositor global space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputGeometry {
    pub id: u32,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    /// `true` when `x` and `y` reflect real compositor logical coordinates
    /// (e.g. from `zxdg_output_v1` or `wl_output::geometry`).
    pub position_known: bool,
}

/// Returns `true` if `edge` of `outputs[idx]` is an outer screen perimeter edge
/// (not covered by an adjacent output in global logical space).
#[must_use]
pub fn is_outer_edge(outputs: &[OutputGeometry], idx: usize, edge: Edge) -> bool {
    let Some(&cur) = outputs.get(idx) else {
        return false;
    };
    if cur.width <= 0 || cur.height <= 0 {
        return false;
    }
    if !cur.position_known {
        return true;
    }

    let covered = outputs.iter().enumerate().any(|(other_idx, &other)| {
        if other_idx == idx || !other.position_known || other.width <= 0 || other.height <= 0 {
            return false;
        }
        match edge {
            Edge::Left => {
                (other.x + other.width - cur.x).abs() <= 1
                    && intervals_overlap(cur.y, cur.y + cur.height, other.y, other.y + other.height)
            }
            Edge::Right => {
                (other.x - (cur.x + cur.width)).abs() <= 1
                    && intervals_overlap(cur.y, cur.y + cur.height, other.y, other.y + other.height)
            }
            Edge::Top => {
                (other.y + other.height - cur.y).abs() <= 1
                    && intervals_overlap(cur.x, cur.x + cur.width, other.x, other.x + other.width)
            }
            Edge::Bottom => {
                (other.y - (cur.y + cur.height)).abs() <= 1
                    && intervals_overlap(cur.x, cur.x + cur.width, other.x, other.x + other.width)
            }
        }
    });

    !covered
}

const fn intervals_overlap(a_start: i32, a_end: i32, b_start: i32, b_end: i32) -> bool {
    a_start < b_end && b_start < a_end
}

/// Normalizes pointer entry coordinates `(surface_x, surface_y)` on an edge
/// strip of `(width, height)` into `[0.0, 1.0]`.
#[must_use]
pub fn edge_position_ratio(
    edge: Edge,
    surface_x: f64,
    surface_y: f64,
    width: u32,
    height: u32,
) -> f64 {
    let (coord, span) = match edge {
        Edge::Left | Edge::Right => (surface_y, height),
        Edge::Top | Edge::Bottom => (surface_x, width),
    };
    if span == 0 || !coord.is_finite() {
        return 0.5;
    }
    (coord / f64::from(span)).clamp(0.0, 1.0)
}

/// Computes `(x, y, x_extent, y_extent)` for `zwlr_virtual_pointer_v1::motion_absolute`
/// to place the virtual pointer inward off the outer `edge` at normalized `position`
/// (`[0.0, 1.0]`) across Hyprland's multi-output logical bounding box.
///
/// When `outputs` has known logical geometries, `(x, y)` is resolved on the
/// target outer edge segment in compositor global space, nudged inward off the
/// 1-pixel strip (and clamped away from perpendicular strips), and scaled against
/// the combined desktop bounding box `[min_x, max_x) x [min_y, max_y)` using a
/// `256` sub-pixel extent multiplier so placement always lands inside the target
/// output and never on any strip or dead bounding-box gap.
#[must_use]
pub fn virtual_pointer_edge_coords(
    outputs: &[OutputGeometry],
    edge: Edge,
    position: f64,
) -> (u32, u32, u32, u32) {
    const EXTENT_SCALE: u32 = 256;

    let pos = if position.is_finite() {
        position.clamp(0.0, 1.0)
    } else {
        0.5
    };

    let valid: Vec<OutputGeometry> = outputs
        .iter()
        .copied()
        .filter(|o| o.width > 0 && o.height > 0)
        .collect();
    if valid.is_empty() {
        let extent = 10_000u32;
        let nudge = 80u32;
        let along = (nudge + ((pos * f64::from(extent - 1 - 2 * nudge)).round() as u32))
            .clamp(nudge, extent - 1 - nudge);
        return match edge {
            Edge::Left => (nudge, along, extent, extent),
            Edge::Right => (extent - 1 - nudge, along, extent, extent),
            Edge::Top => (along, nudge, extent, extent),
            Edge::Bottom => (along, extent - 1 - nudge, extent, extent),
        };
    }

    // If compositor omitted positions, treat the first valid output as (0, 0).
    let normalized_outputs: Vec<OutputGeometry> = if valid.iter().any(|o| o.position_known) {
        valid.into_iter().filter(|o| o.position_known).collect()
    } else {
        let mut first = valid[0];
        first.x = 0;
        first.y = 0;
        first.position_known = true;
        vec![first]
    };

    let min_x = normalized_outputs.iter().map(|o| o.x).min().unwrap_or(0);
    let min_y = normalized_outputs.iter().map(|o| o.y).min().unwrap_or(0);
    let max_x = normalized_outputs
        .iter()
        .map(|o| o.x + o.width)
        .max()
        .unwrap_or(1);
    let max_y = normalized_outputs
        .iter()
        .map(|o| o.y + o.height)
        .max()
        .unwrap_or(1);
    let total_w = (max_x - min_x).max(1);
    let total_h = (max_y - min_y).max(1);

    let (lx, ly) =
        target_outer_edge_point(&normalized_outputs, edge, pos, min_x, min_y, max_x, max_y);

    let x_extent = (total_w as u32)
        .saturating_mul(EXTENT_SCALE)
        .max(EXTENT_SCALE);
    let y_extent = (total_h as u32)
        .saturating_mul(EXTENT_SCALE)
        .max(EXTENT_SCALE);

    let u = ((lx - f64::from(min_x)) / f64::from(total_w)).clamp(0.0, 1.0);
    let v = ((ly - f64::from(min_y)) / f64::from(total_h)).clamp(0.0, 1.0);
    let x = (u * f64::from(x_extent))
        .round()
        .clamp(0.0, f64::from(x_extent)) as u32;
    let y = (v * f64::from(y_extent))
        .round()
        .clamp(0.0, f64::from(y_extent)) as u32;

    (x, y, x_extent, y_extent)
}

fn edge_clearance_margin(span: f64) -> f64 {
    if span >= 5.0 { 2.0 } else { span * 0.5 }
}

fn clamped_inward_offset(span: f64, nudge_px: f64) -> f64 {
    let margin = edge_clearance_margin(span);
    let safe_nudge = if nudge_px.is_finite() {
        nudge_px.max(2.0)
    } else {
        DEFAULT_ENTRY_NUDGE_PX
    };
    safe_nudge.min(span * 0.5).max(margin)
}

fn target_outer_edge_point(
    outputs: &[OutputGeometry],
    edge: Edge,
    pos: f64,
    min_x: i32,
    min_y: i32,
    max_x: i32,
    max_y: i32,
) -> (f64, f64) {
    let outer: Vec<OutputGeometry> = outputs
        .iter()
        .enumerate()
        .filter(|(idx, _)| is_outer_edge(outputs, *idx, edge))
        .map(|(_, &o)| o)
        .collect();

    if outer.is_empty() {
        let w = f64::from((max_x - min_x).max(1));
        let h = f64::from((max_y - min_y).max(1));
        let mx = edge_clearance_margin(w);
        let my = edge_clearance_margin(h);
        let ix = clamped_inward_offset(w, DEFAULT_ENTRY_NUDGE_PX);
        let iy = clamped_inward_offset(h, DEFAULT_ENTRY_NUDGE_PX);
        let along_x = (f64::from(min_x) + pos * (w - 1.0)).clamp(
            f64::from(min_x) + mx,
            (f64::from(max_x) - mx).max(f64::from(min_x) + mx),
        );
        let along_y = (f64::from(min_y) + pos * (h - 1.0)).clamp(
            f64::from(min_y) + my,
            (f64::from(max_y) - my).max(f64::from(min_y) + my),
        );
        return match edge {
            Edge::Left => (f64::from(min_x) + ix, along_y),
            Edge::Right => (
                (f64::from(max_x) - 1.0 - ix).clamp(
                    f64::from(min_x) + mx,
                    (f64::from(max_x) - mx).max(f64::from(min_x) + mx),
                ),
                along_y,
            ),
            Edge::Top => (along_x, f64::from(min_y) + iy),
            Edge::Bottom => (
                along_x,
                (f64::from(max_y) - 1.0 - iy).clamp(
                    f64::from(min_y) + my,
                    (f64::from(max_y) - my).max(f64::from(min_y) + my),
                ),
            ),
        };
    }

    match edge {
        Edge::Left => {
            let extreme = outer.iter().map(|o| o.x).min().unwrap_or(min_x);
            let seg_outputs: Vec<OutputGeometry> =
                outer.iter().copied().filter(|o| o.x == extreme).collect();
            let (seg_start, seg_end) =
                merged_span_at(seg_outputs.iter().map(|o| (o.y, o.y + o.height)));
            let span = f64::from((seg_end - seg_start).max(1));
            let my = edge_clearance_margin(span);
            let ly = (f64::from(seg_start) + pos * (span - 1.0)).clamp(
                f64::from(seg_start) + my,
                (f64::from(seg_end) - my).max(f64::from(seg_start) + my),
            );
            let target_w = seg_outputs
                .iter()
                .find(|o| ly >= f64::from(o.y) && ly < f64::from(o.y + o.height))
                .or_else(|| seg_outputs.first())
                .map_or(max_x - min_x, |o| o.width);
            let wf = f64::from(target_w.max(1));
            let mx = edge_clearance_margin(wf);
            let ix = clamped_inward_offset(wf, DEFAULT_ENTRY_NUDGE_PX);
            let lx = (f64::from(extreme) + ix).clamp(
                f64::from(extreme) + mx,
                (f64::from(extreme) + wf - mx).max(f64::from(extreme) + mx),
            );
            (lx, ly)
        }
        Edge::Right => {
            let extreme = outer.iter().map(|o| o.x + o.width).max().unwrap_or(max_x);
            let seg_outputs: Vec<OutputGeometry> = outer
                .iter()
                .copied()
                .filter(|o| o.x + o.width == extreme)
                .collect();
            let (seg_start, seg_end) =
                merged_span_at(seg_outputs.iter().map(|o| (o.y, o.y + o.height)));
            let span = f64::from((seg_end - seg_start).max(1));
            let my = edge_clearance_margin(span);
            let ly = (f64::from(seg_start) + pos * (span - 1.0)).clamp(
                f64::from(seg_start) + my,
                (f64::from(seg_end) - my).max(f64::from(seg_start) + my),
            );
            let target_w = seg_outputs
                .iter()
                .find(|o| ly >= f64::from(o.y) && ly < f64::from(o.y + o.height))
                .or_else(|| seg_outputs.first())
                .map_or(max_x - min_x, |o| o.width);
            let wf = f64::from(target_w.max(1));
            let mx = edge_clearance_margin(wf);
            let ix = clamped_inward_offset(wf, DEFAULT_ENTRY_NUDGE_PX);
            let lx = (f64::from(extreme) - 1.0 - ix).clamp(
                f64::from(extreme) - wf + mx,
                (f64::from(extreme) - mx).max(f64::from(extreme) - wf + mx),
            );
            (lx, ly)
        }
        Edge::Top => {
            let extreme = outer.iter().map(|o| o.y).min().unwrap_or(min_y);
            let seg_outputs: Vec<OutputGeometry> =
                outer.iter().copied().filter(|o| o.y == extreme).collect();
            let (seg_start, seg_end) =
                merged_span_at(seg_outputs.iter().map(|o| (o.x, o.x + o.width)));
            let span = f64::from((seg_end - seg_start).max(1));
            let mx = edge_clearance_margin(span);
            let lx = (f64::from(seg_start) + pos * (span - 1.0)).clamp(
                f64::from(seg_start) + mx,
                (f64::from(seg_end) - mx).max(f64::from(seg_start) + mx),
            );
            let target_h = seg_outputs
                .iter()
                .find(|o| lx >= f64::from(o.x) && lx < f64::from(o.x + o.width))
                .or_else(|| seg_outputs.first())
                .map_or(max_y - min_y, |o| o.height);
            let hf = f64::from(target_h.max(1));
            let my = edge_clearance_margin(hf);
            let iy = clamped_inward_offset(hf, DEFAULT_ENTRY_NUDGE_PX);
            let ly = (f64::from(extreme) + iy).clamp(
                f64::from(extreme) + my,
                (f64::from(extreme) + hf - my).max(f64::from(extreme) + my),
            );
            (lx, ly)
        }
        Edge::Bottom => {
            let extreme = outer.iter().map(|o| o.y + o.height).max().unwrap_or(max_y);
            let seg_outputs: Vec<OutputGeometry> = outer
                .iter()
                .copied()
                .filter(|o| o.y + o.height == extreme)
                .collect();
            let (seg_start, seg_end) =
                merged_span_at(seg_outputs.iter().map(|o| (o.x, o.x + o.width)));
            let span = f64::from((seg_end - seg_start).max(1));
            let mx = edge_clearance_margin(span);
            let lx = (f64::from(seg_start) + pos * (span - 1.0)).clamp(
                f64::from(seg_start) + mx,
                (f64::from(seg_end) - mx).max(f64::from(seg_start) + mx),
            );
            let target_h = seg_outputs
                .iter()
                .find(|o| lx >= f64::from(o.x) && lx < f64::from(o.x + o.width))
                .or_else(|| seg_outputs.first())
                .map_or(max_y - min_y, |o| o.height);
            let hf = f64::from(target_h.max(1));
            let my = edge_clearance_margin(hf);
            let iy = clamped_inward_offset(hf, DEFAULT_ENTRY_NUDGE_PX);
            let ly = (f64::from(extreme) - 1.0 - iy).clamp(
                f64::from(extreme) - hf + my,
                (f64::from(extreme) - my).max(f64::from(extreme) - hf + my),
            );
            (lx, ly)
        }
    }
}

fn merged_span_at(spans: impl Iterator<Item = (i32, i32)>) -> (i32, i32) {
    let mut list: Vec<(i32, i32)> = spans.collect();
    list.sort_unstable();
    let Some(&(cur_start, mut cur_end)) = list.first() else {
        return (0, 1);
    };
    for &(s, e) in &list[1..] {
        if s <= cur_end + 1 {
            cur_end = cur_end.max(e);
        } else {
            break;
        }
    }
    (cur_start, cur_end)
}

/// Computes an unlock cursor-position hint nudged inward from `edge` by
/// `nudge_px` logical pixels inside a fullscreen surface of `(width, height)`,
/// guaranteed off all four 1-pixel outer strips (including at `0.0` / `1.0`
/// corners) for any surface with `width >= 3` and `height >= 3`.
#[must_use]
pub fn inward_cursor_hint(
    edge: Edge,
    position: f64,
    width: u32,
    height: u32,
    nudge_px: f64,
) -> (f64, f64) {
    let w = f64::from(width.max(1));
    let h = f64::from(height.max(1));
    let pos = if position.is_finite() {
        position.clamp(0.0, 1.0)
    } else {
        0.5
    };
    let x_margin = edge_clearance_margin(w);
    let y_margin = edge_clearance_margin(h);
    let inward_x = clamped_inward_offset(w, nudge_px);
    let inward_y = clamped_inward_offset(h, nudge_px);

    let along_x = (pos * (w - 1.0)).clamp(x_margin, (w - x_margin).max(x_margin));
    let along_y = (pos * (h - 1.0)).clamp(y_margin, (h - y_margin).max(y_margin));

    match edge {
        Edge::Left => (inward_x, along_y),
        Edge::Right => (
            (w - 1.0 - inward_x).clamp(x_margin, (w - x_margin).max(x_margin)),
            along_y,
        ),
        Edge::Top => (along_x, inward_y),
        Edge::Bottom => (
            along_x,
            (h - 1.0 - inward_y).clamp(y_margin, (h - y_margin).max(y_margin)),
        ),
    }
}

/// Computes the unlock cursor-position hint at the center of a fullscreen grab
/// surface of `(width, height)` logical pixels.
#[must_use]
pub fn center_cursor_hint(width: u32, height: u32) -> (f64, f64) {
    let w = f64::from(width.max(1));
    let h = f64::from(height.max(1));
    (w * 0.5, h * 0.5)
}

fn trunc_clamped_i32(value: f64) -> i32 {
    let t = value.trunc();
    if t >= f64::from(i32::MAX) {
        i32::MAX
    } else if t <= f64::from(i32::MIN) {
        i32::MIN
    } else {
        t as i32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evdev_bitset_tracks_keys_and_buttons_without_allocation() {
        let mut set = EvdevBitset::new();
        assert!(set.is_empty());
        assert!(set.insert(30));
        assert!(!set.insert(30));
        assert!(set.insert(0x110));
        assert!(set.contains(30));
        assert!(set.contains(0x110));
        assert!(!set.contains(2000));

        let mut collected = Vec::new();
        set.for_each(|c| collected.push(c));
        assert_eq!(collected, vec![30, 0x110]);

        assert!(set.remove(30));
        assert!(!set.remove(30));
        assert!(!set.is_empty());
        set.clear();
        assert!(set.is_empty());
    }

    #[test]
    fn motion_accumulator_carries_fractional_remainder() {
        let mut acc = MotionAccumulator::new();
        assert_eq!(acc.push(0.4, -0.3), None);
        assert_eq!(acc.push(0.4, -0.3), None);
        assert_eq!(acc.push(0.4, -0.5), Some((1, -1)));
        // Remainder is (0.2, -0.1)
        assert_eq!(acc.push(0.85, -0.95), Some((1, -1)));
    }

    #[test]
    fn scroll_capture_prefers_value120_and_inverts_vertical_sign() {
        let mut acc = ScrollCaptureAccumulator::new();
        // Wayland downward wheel click: +120 in value120 and +15.0 in axis.
        acc.record_value120(true, 120);
        acc.record_axis(true, 15.0);
        assert_eq!(
            acc.finish_frame(),
            Some(Event::Scroll {
                vertical: -120,
                horizontal: 0,
            })
        );

        // Continuous touchpad scroll: -7.5 pixels (upward) -> +60 proto units.
        acc.record_axis(true, -7.5);
        assert_eq!(
            acc.finish_frame(),
            Some(Event::Scroll {
                vertical: 60,
                horizontal: 0,
            })
        );

        // Fractional continuous deltas accumulate across frames without loss.
        acc.record_axis(false, 0.05); // 0.4 units
        assert_eq!(acc.finish_frame(), None);
        acc.record_axis(false, 0.10); // +0.8 = 1.2 -> 1 unit right
        assert_eq!(
            acc.finish_frame(),
            Some(Event::Scroll {
                vertical: 0,
                horizontal: 1,
            })
        );
    }

    #[test]
    fn scroll_emit_accumulates_fractional_and_emits_discrete_on_full_detent() {
        let mut acc = ScrollEmitAccumulator::new();

        // Four upward quarter-detents (+30 proto -> -30 Wayland each).
        for i in 0..4 {
            let (v, h) = acc.push(30, 0);
            assert!(h.is_none());
            let step = v.unwrap();
            assert!((step.value - (-3.75)).abs() < 1e-9);
            if i < 3 {
                assert_eq!(step.discrete, None);
            } else {
                assert_eq!(step.discrete, Some(-1));
            }
        }

        // Single double-detent horizontal scroll right (+240).
        let (v, h) = acc.push(0, 240);
        assert!(v.is_none());
        let step = h.unwrap();
        assert!((step.value - 30.0).abs() < 1e-9);
        assert_eq!(step.discrete, Some(2));
    }

    #[test]
    fn multi_monitor_outer_edge_filters_interior_shared_edges() {
        let outputs = [
            OutputGeometry {
                id: 1,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                position_known: true,
            },
            OutputGeometry {
                id: 2,
                x: 1920,
                y: 0,
                width: 2560,
                height: 1440,
                position_known: true,
            },
        ];

        assert!(is_outer_edge(&outputs, 0, Edge::Left));
        assert!(!is_outer_edge(&outputs, 0, Edge::Right)); // abuts output 2
        assert!(!is_outer_edge(&outputs, 1, Edge::Left)); // abuts output 1
        assert!(is_outer_edge(&outputs, 1, Edge::Right));
        assert!(is_outer_edge(&outputs, 0, Edge::Top));
        assert!(is_outer_edge(&outputs, 1, Edge::Bottom));
    }

    fn point_on_any_outer_strip(outputs: &[OutputGeometry], lx: f64, ly: f64) -> bool {
        outputs.iter().enumerate().any(|(idx, o)| {
            let x0 = f64::from(o.x);
            let y0 = f64::from(o.y);
            let x1 = f64::from(o.x + o.width);
            let y1 = f64::from(o.y + o.height);
            if lx < x0 || lx >= x1 || ly < y0 || ly >= y1 {
                return false;
            }
            (is_outer_edge(outputs, idx, Edge::Left) && lx < x0 + 1.0)
                || (is_outer_edge(outputs, idx, Edge::Right) && lx >= x1 - 1.0)
                || (is_outer_edge(outputs, idx, Edge::Top) && ly < y0 + 1.0)
                || (is_outer_edge(outputs, idx, Edge::Bottom) && ly >= y1 - 1.0)
        })
    }

    fn point_inside_some_output(outputs: &[OutputGeometry], lx: f64, ly: f64) -> bool {
        outputs.iter().any(|o| {
            let x0 = f64::from(o.x);
            let y0 = f64::from(o.y);
            let x1 = f64::from(o.x + o.width);
            let y1 = f64::from(o.y + o.height);
            lx >= x0 && lx < x1 && ly >= y0 && ly < y1
        })
    }

    #[test]
    fn edge_position_and_inward_hint_stay_in_bounds_and_off_all_strips() {
        assert!((edge_position_ratio(Edge::Right, 0.0, 540.0, 1, 1080) - 0.5).abs() < 1e-9);
        assert!((edge_position_ratio(Edge::Top, 480.0, 0.0, 1920, 1) - 0.25).abs() < 1e-9);

        let (hx, hy) = inward_cursor_hint(Edge::Right, 0.5, 1920, 1080, 8.0);
        assert!((hx - 1911.0).abs() < 1e-9);
        assert!((hy - 539.5).abs() < 1e-9);

        // Corners (position 0.0 / 1.0) and extreme nudge values never land on any 1px strip.
        for &(w, h) in &[
            (1920u32, 1080u32),
            (1280, 720),
            (1080, 1920),
            (10, 10),
            (3, 3),
        ] {
            for &edge in &[Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
                for &pos in &[0.0, 0.0001, 0.5, 0.9999, 1.0, f64::NAN] {
                    for &nudge in &[0.0, 1.0, 8.0, 100.0, f64::NAN] {
                        let (x, y) = inward_cursor_hint(edge, pos, w, h, nudge);
                        let wf = f64::from(w);
                        let hf = f64::from(h);
                        assert!(x >= 1.0 && x < wf - 1.0, "x={x} on strip for {w}x{h}");
                        assert!(y >= 1.0 && y < hf - 1.0, "y={y} on strip for {w}x{h}");
                    }
                }
            }
        }
    }

    #[test]
    fn virtual_pointer_edge_coords_maps_single_and_multi_output_correctly() {
        let single = [OutputGeometry {
            id: 1,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            position_known: true,
        }];
        let (x, y, xe, ye) = virtual_pointer_edge_coords(&single, Edge::Left, 0.5);
        assert_eq!(xe, 1920 * 256);
        assert_eq!(ye, 1080 * 256);
        // Logical x sits 8px inward (off the 1px Left strip [0, 1)), logical y near 540.0.
        let lx = (f64::from(x) / f64::from(xe)) * 1920.0;
        let ly = (f64::from(y) / f64::from(ye)) * 1080.0;
        assert!(
            (lx - 8.0).abs() < 0.05,
            "expected left entry 8px inward, got {lx}"
        );
        assert!((ly - 540.0).abs() < 1.0, "expected y ~ 540, got {ly}");
        assert!(!point_on_any_outer_strip(&single, lx, ly));

        // Heterogeneous dual-monitor setup: Mon1 (0,0,1920,1080) + Mon2 (1920,0,2560,1440).
        let dual = [
            OutputGeometry {
                id: 1,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                position_known: true,
            },
            OutputGeometry {
                id: 2,
                x: 1920,
                y: 0,
                width: 2560,
                height: 1440,
                position_known: true,
            },
        ];
        // Bottom edge exists only on Mon2 ([1920, 4480) at y = 1440); ratio 0.5 -> x ~ 3200, y ~ 1431.
        let (bx, by, bxe, bye) = virtual_pointer_edge_coords(&dual, Edge::Bottom, 0.5);
        let blx = (f64::from(bx) / f64::from(bxe)) * 4480.0;
        let bly = (f64::from(by) / f64::from(bye)) * 1440.0;
        assert!((blx - 3200.0).abs() < 1.5, "expected x ~ 3200, got {blx}");
        assert!(
            (bly - 1431.0).abs() < 0.05,
            "expected bottom entry 8px inward from 1439, got {bly}"
        );
        assert!(!point_on_any_outer_strip(&dual, blx, bly));

        // Left edge exists on Mon1 ([0, 1080) at x = 0); ratio 0.5 -> y ~ 540 (not 720!), x ~ 8.
        let (lx_i, ly_i, lxe, lye) = virtual_pointer_edge_coords(&dual, Edge::Left, 0.5);
        let llx = (f64::from(lx_i) / f64::from(lxe)) * 4480.0;
        let lly = (f64::from(ly_i) / f64::from(lye)) * 1440.0;
        assert!((llx - 8.0).abs() < 0.05);
        assert!((lly - 540.0).abs() < 1.0, "expected y ~ 540, got {lly}");
        assert!(!point_on_any_outer_strip(&dual, llx, lly));
    }

    #[test]
    fn placement_never_lands_on_strip_across_multi_monitor_layouts_and_scales() {
        let layouts: Vec<Vec<OutputGeometry>> = vec![
            // Fractional 1.5x scaled 4K (2560x1440 logical) + portrait 1080p at 1.25x (864x1536).
            vec![
                OutputGeometry {
                    id: 1,
                    x: 0,
                    y: 0,
                    width: 2560,
                    height: 1440,
                    position_known: true,
                },
                OutputGeometry {
                    id: 2,
                    x: 2560,
                    y: -96,
                    width: 864,
                    height: 1536,
                    position_known: true,
                },
            ],
            // Negative left monitor at 2x (1920x1080) + 1.75x right monitor (2194x1234).
            vec![
                OutputGeometry {
                    id: 10,
                    x: -1920,
                    y: 200,
                    width: 1920,
                    height: 1080,
                    position_known: true,
                },
                OutputGeometry {
                    id: 20,
                    x: 0,
                    y: 0,
                    width: 2194,
                    height: 1234,
                    position_known: true,
                },
            ],
            // Stacked vertical monitors of different widths.
            vec![
                OutputGeometry {
                    id: 1,
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    position_known: true,
                },
                OutputGeometry {
                    id: 2,
                    x: 0,
                    y: 1080,
                    width: 1280,
                    height: 720,
                    position_known: true,
                },
            ],
        ];

        for outputs in &layouts {
            let min_x = outputs.iter().map(|o| o.x).min().unwrap();
            let min_y = outputs.iter().map(|o| o.y).min().unwrap();
            let max_x = outputs.iter().map(|o| o.x + o.width).max().unwrap();
            let max_y = outputs.iter().map(|o| o.y + o.height).max().unwrap();
            let total_w = f64::from(max_x - min_x);
            let total_h = f64::from(max_y - min_y);

            for &edge in &[Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
                for &pos in &[0.0, 0.0001, 0.25, 0.5, 0.75, 0.9999, 1.0, f64::NAN] {
                    let (vx, vy, xe, ye) = virtual_pointer_edge_coords(outputs, edge, pos);
                    let lx = f64::from(min_x) + (f64::from(vx) / f64::from(xe)) * total_w;
                    let ly = f64::from(min_y) + (f64::from(vy) / f64::from(ye)) * total_h;
                    assert!(
                        point_inside_some_output(outputs, lx, ly),
                        "placement ({lx}, {ly}) fell outside outputs for {edge:?} pos={pos}"
                    );
                    assert!(
                        !point_on_any_outer_strip(outputs, lx, ly),
                        "placement ({lx}, {ly}) landed on outer strip for {edge:?} pos={pos}"
                    );
                }
            }

            // Also verify return hints (both inward and center) on each scaled output.
            for o in outputs {
                let w = o.width as u32;
                let h = o.height as u32;
                let (cx, cy) = center_cursor_hint(w, h);
                assert!(cx >= 1.0 && cx < f64::from(w) - 1.0);
                assert!(cy >= 1.0 && cy < f64::from(h) - 1.0);

                for &edge in &[Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
                    for &pos in &[0.0, 0.0001, 0.5, 0.9999, 1.0] {
                        let (hx, hy) = inward_cursor_hint(edge, pos, w, h, 8.0);
                        let gx = f64::from(o.x) + hx;
                        let gy = f64::from(o.y) + hy;
                        assert!(
                            !point_on_any_outer_strip(outputs, gx, gy),
                            "return hint ({gx}, {gy}) landed on strip for output {} {edge:?} pos={pos}",
                            o.id
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn center_cursor_hint_computes_output_midpoint() {
        assert_eq!(center_cursor_hint(1920, 1080), (960.0, 540.0));
        assert_eq!(center_cursor_hint(2560, 1440), (1280.0, 720.0));
        assert_eq!(center_cursor_hint(1366, 768), (683.0, 384.0));
        assert_eq!(center_cursor_hint(0, 0), (0.5, 0.5));
    }
}
