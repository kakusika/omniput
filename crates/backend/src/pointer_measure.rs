//! Pointer speed measurement tap, correlation analyzer, speed bucketing,
//! acceleration verdict, and read-only OS pointer settings types.
//!
//! # Speed Buckets & Verdict Rule
//!
//! Each valid correlated motion sample is classified by its 2D input speed
//! `hypot(dx, dy) / dt_ms` (in counts per millisecond) into four buckets:
//!
//! - `slow (<0.5)`: `[0.0, 0.5)` counts/ms
//! - `medium (0.5-2.0)`: `[0.5, 2.0)` counts/ms
//! - `fast (2.0-5.0)`: `[2.0, 5.0)` counts/ms
//! - `very fast (>=5.0)`: `[5.0, +inf)` counts/ms
//!
//! Within each bucket, per-axis ratios are computed as
//! `sum(|delta_px|) / sum(|delta_counts|)` (preventing single-frame rounding
//! artifacts from distorting slow moves).
//!
//! Across populated buckets (those with at least [`MIN_BUCKET_SAMPLES`] = 3
//! samples, falling back to `>= 1` if fewer than two buckets reach 3):
//!
//! - If fewer than 2 buckets have samples, the verdict is
//!   [`AccelVerdict::InsufficientData`].
//! - Otherwise let `min_r` and `max_r` be the minimum and maximum overall
//!   `pixels / count` ratio across populated buckets. If
//!   `(max_r - min_r) / min_r <= ACCEL_FLAT_TOLERANCE` (`0.15`, i.e., 15%),
//!   the verdict is [`AccelVerdict::NoAcceleration`]; otherwise it is
//!   [`AccelVerdict::AccelerationApplied`] with the lowest-speed populated
//!   bucket ratio as `slow_px_per_count` and the highest-speed populated bucket
//!   ratio as `fast_px_per_count`.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use crate::Edge;

/// Fixed capacity of each SPSC ring inside [`PointerMeasureTap`] (power of two).
pub const MEASURE_RING_CAPACITY: usize = 4096;

/// Relative ratio spread tolerance (`15%`) below which the pointer response
/// across speed buckets is classified as [`AccelVerdict::NoAcceleration`].
pub const ACCEL_FLAT_TOLERANCE: f64 = 0.15;

/// Preferred minimum number of samples before a speed bucket is treated as
/// statistically populated for the acceleration verdict.
pub const MIN_BUCKET_SAMPLES: u64 = 3;

const BURST_GAP_NS: u64 = 100_000_000; // 100 ms
const DEFAULT_SINGLE_EVENT_DT_NS: u64 = 8_000_000; // 8 ms (125 Hz baseline)
const MIN_DT_MS: f64 = 0.5;
const STALL_DISCARD_NS: u64 = 250_000_000; // 250 ms

const TAG_EMIT_MOTION: u64 = 1;
const TAG_EMIT_RESET: u64 = 2;
const TAG_EMIT_ANCHOR: u64 = 3;

/// Descriptor of an active screen output / monitor in the OS's cursor space.
#[derive(Debug, Clone, PartialEq)]
pub struct ScreenOutput {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub scale: f64,
    pub dpi: u32,
    pub primary: bool,
}

impl ScreenOutput {
    /// Returns `true` if `(px, py)` lies inside `[x, x + width) x [y, y + height)`.
    #[must_use]
    pub const fn contains(&self, px: i32, py: i32) -> bool {
        self.width > 0
            && self.height > 0
            && px >= self.x
            && px < self.x.saturating_add(self.width)
            && py >= self.y
            && py < self.y.saturating_add(self.height)
    }

    /// Returns `true` if `width > 0 && height > 0`.
    #[must_use]
    pub const fn is_valid(&self) -> bool {
        self.width > 0 && self.height > 0
    }
}

/// Read-only per-device Hyprland pointer configuration entry.
#[derive(Debug, Clone, PartialEq)]
pub struct HyprlandDevicePointer {
    pub name: String,
    pub default_speed: Option<f64>,
    pub sensitivity: Option<f64>,
    pub accel_profile: Option<String>,
}

/// Read-only Hyprland pointer settings read from Hyprland IPC.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HyprlandPointerSettings {
    pub sensitivity: Option<f64>,
    pub accel_profile: Option<String>,
    pub devices: Vec<HyprlandDevicePointer>,
}

/// Read-only Windows pointer settings read via `SystemParametersInfoW`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WindowsPointerSettings {
    /// Pointer speed slider (`1..=20`, default `10`, `SPI_GETMOUSESPEED`).
    pub speed: u32,
    /// Whether "Enhance pointer precision" is enabled (`SPI_GETMOUSE` flag).
    pub enhance_pointer_precision: bool,
    pub threshold1: i32,
    pub threshold2: i32,
}

