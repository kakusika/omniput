//! Allocation-free held key/button bitset, atomic Win32 VK bitset, and
//! absolute-to-relative mouse delta fallback tracker.

use std::sync::atomic::{AtomicU64, Ordering};

/// Fixed-capacity lock-free bitset covering Win32 virtual-key codes `0..256`.
///
/// Tracks keys pressed while ungrabbed so their releases pass through to the
/// local OS if an ungrabbed hotkey transitions directly into a grab.
#[derive(Debug, Default)]
pub struct AtomicVkBitset {
    words: [AtomicU64; 4],
}

impl AtomicVkBitset {
    /// Creates an empty virtual-key bitset.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            words: [
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
            ],
        }
    }

    /// Marks `vk` as pressed. Returns `true` if it transitioned from unset to set.
    pub fn insert(&self, vk: u32) -> bool {
        let idx = vk as usize;
        if idx >= 256 {
            return false;
        }
        let mask = 1u64 << (idx % 64);
        let prev = self.words[idx / 64].fetch_or(mask, Ordering::AcqRel);
        (prev & mask) == 0
    }

    /// Clears `vk`. Returns `true` if it had been set.
    pub fn remove(&self, vk: u32) -> bool {
        let idx = vk as usize;
        if idx >= 256 {
            return false;
        }
        let mask = 1u64 << (idx % 64);
        let prev = self.words[idx / 64].fetch_and(!mask, Ordering::AcqRel);
        (prev & mask) != 0
    }

    /// Clears all recorded virtual keys.
    pub fn clear(&self) {
        for w in &self.words {
            w.store(0, Ordering::Release);
        }
    }
}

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

/// Windows mandatory integrity RIDs (`winnt.h`).
pub const SECURITY_MANDATORY_UNTRUSTED_RID: u32 = 0x0000;
pub const SECURITY_MANDATORY_LOW_RID: u32 = 0x1000;
pub const SECURITY_MANDATORY_MEDIUM_RID: u32 = 0x2000;
pub const SECURITY_MANDATORY_MEDIUM_PLUS_RID: u32 = 0x2100;
pub const SECURITY_MANDATORY_HIGH_RID: u32 = 0x3000;
pub const SECURITY_MANDATORY_SYSTEM_RID: u32 = 0x4000;

/// Token privilege attributes of the running omniput daemon process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessPrivilege {
    /// Mandatory integrity RID (e.g. `0x2000` Medium, `0x3000` High).
    pub integrity_rid: u32,
    /// Whether the daemon token carries `TokenUIAccess` (`uiAccess=true`).
    pub ui_access: bool,
}

/// Result of attempting to query the foreground process's token integrity level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntegrityReadError {
    /// Process/token open failed with `ERROR_ACCESS_DENIED` (higher privilege or protected process).
    AccessDenied,
    /// No foreground window or process exited mid-query.
    Unavailable,
}

/// Decision whether `SendInput` from `daemon` can reach the foreground window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForegroundIntegrityVerdict {
    /// Foreground window is at or below the daemon's UIPI boundary (or vanished mid-check).
    Allowed,
    /// Foreground window has a higher integrity level than the daemon (UIPI blocks `SendInput`).
    BlockedHigherIntegrity {
        daemon_rid: u32,
        foreground_rid: Option<u32>,
    },
}

