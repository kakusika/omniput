//! Allocation-free held key/button bitset and absolute-to-relative mouse delta
//! fallback tracker.

/// Fixed-capacity stack bitset covering Linux evdev codes `0..1024`
/// (`KEY_MAX` is `767` and `BTN_*` codes sit in `0x100..=0x15f`).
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

    /// Returns `true` if `code` is currently set.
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

/// Converts consecutive absolute Raw Input mouse reports (`MOUSE_MOVE_ABSOLUTE`,
/// e.g. from VMs or remote-desktop drivers) into relative `(dx, dy)` deltas.
///
/// The raw `0..=65535` normalized range is scaled down by `scale_div` (default
/// `32` -> ~`2048` steps across screen) or `virtual_width`/`virtual_height` so
/// movements remain smooth and proportional.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AbsoluteMotionTracker {
    last: Option<(i32, i32)>,
}

impl AbsoluteMotionTracker {
    /// Creates an unprimed tracker.
    #[must_use]
    pub const fn new() -> Self {
        Self { last: None }
    }

    /// Resets the stored previous absolute coordinates.
    pub fn reset(&mut self) {
        self.last = None;
    }

    /// Pushes a raw absolute `(x, y)` report in `0..=65535` coordinates and
    /// returns relative `(dx, dy)` scaled to approximate pixel steps.
    pub fn push_absolute(
        &mut self,
        abs_x: i32,
        abs_y: i32,
        span_w: i32,
        span_h: i32,
    ) -> (i32, i32) {
        let w = span_w.max(1);
        let h = span_h.max(1);
        let px_x = (i64::from(abs_x) * i64::from(w) / 65535) as i32;
        let px_y = (i64::from(abs_y) * i64::from(h) / 65535) as i32;

        let delta = match self.last {
            Some((lx, ly)) => (px_x.saturating_sub(lx), px_y.saturating_sub(ly)),
            None => (0, 0),
        };
        self.last = Some((px_x, px_y));
        delta
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitset_tracks_and_iterates_without_allocation() {
        let mut set = EvdevBitset::new();
        assert!(set.is_empty());
        assert!(set.insert(1));
        assert!(!set.insert(1));
        assert!(set.insert(0x110));
        assert!(set.contains(1));
        assert!(set.contains(0x110));

        let mut seen = Vec::new();
        set.for_each(|c| seen.push(c));
        assert_eq!(seen, vec![1, 0x110]);

        assert!(set.remove(1));
        assert!(!set.remove(1));
        set.clear();
        assert!(set.is_empty());
    }

    #[test]
    fn absolute_motion_tracker_primes_then_emits_deltas() {
        let mut tracker = AbsoluteMotionTracker::new();
        assert_eq!(tracker.push_absolute(32768, 32768, 1920, 1080), (0, 0));
        let (dx, dy) = tracker.push_absolute(33768, 31768, 1920, 1080);
        assert!(dx > 0 && dy < 0);
        tracker.reset();
        assert_eq!(tracker.push_absolute(1000, 1000, 1920, 1080), (0, 0));
    }
}
