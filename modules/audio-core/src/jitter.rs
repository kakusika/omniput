//! Ordered jitter buffer with silence concealment on packet loss.

use std::collections::BTreeMap;

/// Fixed-capacity ordered jitter buffer for PCM audio frames.
#[derive(Debug)]
pub struct JitterBuffer {
    target_frames: usize,
    max_frames: usize,
    primed: bool,
    next_seq: Option<u64>,
    frames: BTreeMap<u64, Vec<i16>>,
}

impl JitterBuffer {
    /// Creates a new jitter buffer targeting `target_frames` of buffered lookahead.
    #[must_use]
    pub fn new(target_frames: usize) -> Self {
        let target = target_frames.max(1);
        Self {
            target_frames: target,
            max_frames: (target * 4).max(16),
            primed: false,
            next_seq: None,
            frames: BTreeMap::new(),
        }
    }

    /// Clears all buffered frames and resets playback synchronization.
    pub fn reset(&mut self) {
        self.primed = false;
        self.next_seq = None;
        self.frames.clear();
    }

    /// Pushes a decoded frame at sequence number `seq`.
    pub fn push(&mut self, seq: u64, samples: Vec<i16>) {
        if let Some(next) = self.next_seq
            && seq < next
        {
            return;
        }
        self.frames.entry(seq).or_insert(samples);
        while self.frames.len() > self.max_frames {
            if let Some((&oldest, _)) = self.frames.iter().next() {
                self.frames.remove(&oldest);
                if self.next_seq.is_some_and(|n| oldest >= n) {
                    self.next_seq = Some(oldest + 1);
                }
            }
        }
        if !self.primed && self.frames.len() >= self.target_frames {
            self.primed = true;
            if self.next_seq.is_none() {
                self.next_seq = self.frames.keys().next().copied();
            }
        }
    }

    /// Pops the next playback frame of `expected_samples`, returning silence
    /// (`0`) while priming or when a frame is missing.
    pub fn pop_frame(&mut self, expected_samples: usize) -> Vec<i16> {
        if !self.primed {
            return vec![0; expected_samples];
        }
        let Some(seq) = self.next_seq else {
            self.primed = false;
            return vec![0; expected_samples];
        };
        if let Some(frame) = self.frames.remove(&seq) {
            self.next_seq = Some(seq + 1);
            return frame;
        }
        if self.frames.is_empty() {
            // Buffer drained completely; re-prime before resuming.
            self.primed = false;
            self.next_seq = None;
            return vec![0; expected_samples];
        }
        // Single missing frame with later frames queued -> conceal with silence.
        self.next_seq = Some(seq + 1);
        vec![0; expected_samples]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reorders_out_of_order_frames_and_conceals_loss() {
        let mut jb = JitterBuffer::new(2);
        // Not primed yet -> silence
        assert_eq!(jb.pop_frame(2), vec![0, 0]);

        jb.push(12, vec![12, 12]);
        assert_eq!(jb.pop_frame(2), vec![0, 0]);

        // Frame 10 arrives out of order -> primes buffer (2 frames)
        jb.push(10, vec![10, 10]);
        assert_eq!(jb.pop_frame(2), vec![10, 10]);
        // Frame 11 was lost -> silence concealment
        assert_eq!(jb.pop_frame(2), vec![0, 0]);
        // Frame 12 plays in order
        assert_eq!(jb.pop_frame(2), vec![12, 12]);
        // Duplicate/late frame 9 is dropped
        jb.push(9, vec![9, 9]);
        assert_eq!(jb.pop_frame(2), vec![0, 0]);
    }
}