/// Evaluates whether a daemon with `daemon` token privileges can inject input
/// into a foreground window whose integrity query returned `foreground`.
#[must_use]
pub const fn evaluate_foreground_integrity(
    daemon: ProcessPrivilege,
    foreground: Result<u32, IntegrityReadError>,
) -> ForegroundIntegrityVerdict {
    match foreground {
        Ok(fg_rid) => {
            if fg_rid > daemon.integrity_rid
                && !(daemon.ui_access && fg_rid <= SECURITY_MANDATORY_HIGH_RID)
            {
                ForegroundIntegrityVerdict::BlockedHigherIntegrity {
                    daemon_rid: daemon.integrity_rid,
                    foreground_rid: Some(fg_rid),
                }
            } else {
                ForegroundIntegrityVerdict::Allowed
            }
        }
        Err(IntegrityReadError::AccessDenied) => {
            ForegroundIntegrityVerdict::BlockedHigherIntegrity {
                daemon_rid: daemon.integrity_rid,
                foreground_rid: None,
            }
        }
        Err(IntegrityReadError::Unavailable) => ForegroundIntegrityVerdict::Allowed,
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

    #[test]
    fn atomic_vk_bitset_tracks_insert_remove_and_bounds() {
        let vks = AtomicVkBitset::new();
        assert!(vks.insert(0x5B)); // VK_LWIN
        assert!(!vks.insert(0x5B));
        assert!(vks.remove(0x5B));
        assert!(!vks.remove(0x5B));
        assert!(!vks.insert(256));
        assert!(!vks.remove(256));

        assert!(vks.insert(0x12));
        vks.clear();
        assert!(!vks.remove(0x12));
    }

    #[test]
    fn foreground_integrity_comparison_enforces_uipi_boundaries() {
        let medium = ProcessPrivilege {
            integrity_rid: SECURITY_MANDATORY_MEDIUM_RID,
            ui_access: false,
        };
        let medium_ui_access = ProcessPrivilege {
            integrity_rid: SECURITY_MANDATORY_MEDIUM_RID,
            ui_access: true,
        };
        let high = ProcessPrivilege {
            integrity_rid: SECURITY_MANDATORY_HIGH_RID,
            ui_access: false,
        };

        assert_eq!(
            evaluate_foreground_integrity(medium, Ok(SECURITY_MANDATORY_LOW_RID)),
            ForegroundIntegrityVerdict::Allowed
        );
        assert_eq!(
            evaluate_foreground_integrity(medium, Ok(SECURITY_MANDATORY_MEDIUM_RID)),
            ForegroundIntegrityVerdict::Allowed
        );
        assert_eq!(
            evaluate_foreground_integrity(medium, Ok(SECURITY_MANDATORY_MEDIUM_PLUS_RID)),
            ForegroundIntegrityVerdict::BlockedHigherIntegrity {
                daemon_rid: SECURITY_MANDATORY_MEDIUM_RID,
                foreground_rid: Some(SECURITY_MANDATORY_MEDIUM_PLUS_RID),
            }
        );
        assert_eq!(
            evaluate_foreground_integrity(medium, Ok(SECURITY_MANDATORY_HIGH_RID)),
            ForegroundIntegrityVerdict::BlockedHigherIntegrity {
                daemon_rid: SECURITY_MANDATORY_MEDIUM_RID,
                foreground_rid: Some(SECURITY_MANDATORY_HIGH_RID),
            }
        );
        assert_eq!(
            evaluate_foreground_integrity(medium, Err(IntegrityReadError::AccessDenied)),
            ForegroundIntegrityVerdict::BlockedHigherIntegrity {
                daemon_rid: SECURITY_MANDATORY_MEDIUM_RID,
                foreground_rid: None,
            }
        );
        assert_eq!(
            evaluate_foreground_integrity(medium, Err(IntegrityReadError::Unavailable)),
            ForegroundIntegrityVerdict::Allowed
        );

        // `uiAccess` can cross up to High integrity, but not System.
        assert_eq!(
            evaluate_foreground_integrity(medium_ui_access, Ok(SECURITY_MANDATORY_HIGH_RID)),
            ForegroundIntegrityVerdict::Allowed
        );
        assert_eq!(
            evaluate_foreground_integrity(medium_ui_access, Ok(SECURITY_MANDATORY_SYSTEM_RID)),
            ForegroundIntegrityVerdict::BlockedHigherIntegrity {
                daemon_rid: SECURITY_MANDATORY_MEDIUM_RID,
                foreground_rid: Some(SECURITY_MANDATORY_SYSTEM_RID),
            }
        );

        // Elevated daemon can inject into High, blocked on System.
        assert_eq!(
            evaluate_foreground_integrity(high, Ok(SECURITY_MANDATORY_HIGH_RID)),
            ForegroundIntegrityVerdict::Allowed
        );
        assert_eq!(
            evaluate_foreground_integrity(high, Ok(SECURITY_MANDATORY_SYSTEM_RID)),
            ForegroundIntegrityVerdict::BlockedHigherIntegrity {
                daemon_rid: SECURITY_MANDATORY_HIGH_RID,
                foreground_rid: Some(SECURITY_MANDATORY_SYSTEM_RID),
            }
        );
    }
}