/// Live, read-only OS pointer settings for a PC.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct OsPointerSettings {
    pub os: String,
    pub windows: Option<WindowsPointerSettings>,
    pub hyprland: Option<HyprlandPointerSettings>,
}

/// Combined live pointer settings and screen output layout for a PC.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PointerEnvironment {
    pub settings: OsPointerSettings,
    pub outputs: Vec<ScreenOutput>,
}

/// Sample recorded on the emit path while a measurement is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmitSample {
    Motion { t_ns: u64, dx: i32, dy: i32 },
    Reset { t_ns: u64 },
    Anchor { t_ns: u64, x: i32, y: i32 },
}

impl EmitSample {
    #[must_use]
    pub const fn t_ns(self) -> u64 {
        match self {
            Self::Motion { t_ns, .. } | Self::Reset { t_ns } | Self::Anchor { t_ns, .. } => t_ns,
        }
    }
}

/// Cursor position observation recorded during a measurement window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PosSample {
    pub t_ns: u64,
    pub x: i32,
    pub y: i32,
}

struct AtomicSlot {
    w0: AtomicU64,
    w1: AtomicU64,
}

impl AtomicSlot {
    fn new() -> Self {
        Self {
            w0: AtomicU64::new(0),
            w1: AtomicU64::new(0),
        }
    }
}

struct AtomicSampleRing {
    slots: Box<[AtomicSlot]>,
    head: AtomicUsize,
    tail: AtomicUsize,
}

impl AtomicSampleRing {
    fn new() -> Self {
        let mut vec = Vec::with_capacity(MEASURE_RING_CAPACITY);
        for _ in 0..MEASURE_RING_CAPACITY {
            vec.push(AtomicSlot::new());
        }
        Self {
            slots: vec.into_boxed_slice(),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
        }
    }

    fn push_raw(&self, w0: u64, w1: u64) -> bool {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        if tail.wrapping_sub(head) >= MEASURE_RING_CAPACITY {
            return false;
        }
        let slot = &self.slots[tail & (MEASURE_RING_CAPACITY - 1)];
        slot.w0.store(w0, Ordering::Relaxed);
        slot.w1.store(w1, Ordering::Relaxed);
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        true
    }

    fn pop_raw(&self) -> Option<(u64, u64)> {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        if head == tail {
            return None;
        }
        let slot = &self.slots[head & (MEASURE_RING_CAPACITY - 1)];
        let w0 = slot.w0.load(Ordering::Relaxed);
        let w1 = slot.w1.load(Ordering::Relaxed);
        self.head.store(head.wrapping_add(1), Ordering::Release);
        Some((w0, w1))
    }

    fn clear_consumer(&self) {
        let tail = self.tail.load(Ordering::Acquire);
        self.head.store(tail, Ordering::Release);
    }
}

const fn pack_i32_pair(a: i32, b: i32) -> u64 {
    ((a as u32 as u64) << 32) | (b as u32 as u64)
}

const fn unpack_i32_pair(packed: u64) -> (i32, i32) {
    let a = (packed >> 32) as u32 as i32;
    let b = packed as u32 as i32;
    (a, b)
}

const fn encode_tag_time(tag: u64, t_ns: u64) -> u64 {
    (t_ns << 2) | (tag & 0b11)
}

const fn decode_tag_time(w0: u64) -> (u64, u64) {
    (w0 & 0b11, w0 >> 2)
}

/// Preallocated, lock-free, allocation-free tap bridging the input emit/capture
/// threads and the measurement analyzer.
///
/// When [`PointerMeasureTap::is_active`] is `false`, hot-path checks perform
/// only a single relaxed atomic boolean load.
pub struct PointerMeasureTap {
    active: AtomicBool,
    epoch: Instant,
    start_ns: AtomicU64,
    emit_seq: AtomicU64,
    emit_ring: AtomicSampleRing,
    pos_ring: AtomicSampleRing,
}

impl Default for PointerMeasureTap {
    fn default() -> Self {
        Self::new()
    }
}

impl PointerMeasureTap {
    /// Allocates a new inactive tap with preallocated SPSC sample rings.
    #[must_use]
    pub fn new() -> Self {
        Self {
            active: AtomicBool::new(false),
            epoch: Instant::now(),
            start_ns: AtomicU64::new(0),
            emit_seq: AtomicU64::new(0),
            emit_ring: AtomicSampleRing::new(),
            pos_ring: AtomicSampleRing::new(),
        }
    }

    /// Returns `true` while a pointer measurement window is running.
    #[inline]
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// Monotonic counter incremented on every emit-side sample while active.
    #[inline]
    #[must_use]
    pub fn emit_seq(&self) -> u64 {
        self.emit_seq.load(Ordering::Acquire)
    }

