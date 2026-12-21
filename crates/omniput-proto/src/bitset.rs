//! Stack-allocated evdev key/button bitset shared across input pipelines and
//! reliable network state tracking.

/// Stack-allocated bitset covering Linux evdev codes `0..1024`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EvdevBitset {
    words: [u64; 16],
}

impl EvdevBitset {
    /// Maximum representable evdev code (`1024`, covering `KEY_MAX = 0x2ff`).
    pub const CAPACITY: usize = 16 * 64;

    /// Creates an empty bitset.
    #[must_use]
    pub const fn new() -> Self {
        Self { words: [0; 16] }
    }

    /// Returns `true` if `code` is currently set.
    #[must_use]
    pub const fn contains(&self, code: u16) -> bool {
        let idx = code as usize;
        if idx >= Self::CAPACITY {
            return false;
        }
        (self.words[idx / 64] & (1u64 << (idx % 64))) != 0
    }

    /// Marks `code` as held.
    pub fn insert(&mut self, code: u16) {
        let idx = code as usize;
        if idx < Self::CAPACITY {
            self.words[idx / 64] |= 1u64 << (idx % 64);
        }
    }

    /// Clears `code`.
    pub fn remove(&mut self, code: u16) {
        let idx = code as usize;
        if idx < Self::CAPACITY {
            self.words[idx / 64] &= !(1u64 << (idx % 64));
        }
    }

    /// Clears every bit.
    pub fn clear(&mut self) {
        self.words.fill(0);
    }

    /// Writes all set codes into `out` (cleared first) without reallocating
    /// once `out` has capacity.
    pub fn collect_u32_into(&self, out: &mut Vec<u32>) {
        out.clear();
        for (word_idx, &word) in self.words.iter().enumerate() {
            let mut w = word;
            while w != 0 {
                let tz = w.trailing_zeros() as usize;
                out.push((word_idx * 64 + tz) as u32);
                w &= w - 1;
            }
        }
    }

    /// Populates a fresh bitset from a slice of wire `u32` codes.
    #[must_use]
    pub fn from_u32_slice(codes: &[u32]) -> Self {
        let mut set = Self::new();
        for &c in codes {
            if let Ok(raw) = u16::try_from(c) {
                set.insert(raw);
            }
        }
        set
    }
}

#[cfg(test)]
mod tests {
    use super::EvdevBitset;

    #[test]
    fn insert_contains_remove_and_collect_roundtrip() {
        let mut set = EvdevBitset::new();
        assert!(!set.contains(30));
        set.insert(30);
        set.insert(0x2ff);
        set.insert(2000); // out of range, ignored
        assert!(set.contains(30));
        assert!(set.contains(0x2ff));
        assert!(!set.contains(2000));

        let mut out = Vec::new();
        set.collect_u32_into(&mut out);
        assert_eq!(out, vec![30, 0x2ff]);

        let rebuilt = EvdevBitset::from_u32_slice(&out);
        assert_eq!(rebuilt, set);

        set.remove(30);
        assert!(!set.contains(30));
        set.clear();
        assert!(!set.contains(0x2ff));
    }
}
