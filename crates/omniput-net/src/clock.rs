//! Suspend-inclusive monotonic clock abstraction and resume-jump detection.
//!
//! Linux `std::time::Instant` uses `CLOCK_MONOTONIC`, which freezes during
//! system suspend (`S3`/`s2idle`). [`SystemClock`] reads `CLOCK_BOOTTIME` on
//! Linux (via `rustix::time::clock_gettime`), while exposing the
//! suspend-excluding `CLOCK_MONOTONIC` via [`Clock::awake_now`] so
//! [`ResumeDetector`] can detect sleep/wake transitions without D-Bus
//! dependencies. Elsewhere [`SystemClock`] falls back to `Instant`, which is
//! not guaranteed to count sleep; the Windows daemon injects its own clock
//! built on `QueryInterruptTime` / `QueryUnbiasedInterruptTime`.

use std::ops::{Add, AddAssign, Sub};
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(not(target_os = "linux"))]
use std::time::Instant;

/// Threshold on `(delta_boot - delta_awake)` above which [`ResumeDetector`]
/// concludes the system resumed from suspend.
pub const DEFAULT_RESUME_JUMP_THRESHOLD: Duration = Duration::from_millis(500);

/// Monotonic timestamp from a [`Clock`], advancing across OS suspend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct BootTime(pub Duration);

impl BootTime {
    /// Zero origin timestamp.
    pub const ZERO: Self = Self(Duration::ZERO);

    /// Wraps a [`Duration`] offset into a [`BootTime`].
    #[must_use]
    pub const fn from_duration(d: Duration) -> Self {
        Self(d)
    }

    /// Returns the underlying [`Duration`] since the clock's origin.
    #[must_use]
    pub const fn as_duration(self) -> Duration {
        self.0
    }

    /// Returns elapsed duration since `earlier`, saturating at [`Duration::ZERO`].
    #[must_use]
    pub fn saturating_duration_since(self, earlier: Self) -> Duration {
        self.0.saturating_sub(earlier.0)
    }

    /// Returns elapsed duration since `earlier`, or `None` if `self < earlier`.
    #[must_use]
    pub fn checked_duration_since(self, earlier: Self) -> Option<Duration> {
        self.0.checked_sub(earlier.0)
    }
}

impl Add<Duration> for BootTime {
    type Output = Self;

    fn add(self, rhs: Duration) -> Self::Output {
        Self(self.0.saturating_add(rhs))
    }
}

impl AddAssign<Duration> for BootTime {
    fn add_assign(&mut self, rhs: Duration) {
        self.0 = self.0.saturating_add(rhs);
    }
}

impl Sub<Duration> for BootTime {
    type Output = Self;

    fn sub(self, rhs: Duration) -> Self::Output {
        Self(self.0.saturating_sub(rhs))
    }
}

/// Abstract monotonic clock used for network liveness, keepalive, reconnect
/// backoff, and `--max-grab` timeouts.
pub trait Clock: Send + Sync + std::fmt::Debug + 'static {
    /// Current reading of the suspend-inclusive monotonic clock.
    fn now(&self) -> BootTime;

    /// Optional current reading of a suspend-excluding monotonic clock
    /// (`CLOCK_MONOTONIC` on Linux, `QueryUnbiasedInterruptTime` on Windows).
    fn awake_now(&self) -> Option<Duration> {
        None
    }
}

/// Platform system clock (`CLOCK_BOOTTIME` on Linux; a plain `Instant`
/// fallback elsewhere, which is not guaranteed to count sleep).
#[derive(Debug)]
pub struct SystemClock {
    #[cfg(not(target_os = "linux"))]
    epoch: Instant,
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemClock {
    /// Creates a [`SystemClock`] anchored at creation time where needed.
    #[must_use]
    pub fn new() -> Self {
        Self {
            #[cfg(not(target_os = "linux"))]
            epoch: Instant::now(),
        }
    }
}

/// Returns the default [`Arc<dyn Clock>`] for this platform.
#[must_use]
pub fn system_clock() -> Arc<dyn Clock> {
    Arc::new(SystemClock::new())
}

#[cfg(target_os = "linux")]
fn timespec_to_duration(ts: rustix::time::Timespec) -> Duration {
    let secs = u64::try_from(ts.tv_sec).unwrap_or(0);
    let nanos = u32::try_from(ts.tv_nsec).unwrap_or(0);
    Duration::new(secs, nanos)
}

impl Clock for SystemClock {
    fn now(&self) -> BootTime {
        #[cfg(target_os = "linux")]
        {
            let ts = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
            BootTime(timespec_to_duration(ts))
        }
        #[cfg(not(target_os = "linux"))]
        {
            BootTime(self.epoch.elapsed())
        }
    }

    fn awake_now(&self) -> Option<Duration> {
        #[cfg(target_os = "linux")]
        {
            let ts = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
            Some(timespec_to_duration(ts))
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }
}

type WakerFn = Box<dyn Fn() + Send + Sync>;

struct ManualClockInner {
    boot: Duration,
    awake: Option<Duration>,
    wakers: Vec<WakerFn>,
}

impl std::fmt::Debug for ManualClockInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManualClockInner")
            .field("boot", &self.boot)
            .field("awake", &self.awake)
            .field("wakers", &self.wakers.len())
            .finish()
    }
}