    #[inline]
    fn now_ns(&self) -> u64 {
        self.epoch.elapsed().as_nanos().min(0x3FFF_FFFF_FFFF_FFFF) as u64
    }

    /// Begins a measurement window, clearing any stale samples from previous runs.
    pub fn begin(&self) {
        self.active.store(false, Ordering::Release);
        self.emit_ring.clear_consumer();
        self.pos_ring.clear_consumer();
        self.start_ns.store(self.now_ns(), Ordering::Release);
        self.active.store(true, Ordering::Release);
    }

    /// Stops recording new samples into the tap.
    pub fn end(&self) {
        self.active.store(false, Ordering::Release);
    }

    /// Records an injected relative pointer motion without blocking or allocating.
    #[inline]
    pub fn push_emit_motion(&self, dx: i32, dy: i32) {
        if !self.is_active() || (dx == 0 && dy == 0) {
            return;
        }
        let t_ns = self.now_ns();
        self.emit_ring.push_raw(
            encode_tag_time(TAG_EMIT_MOTION, t_ns),
            pack_i32_pair(dx, dy),
        );
        self.emit_seq.fetch_add(1, Ordering::Release);
    }

    /// Records a cursor discontinuity (e.g. `place_cursor` teleport) on the emit path.
    #[inline]
    pub fn push_emit_reset(&self) {
        if !self.is_active() {
            return;
        }
        let t_ns = self.now_ns();
        self.emit_ring
            .push_raw(encode_tag_time(TAG_EMIT_RESET, t_ns), 0);
        self.emit_seq.fetch_add(1, Ordering::Release);
    }

    /// Records a known cursor coordinate anchor (e.g. right after `SetCursorPos`).
    #[inline]
    pub fn push_emit_anchor(&self, x: i32, y: i32) {
        if !self.is_active() {
            return;
        }
        let t_ns = self.now_ns();
        self.emit_ring
            .push_raw(encode_tag_time(TAG_EMIT_ANCHOR, t_ns), pack_i32_pair(x, y));
        self.emit_seq.fetch_add(1, Ordering::Release);
    }

    /// Records an observed cursor position without blocking or allocating.
    #[inline]
    pub fn push_position(&self, x: i32, y: i32) {
        if !self.is_active() {
            return;
        }
        let t_ns = self.now_ns();
        self.pos_ring
            .push_raw(encode_tag_time(TAG_EMIT_MOTION, t_ns), pack_i32_pair(x, y));
    }

    /// Drains newly buffered emit and position samples into caller-provided `Vec`s.
    pub fn drain_into(&self, emits: &mut Vec<EmitSample>, positions: &mut Vec<PosSample>) {
        let min_t = self.start_ns.load(Ordering::Acquire);
        while let Some((w0, w1)) = self.emit_ring.pop_raw() {
            let (tag, t_ns) = decode_tag_time(w0);
            if t_ns < min_t {
                continue;
            }
            let (a, b) = unpack_i32_pair(w1);
            match tag {
                TAG_EMIT_MOTION => emits.push(EmitSample::Motion { t_ns, dx: a, dy: b }),
                TAG_EMIT_RESET => emits.push(EmitSample::Reset { t_ns }),
                TAG_EMIT_ANCHOR => emits.push(EmitSample::Anchor { t_ns, x: a, y: b }),
                _ => {}
            }
        }
        while let Some((w0, w1)) = self.pos_ring.pop_raw() {
            let (_tag, t_ns) = decode_tag_time(w0);
            if t_ns < min_t {
                continue;
            }
            let (x, y) = unpack_i32_pair(w1);
            positions.push(PosSample { t_ns, x, y });
        }
    }
}

/// Speed bucket definition (`[min_cps, max_cps)` in counts per millisecond).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpeedBucketSpec {
    pub label: &'static str,
    pub min_cps: f64,
    pub max_cps: Option<f64>,
}

/// The four documented input-speed buckets in counts per millisecond.
pub const SPEED_BUCKETS: [SpeedBucketSpec; 4] = [
    SpeedBucketSpec {
        label: "slow (<0.5)",
        min_cps: 0.0,
        max_cps: Some(0.5),
    },
    SpeedBucketSpec {
        label: "medium (0.5-2.0)",
        min_cps: 0.5,
        max_cps: Some(2.0),
    },
    SpeedBucketSpec {
        label: "fast (2.0-5.0)",
        min_cps: 2.0,
        max_cps: Some(5.0),
    },
    SpeedBucketSpec {
        label: "very fast (>=5.0)",
        min_cps: 5.0,
        max_cps: None,
    },
];

