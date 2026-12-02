//! Sliding 64-bit anti-replay window for Noise stateless transport over UDP.
//!
//! Callers **must** separate [`ReplayWindow::check`] (read-only pre-check
//! before AEAD decryption) from [`ReplayWindow::accept`] (committed only after
//! ChaCha20-Poly1305 authentication succeeds). Updating the window on
//! unauthenticated packets would let an attacker advance the window to
//! `u64::MAX` with a single forged datagram.

use crate::COUNTER_HARD_LIMIT;

/// Number of past counters tracked behind `next_expected`.
pub const REPLAY_WINDOW_BITS: u64 = 2048;
const WINDOW_WORDS: usize = (REPLAY_WINDOW_BITS / 64) as usize;

/// Reason a packet counter was rejected by [`ReplayWindow::check`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayError {
    /// Counter has already been authenticated in this session.
    Duplicate,
    /// Counter falls behind the sliding window.
    TooOld,
    /// Counter reached or exceeded [`COUNTER_HARD_LIMIT`].
    CounterExhausted,
}

/// Fixed-size stack-allocated sliding bitmap tracking accepted 64-bit counters.
#[derive(Debug, Clone)]
pub struct ReplayWindow {
    next_expected: u64,
    bitmap: [u64; WINDOW_WORDS],
}

impl Default for ReplayWindow {
    fn default() -> Self {
        Self::new()
    }
}

impl ReplayWindow {
    /// Creates an empty replay window starting at counter `0`.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            next_expected: 0,
            bitmap: [0; WINDOW_WORDS],
        }
    }

    /// Returns the next unseen counter expected in order.
    #[must_use]
    pub const fn next_expected(&self) -> u64 {
        self.next_expected
    }

    /// Checks whether `counter` is acceptable without mutating window state.
    pub fn check(&self, counter: u64) -> Result<(), ReplayError> {
        if counter >= COUNTER_HARD_LIMIT {
            return Err(ReplayError::CounterExhausted);
        }
        if counter >= self.next_expected {
            return Ok(());
        }
        let diff = self.next_expected - 1 - counter;
        if diff >= REPLAY_WINDOW_BITS {
            return Err(ReplayError::TooOld);
        }
        let word = (diff / 64) as usize;
        let bit = (diff % 64) as u32;
        if (self.bitmap[word] & (1u64 << bit)) != 0 {
            return Err(ReplayError::Duplicate);
        }
        Ok(())
    }

    /// Records `counter` as accepted. Must only be called after AEAD decryption
    /// and authentication succeed for `counter`.
    pub fn accept(&mut self, counter: u64) {
        if counter >= COUNTER_HARD_LIMIT {
            return;
        }
        if counter >= self.next_expected {
            let shift = counter - self.next_expected + 1;
            self.shift_left(shift);
            self.bitmap[0] |= 1;
            self.next_expected = counter + 1;
        } else {
            let diff = self.next_expected - 1 - counter;
            if diff < REPLAY_WINDOW_BITS {
                let word = (diff / 64) as usize;
                let bit = (diff % 64) as u32;
                self.bitmap[word] |= 1u64 << bit;
            }
        }
    }

    fn shift_left(&mut self, shift: u64) {
        if shift >= REPLAY_WINDOW_BITS {
            self.bitmap.fill(0);
            return;
        }
        let word_shift = (shift / 64) as usize;
        let bit_shift = (shift % 64) as u32;

        if word_shift > 0 {
            for i in (word_shift..WINDOW_WORDS).rev() {
                self.bitmap[i] = self.bitmap[i - word_shift];
            }
            for w in &mut self.bitmap[..word_shift] {
                *w = 0;
            }
        }
        if bit_shift > 0 {
            for i in (1..WINDOW_WORDS).rev() {
                self.bitmap[i] =
                    (self.bitmap[i] << bit_shift) | (self.bitmap[i - 1] >> (64 - bit_shift));
            }
            self.bitmap[0] <<= bit_shift;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_order_and_duplicate_rejection() {
        let mut win = ReplayWindow::new();
        for c in 0..10 {
            assert_eq!(win.check(c), Ok(()));
            win.accept(c);
            assert_eq!(win.check(c), Err(ReplayError::Duplicate));
        }
        assert_eq!(win.next_expected(), 10);
    }

    #[test]
    fn reordering_within_window_and_too_old_beyond_window() {
        let mut win = ReplayWindow::new();
        win.check(0).unwrap();
        win.accept(0);

        // Jump ahead by 100
        win.check(100).unwrap();
        win.accept(100);

        // Packets 1..=99 arriving out of order are accepted once each
        for c in [50, 1, 99, 63, 64, 65] {
            assert_eq!(win.check(c), Ok(()), "counter {c} should be valid");
            win.accept(c);
            assert_eq!(win.check(c), Err(ReplayError::Duplicate));
        }
        assert_eq!(win.check(0), Err(ReplayError::Duplicate));

        // Jump past the 2048-bit window
        win.check(3000).unwrap();
        win.accept(3000);
        assert_eq!(win.check(500), Err(ReplayError::TooOld));
        assert_eq!(win.check(3000 - 2047), Ok(()));
        assert_eq!(win.check(3000 - 2048), Err(ReplayError::TooOld));
    }

    #[test]
    fn forged_check_without_accept_does_not_advance_window() {
        let mut win = ReplayWindow::new();
        assert_eq!(win.check(10_000), Ok(()));
        // Decryption failed -> accept() is NOT called!
        assert_eq!(win.next_expected(), 0);
        assert_eq!(win.check(0), Ok(()));
        win.accept(0);
        assert_eq!(win.next_expected(), 1);
    }

    #[test]
    fn counter_hard_limit_is_rejected() {
        let win = ReplayWindow::new();
        assert_eq!(
            win.check(COUNTER_HARD_LIMIT),
            Err(ReplayError::CounterExhausted)
        );
        assert_eq!(win.check(u64::MAX), Err(ReplayError::CounterExhausted));
    }
}