/// Deterministic injectable [`Clock`] for tests.
#[derive(Debug)]
pub struct ManualClock {
    inner: Mutex<ManualClockInner>,
}

impl Default for ManualClock {
    fn default() -> Self {
        Self::new()
    }
}

impl ManualClock {
    /// Creates a [`ManualClock`] starting at zero with `awake_now()` enabled.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(ManualClockInner {
                boot: Duration::ZERO,
                awake: Some(Duration::ZERO),
                wakers: Vec::new(),
            }),
        }
    }

    /// Advances both the suspend-inclusive clock and the awake clock (normal
    /// awake time passage), then notifies registered wakers.
    pub fn advance(&self, duration: Duration) {
        {
            let mut g = self.inner.lock().unwrap();
            g.boot = g.boot.saturating_add(duration);
            if let Some(a) = &mut g.awake {
                *a = a.saturating_add(duration);
            }
        }
        self.notify_wakers();
    }

    /// Advances ONLY the suspend-inclusive clock while keeping the awake clock
    /// frozen, simulating an OS suspend/resume jump, then notifies wakers.
    pub fn advance_suspend(&self, sleep_duration: Duration) {
        {
            let mut g = self.inner.lock().unwrap();
            g.boot = g.boot.saturating_add(sleep_duration);
        }
        self.notify_wakers();
    }

    /// Registers a callback invoked whenever time advances (so blocked timer
    /// or control threads in tests wake immediately without real sleeps).
    pub fn add_waker(&self, waker: impl Fn() + Send + Sync + 'static) {
        self.inner.lock().unwrap().wakers.push(Box::new(waker));
    }

    fn notify_wakers(&self) {
        let g = self.inner.lock().unwrap();
        for w in &g.wakers {
            w();
        }
    }
}

impl Clock for ManualClock {
    fn now(&self) -> BootTime {
        BootTime(self.inner.lock().unwrap().boot)
    }

    fn awake_now(&self) -> Option<Duration> {
        self.inner.lock().unwrap().awake
    }
}

/// Detects OS resume by comparing elapsed time on a suspend-inclusive clock
/// against a suspend-excluding clock (`CLOCK_BOOTTIME` vs `CLOCK_MONOTONIC` on
/// Linux; `QueryInterruptTime` vs `QueryUnbiasedInterruptTime` on Windows).
#[derive(Debug, Clone)]
pub struct ResumeDetector {
    last_boot: BootTime,
    last_awake: Option<Duration>,
    threshold: Duration,
}

impl ResumeDetector {
    /// Initializes a detector at the current readings of `clock`.
    #[must_use]
    pub fn new(clock: &dyn Clock) -> Self {
        Self::with_threshold(clock, DEFAULT_RESUME_JUMP_THRESHOLD)
    }

    /// Initializes a detector with a custom jump `threshold`.
    #[must_use]
    pub fn with_threshold(clock: &dyn Clock, threshold: Duration) -> Self {
        Self {
            last_boot: clock.now(),
            last_awake: clock.awake_now(),
            threshold,
        }
    }

    /// Resets the baseline to `clock`'s current readings without firing.
    pub fn sync(&mut self, clock: &dyn Clock) {
        self.last_boot = clock.now();
        self.last_awake = clock.awake_now();
    }

    /// Checks whether the suspend-inclusive clock jumped ahead of the awake
    /// clock by at least `threshold` since the last poll/sync.
    pub fn poll(&mut self, clock: &dyn Clock) -> Option<Duration> {
        let cur_boot = clock.now();
        let cur_awake = clock.awake_now();
        let jump = match (self.last_awake, cur_awake) {
            (Some(prev_awake), Some(now_awake)) => {
                let delta_boot = cur_boot.saturating_duration_since(self.last_boot);
                let delta_awake = now_awake.saturating_sub(prev_awake);
                let sleep_delta = delta_boot.saturating_sub(delta_awake);
                (sleep_delta >= self.threshold).then_some(sleep_delta)
            }
            _ => None,
        };
        self.last_boot = cur_boot;
        self.last_awake = cur_awake;
        jump
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_clock_tracks_awake_vs_suspend_jumps() {
        let clock = ManualClock::new();
        let mut detector = ResumeDetector::new(&clock);

        clock.advance(Duration::from_secs(10));
        assert_eq!(detector.poll(&clock), None);
        assert_eq!(
            clock.now(),
            BootTime::from_duration(Duration::from_secs(10))
        );

        clock.advance_suspend(Duration::from_secs(30));
        assert_eq!(detector.poll(&clock), Some(Duration::from_secs(30)));
        // Polling again without another suspend does not re-fire.
        assert_eq!(detector.poll(&clock), None);

        // Sync suppresses pending jump.
        clock.advance_suspend(Duration::from_secs(5));
        detector.sync(&clock);
        assert_eq!(detector.poll(&clock), None);
    }

    #[test]
    fn system_clock_is_monotonic() {
        let clock = SystemClock::new();
        let t1 = clock.now();
        let t2 = clock.now();
        assert!(t2 >= t1);
    }
}