/// Returns the bucket index in [`SPEED_BUCKETS`] for `speed_cps` (counts/ms).
#[must_use]
pub fn bucket_index_for_speed(speed_cps: f64) -> usize {
    if !speed_cps.is_finite() || speed_cps < 0.5 {
        0
    } else if speed_cps < 2.0 {
        1
    } else if speed_cps < 5.0 {
        2
    } else {
        3
    }
}

/// Per-bucket measurement statistics.
#[derive(Debug, Clone, PartialEq)]
pub struct PointerSpeedBucketStats {
    pub label: String,
    pub min_cps: f64,
    pub max_cps: Option<f64>,
    pub sample_count: u64,
    pub x_samples: u64,
    pub y_samples: u64,
    pub x_px_per_count: Option<f64>,
    pub y_px_per_count: Option<f64>,
    pub overall_px_per_count: Option<f64>,
}

/// Verdict comparing pixels-per-count across speed buckets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccelVerdict {
    NoAcceleration,
    AccelerationApplied,
    InsufficientData,
}

/// Completed measurement report for a measuring window.
#[derive(Debug, Clone, PartialEq)]
pub struct PointerMeasureReport {
    pub duration_ms: u32,
    pub total_samples: u64,
    pub excluded_clamped_samples: u64,
    pub buckets: Vec<PointerSpeedBucketStats>,
    pub verdict: AccelVerdict,
    pub slow_px_per_count: Option<f64>,
    pub fast_px_per_count: Option<f64>,
    pub tolerance_ratio: f64,
    pub outputs: Vec<ScreenOutput>,
}

#[derive(Debug, Clone, Copy, Default)]
struct BucketAccum {
    sample_count: u64,
    x_samples: u64,
    y_samples: u64,
    sum_abs_dx: f64,
    sum_abs_dpx: f64,
    sum_abs_dy: f64,
    sum_abs_dpy: f64,
    sum_input_dist: f64,
    sum_pixel_dist: f64,
}

/// Stateful correlator consuming [`EmitSample`] and [`PosSample`] streams and
/// producing a [`PointerMeasureReport`].
#[derive(Debug, Default)]
pub struct PointerMeasureAnalyzer {
    emits: VecDeque<EmitSample>,
    positions: VecDeque<PosSample>,
    prev_pos: Option<(i32, i32)>,
    prev_sample_end_ns: Option<u64>,
    accum_dx: i64,
    accum_dy: i64,
    accum_abs_dx: i64,
    accum_abs_dy: i64,
    accum_t_start_ns: Option<u64>,
    accum_t_end_ns: u64,
    buckets: [BucketAccum; 4],
    excluded_clamped_samples: u64,
}

impl PointerMeasureAnalyzer {
    /// Creates an empty analyzer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn clear_accum(&mut self) {
        self.accum_dx = 0;
        self.accum_dy = 0;
        self.accum_abs_dx = 0;
        self.accum_abs_dy = 0;
        self.accum_t_start_ns = None;
        self.accum_t_end_ns = 0;
    }

    /// Drains ready samples from `tap` and correlates them against `outputs`.
    pub fn ingest_from_tap(&mut self, tap: &PointerMeasureTap, outputs: &[ScreenOutput]) {
        let mut new_emits = Vec::new();
        let mut new_pos = Vec::new();
        tap.drain_into(&mut new_emits, &mut new_pos);
        self.ingest(&new_emits, &new_pos, outputs);
    }

    /// Correlates newly arrived `new_emits` and `new_positions` against `outputs`.
    pub fn ingest(
        &mut self,
        new_emits: &[EmitSample],
        new_positions: &[PosSample],
        outputs: &[ScreenOutput],
    ) {
        self.emits.extend(new_emits.iter().copied());
        self.positions.extend(new_positions.iter().copied());

        while let Some(&pos) = self.positions.front() {
            while let Some(&em) = self.emits.front() {
                if em.t_ns() > pos.t_ns {
                    break;
                }
                self.emits.pop_front();
                match em {
                    EmitSample::Reset { .. } => {
                        self.clear_accum();
                        self.prev_pos = None;
                        self.prev_sample_end_ns = None;
                    }
                    EmitSample::Anchor { x, y, .. } => {
                        self.clear_accum();
                        self.prev_pos = Some((x, y));
                        self.prev_sample_end_ns = None;
                    }
                    EmitSample::Motion { t_ns, dx, dy } => {
                        if self.prev_pos.is_none() {
                            continue;
                        }
                        if self.accum_t_start_ns.is_none() {
                            self.accum_t_start_ns = Some(t_ns);
                        }
                        self.accum_t_end_ns = t_ns;
                        self.accum_dx += i64::from(dx);
                        self.accum_dy += i64::from(dy);
                        self.accum_abs_dx += i64::from(dx).abs();
                        self.accum_abs_dy += i64::from(dy).abs();
                    }
                }
            }

            self.positions.pop_front();
            let Some((prev_x, prev_y)) = self.prev_pos else {
                self.prev_pos = Some((pos.x, pos.y));
                continue;
            };

            if self.accum_abs_dx == 0 && self.accum_abs_dy == 0 {
                self.prev_pos = Some((pos.x, pos.y));
                continue;
            }

            // Direction reversal inside a single position-sampling interval
            // cancels net displacement; drop the interval and re-anchor cleanly.
            if self.accum_dx.abs() < self.accum_abs_dx || self.accum_dy.abs() < self.accum_abs_dy {
                self.clear_accum();
                self.prev_pos = Some((pos.x, pos.y));
                self.prev_sample_end_ns = None;
                continue;
            }

            let dpx = i64::from(pos.x) - i64::from(prev_x);
            let dpy = i64::from(pos.y) - i64::from(prev_y);

            if is_move_edge_clamped(
                outputs,
                (prev_x, prev_y),
                (pos.x, pos.y),
                self.accum_dx,
                self.accum_dy,
            ) {
                self.excluded_clamped_samples += 1;
                let t_end = self.accum_t_end_ns;
                self.clear_accum();
                self.prev_pos = Some((pos.x, pos.y));
                self.prev_sample_end_ns = Some(t_end);
                continue;
            }

            if dpx == 0 && dpy == 0 {
                // Sub-pixel move or compositor frame lag: carry pending counts
                // into the next position update unless stalled well past burst gap.
                if let Some(t_start) = self.accum_t_start_ns
                    && pos.t_ns.saturating_sub(t_start) > STALL_DISCARD_NS
                {
                    self.clear_accum();
                    self.prev_sample_end_ns = None;
                }
                continue;
            }

            let t_first = self.accum_t_start_ns.unwrap_or(self.accum_t_end_ns);
            let t_end = self.accum_t_end_ns;
            let dt_ns = match self.prev_sample_end_ns {
                Some(prev_end)
                    if t_end > prev_end && t_first.saturating_sub(prev_end) <= BURST_GAP_NS =>
                {
                    t_end - prev_end
                }
                _ => {
                    if t_end > t_first {
                        t_end - t_first + DEFAULT_SINGLE_EVENT_DT_NS
                    } else {
                        DEFAULT_SINGLE_EVENT_DT_NS
                    }
                }
            };
            let dt_ms = (dt_ns as f64 / 1_000_000.0).max(MIN_DT_MS);

            let input_dist =
                ((self.accum_dx as f64).powi(2) + (self.accum_dy as f64).powi(2)).sqrt();
            let pixel_dist = ((dpx as f64).powi(2) + (dpy as f64).powi(2)).sqrt();
            if input_dist > 0.0 {
                let speed_cps = input_dist / dt_ms;
                let idx = bucket_index_for_speed(speed_cps);
                let b = &mut self.buckets[idx];
                b.sample_count += 1;
                b.sum_input_dist += input_dist;
                b.sum_pixel_dist += pixel_dist;
                if self.accum_dx != 0 {
                    b.x_samples += 1;
                    b.sum_abs_dx += self.accum_abs_dx as f64;
                    b.sum_abs_dpx += dpx.abs() as f64;
                }
                if self.accum_dy != 0 {
                    b.y_samples += 1;
                    b.sum_abs_dy += self.accum_abs_dy as f64;
                    b.sum_abs_dpy += dpy.abs() as f64;
                }
            }

            self.clear_accum();
            self.prev_pos = Some((pos.x, pos.y));
            self.prev_sample_end_ns = Some(t_end);
        }
    }

    /// Finalizes the measurement into a [`PointerMeasureReport`].
    #[must_use]
    pub fn finalize(&self, duration_ms: u32, outputs: Vec<ScreenOutput>) -> PointerMeasureReport {
        let mut buckets = Vec::with_capacity(SPEED_BUCKETS.len());
        let mut total_samples = 0u64;

        for (spec, acc) in SPEED_BUCKETS.iter().zip(self.buckets.iter()) {
            total_samples += acc.sample_count;
            let x_px_per_count = (acc.sum_abs_dx > 0.0).then(|| acc.sum_abs_dpx / acc.sum_abs_dx);
            let y_px_per_count = (acc.sum_abs_dy > 0.0).then(|| acc.sum_abs_dpy / acc.sum_abs_dy);
            let overall_px_per_count =
                (acc.sum_input_dist > 0.0).then(|| acc.sum_pixel_dist / acc.sum_input_dist);

            buckets.push(PointerSpeedBucketStats {
                label: spec.label.to_string(),
                min_cps: spec.min_cps,
                max_cps: spec.max_cps,
                sample_count: acc.sample_count,
                x_samples: acc.x_samples,
                y_samples: acc.y_samples,
                x_px_per_count,
                y_px_per_count,
                overall_px_per_count,
            });
        }

        let populated: Vec<(usize, f64)> = {
            let strict: Vec<(usize, f64)> = buckets
                .iter()
                .enumerate()
                .filter_map(|(i, b)| {
                    (b.sample_count >= MIN_BUCKET_SAMPLES)
                        .then_some(b.overall_px_per_count.map(|r| (i, r)))
                        .flatten()
                })
                .collect();
            if strict.len() >= 2 {
                strict
            } else {
                buckets
                    .iter()
                    .enumerate()
                    .filter_map(|(i, b)| {
                        (b.sample_count >= 1)
                            .then_some(b.overall_px_per_count.map(|r| (i, r)))
                            .flatten()
                    })
                    .collect()
            }
        };

        let (verdict, slow_px_per_count, fast_px_per_count) = if populated.len() < 2 {
            let single = populated.first().map(|&(_, r)| r);
            (AccelVerdict::InsufficientData, single, None)
        } else {
            let slow_r = populated.first().unwrap().1;
            let fast_r = populated.last().unwrap().1;
            let min_r = populated
                .iter()
                .map(|&(_, r)| r)
                .fold(f64::INFINITY, f64::min);
            let max_r = populated.iter().map(|&(_, r)| r).fold(0.0_f64, f64::max);
            let spread = if min_r > 0.0 {
                (max_r - min_r) / min_r
            } else {
                0.0
            };
            let v = if spread <= ACCEL_FLAT_TOLERANCE {
                AccelVerdict::NoAcceleration
            } else {
                AccelVerdict::AccelerationApplied
            };
            (v, Some(slow_r), Some(fast_r))
        };

        PointerMeasureReport {
            duration_ms,
            total_samples,
            excluded_clamped_samples: self.excluded_clamped_samples,
            buckets,
            verdict,
            slow_px_per_count,
            fast_px_per_count,
            tolerance_ratio: ACCEL_FLAT_TOLERANCE,
            outputs,
        }
    }
}

/// Returns `true` if `edge` of `outputs[idx]` at `(x, y)` lies on the outer
/// desktop perimeter (no other valid output covers 1px beyond that edge).
#[must_use]
pub fn is_outer_edge_at(outputs: &[ScreenOutput], idx: usize, edge: Edge, x: i32, y: i32) -> bool {
    let Some(cur) = outputs.get(idx) else {
        return false;
    };
    if !cur.is_valid() {
        return false;
    }
    let cx = x.clamp(cur.x, cur.x + cur.width - 1);
    let cy = y.clamp(cur.y, cur.y + cur.height - 1);
    let (probe_x, probe_y) = match edge {
        Edge::Left => (cur.x.saturating_sub(1), cy),
        Edge::Right => (cur.x + cur.width, cy),
        Edge::Top => (cx, cur.y.saturating_sub(1)),
        Edge::Bottom => (cx, cur.y + cur.height),
    };
    !outputs
        .iter()
        .enumerate()
        .any(|(other_idx, other)| other_idx != idx && other.contains(probe_x, probe_y))
}

fn find_output_for_point(outputs: &[ScreenOutput], x: i32, y: i32) -> Option<usize> {
    if let Some(idx) = outputs.iter().position(|o| o.contains(x, y)) {
        return Some(idx);
    }
    let mut best: Option<(usize, i64)> = None;
    for (idx, o) in outputs.iter().enumerate() {
        if !o.is_valid() {
            continue;
        }
        let cx = x.clamp(o.x, o.x + o.width - 1);
        let cy = y.clamp(o.y, o.y + o.height - 1);
        let dx = i64::from(x) - i64::from(cx);
        let dy = i64::from(y) - i64::from(cy);
        let d2 = dx * dx + dy * dy;
        if best.is_none_or(|(_, bd)| d2 < bd) {
            best = Some((idx, d2));
        }
    }
    best.map(|(idx, _)| idx)
}

/// Returns `true` if a relative move `(dx, dy)` moving from `prev` to `cur`
/// touched or stayed clamped against an outer screen boundary on `outputs`.
#[must_use]
pub fn is_move_edge_clamped(
    outputs: &[ScreenOutput],
    prev: (i32, i32),
    cur: (i32, i32),
    dx: i64,
    dy: i64,
) -> bool {
    if outputs.is_empty() {
        return false;
    }
    let Some(idx) = find_output_for_point(outputs, cur.0, cur.1) else {
        return false;
    };
    let out = &outputs[idx];
    let left_edge = out.x;
    let right_edge = out.x + out.width - 1;
    let top_edge = out.y;
    let bottom_edge = out.y + out.height - 1;

    if dx < 0 && cur.0 <= left_edge && is_outer_edge_at(outputs, idx, Edge::Left, cur.0, cur.1) {
        return true;
    }
    if dx > 0 && cur.0 >= right_edge && is_outer_edge_at(outputs, idx, Edge::Right, cur.0, cur.1) {
        return true;
    }
    if dy < 0 && cur.1 <= top_edge && is_outer_edge_at(outputs, idx, Edge::Top, cur.0, cur.1) {
        return true;
    }
    if dy > 0 && cur.1 >= bottom_edge && is_outer_edge_at(outputs, idx, Edge::Bottom, cur.0, cur.1)
    {
        return true;
    }

    // Also check if `prev` was already clamped on an outer edge and `dx`/`dy` pushed into it.
    if let Some(prev_idx) = find_output_for_point(outputs, prev.0, prev.1) {
        let pout = &outputs[prev_idx];
        if dx < 0
            && prev.0 <= pout.x
            && is_outer_edge_at(outputs, prev_idx, Edge::Left, prev.0, prev.1)
        {
            return true;
        }
        if dx > 0
            && prev.0 >= pout.x + pout.width - 1
            && is_outer_edge_at(outputs, prev_idx, Edge::Right, prev.0, prev.1)
        {
            return true;
        }
        if dy < 0
            && prev.1 <= pout.y
            && is_outer_edge_at(outputs, prev_idx, Edge::Top, prev.0, prev.1)
        {
            return true;
        }
        if dy > 0
            && prev.1 >= pout.y + pout.height - 1
            && is_outer_edge_at(outputs, prev_idx, Edge::Bottom, prev.0, prev.1)
        {
            return true;
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn single_1080p() -> Vec<ScreenOutput> {
        vec![ScreenOutput {
            name: "DP-1".to_string(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale: 1.0,
            dpi: 96,
            primary: true,
        }]
    }

    fn feed_synthetic_sequence(
        analyzer: &mut PointerMeasureAnalyzer,
        outputs: &[ScreenOutput],
        steps: &[(u64, i32, i32, f64)], // (dt_ms, dx, dy, gain)
        start_pos: (i32, i32),
    ) {
        let mut t_ns = 1_000_000u64;
        let mut emits = vec![EmitSample::Anchor {
            t_ns,
            x: start_pos.0,
            y: start_pos.1,
        }];
        let mut positions = Vec::new();
        let mut fx = f64::from(start_pos.0);
        let mut fy = f64::from(start_pos.1);

        for &(dt_ms, dx, dy, gain) in steps {
            t_ns += dt_ms * 1_000_000;
            emits.push(EmitSample::Motion { t_ns, dx, dy });
            fx = (fx + f64::from(dx) * gain).clamp(0.0, 1919.0);
            fy = (fy + f64::from(dy) * gain).clamp(0.0, 1079.0);
            positions.push(PosSample {
                t_ns: t_ns + 100_000,
                x: fx.round() as i32,
                y: fy.round() as i32,
            });
        }
        analyzer.ingest(&emits, &positions, outputs);
    }

    #[test]
    fn bucketing_and_verdict_detects_flat_no_acceleration() {
        let outputs = single_1080p();
        let mut analyzer = PointerMeasureAnalyzer::new();
        // Slow (<0.5): 2 counts / 20ms = 0.1 cps
        // Medium (0.5..2.0): 10 counts / 10ms = 1.0 cps
        // Fast (2.0..5.0): 20 counts / 6ms = 3.33 cps
        // Very fast (>=5.0): 40 counts / 5ms = 8.0 cps
        let mut steps = Vec::new();
        for _ in 0..5 {
            steps.push((20, 2, 0, 1.5));
        }
        for _ in 0..5 {
            steps.push((10, 10, 0, 1.5));
        }
        for _ in 0..5 {
            steps.push((6, 20, 0, 1.5));
        }
        for _ in 0..5 {
            steps.push((5, 40, 0, 1.5));
        }

        feed_synthetic_sequence(&mut analyzer, &outputs, &steps, (100, 500));
        let report = analyzer.finalize(1000, outputs);

        assert_eq!(report.verdict, AccelVerdict::NoAcceleration);
        assert_eq!(report.excluded_clamped_samples, 0);
        assert!(report.total_samples >= 18);
        assert_eq!(report.buckets.len(), 4);
        for b in &report.buckets {
            assert!(b.sample_count >= 4, "bucket {} missing samples", b.label);
            let rx = b.x_px_per_count.unwrap();
            assert!((rx - 1.5).abs() < 0.05, "expected ~1.5, got {rx}");
        }
        let slow = report.slow_px_per_count.unwrap();
        let fast = report.fast_px_per_count.unwrap();
        assert!((slow - 1.5).abs() < 0.05);
        assert!((fast - 1.5).abs() < 0.05);
    }

    #[test]
    fn bucketing_and_verdict_detects_acceleration_applied() {
        let outputs = single_1080p();
        let mut analyzer = PointerMeasureAnalyzer::new();
        let mut steps = Vec::new();
        for _ in 0..5 {
            steps.push((20, 2, 0, 0.5)); // slow: 0.5 px/count (accumulates 2*0.5 = 1px per step)
        }
        for _ in 0..5 {
            steps.push((10, 10, 0, 1.2)); // medium: 1.2 px/count
        }
        for _ in 0..5 {
            steps.push((5, 30, 0, 2.5)); // very fast: 2.5 px/count
        }

        feed_synthetic_sequence(&mut analyzer, &outputs, &steps, (100, 500));
        let report = analyzer.finalize(1000, outputs);

        assert_eq!(report.verdict, AccelVerdict::AccelerationApplied);
        let slow = report.slow_px_per_count.unwrap();
        let fast = report.fast_px_per_count.unwrap();
        assert!(
            (slow - 0.5).abs() < 0.1,
            "expected slow ratio ~0.5, got {slow}"
        );
        assert!(
            (fast - 2.5).abs() < 0.1,
            "expected fast ratio ~2.5, got {fast}"
        );
        assert!(fast > slow * 2.0);
    }

    #[test]
    fn edge_clamped_samples_are_excluded_including_multi_monitor_interior_vs_outer() {
        // Dual monitors: [0..1920) and [1920..3840) horizontally abutting.
        let outputs = vec![
            ScreenOutput {
                name: "DP-1".to_string(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale: 1.0,
                dpi: 96,
                primary: true,
            },
            ScreenOutput {
                name: "HDMI-1".to_string(),
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
                scale: 1.0,
                dpi: 96,
                primary: false,
            },
        ];

        let mut analyzer = PointerMeasureAnalyzer::new();
        let mut emits = vec![EmitSample::Anchor {
            t_ns: 1_000_000,
            x: 1910,
            y: 500,
        }];
        let mut positions = Vec::new();

        // Move across interior seam (1910 -> 1930): NOT clamped!
        emits.push(EmitSample::Motion {
            t_ns: 11_000_000,
            dx: 20,
            dy: 0,
        });
        positions.push(PosSample {
            t_ns: 11_100_000,
            x: 1930,
            y: 500,
        });

        // Jump near outer right edge of HDMI-1 via anchor.
        emits.push(EmitSample::Anchor {
            t_ns: 20_000_000,
            x: 3830,
            y: 500,
        });
        // Move +50 right: clamped at 3839 (outer edge)! Only moved 9px instead of 50px.
        emits.push(EmitSample::Motion {
            t_ns: 30_000_000,
            dx: 50,
            dy: 0,
        });
        positions.push(PosSample {
            t_ns: 30_100_000,
            x: 3839,
            y: 500,
        });
        // Another +50 right while already on outer edge (3839 -> 3839): also clamped!
        emits.push(EmitSample::Motion {
            t_ns: 40_000_000,
            dx: 50,
            dy: 0,
        });
        positions.push(PosSample {
            t_ns: 40_100_000,
            x: 3839,
            y: 500,
        });

        analyzer.ingest(&emits, &positions, &outputs);
        let report = analyzer.finalize(1000, outputs);

        assert_eq!(report.total_samples, 1);
        assert_eq!(report.excluded_clamped_samples, 2);
        // Only the unclamped interior seam crossing (20 px / 20 counts = 1.0) remains.
        assert!((report.slow_px_per_count.unwrap() - 1.0).abs() < 1e-6);
    }

    #[test]
    fn tap_drains_and_respects_discontinuity_anchor() {
        let tap = PointerMeasureTap::new();
        assert!(!tap.is_active());
        // Pushing while inactive is a no-op.
        tap.push_emit_motion(10, 0);
        tap.push_position(100, 100);

        tap.begin();
        assert!(tap.is_active());
        tap.push_emit_anchor(10, 500);
        tap.push_emit_motion(15, 0);
        tap.push_position(25, 500);
        // Simulate place_cursor jump to (1900, 200)
        tap.push_emit_reset();
        tap.push_emit_anchor(1900, 200);
        tap.push_emit_motion(-20, 0);
        tap.push_position(1880, 200);
        tap.end();

        let outputs = single_1080p();
        let mut analyzer = PointerMeasureAnalyzer::new();
        analyzer.ingest_from_tap(&tap, &outputs);
        let report = analyzer.finalize(100, outputs);
        assert_eq!(report.total_samples, 2);
        assert_eq!(report.excluded_clamped_samples, 0);
    }
}
