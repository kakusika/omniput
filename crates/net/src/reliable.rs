//! Reliable, exact-once delivery for key/button transitions over UDP.
//!
//! - [`ReliableSender`] assigns monotonic `seq >= 1` to key/button transitions,
//!   tracks currently held keys/buttons in stack-allocated [`EvdevBitset`]s,
//!   buffers unacknowledged transitions for retransmission every
//!   `reliable_retransmit_interval`, and emits periodic `HeldStateSnapshot`s.
//! - [`ReliableReceiver`] applies transitions strictly in order (`next_seq`),
//!   buffers out-of-order future transitions up to [`MAX_REORDER_BUFFER`],
//!   ignores duplicates (`seq < next_seq`), and reconciles any lost transition
//!   using `HeldStateSnapshot` while ignoring stale snapshots (`snap_seq < next_seq`).

use std::time::Duration;

use crate::clock::BootTime;

use omniput_proto::wire::input::HeldStateSnapshot;
use omniput_proto::{ButtonCode, Event, KeyCode, KeyState};

use crate::NetError;

/// Maximum unacknowledged reliable transitions buffered on the sender.
pub const MAX_UNACKED_RELIABLE: usize = 512;

/// Maximum out-of-order future reliable transitions buffered on the receiver.
pub const MAX_REORDER_BUFFER: usize = 256;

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

#[derive(Debug, Clone, Copy)]
struct PendingReliable {
    seq: u64,
    focus_seq: u64,
    event: Event,
    last_sent: BootTime,
}

/// Sender-side state for reliable key/button delivery and snapshot generation.
#[derive(Debug)]
pub struct ReliableSender {
    next_seq: u64,
    held_keys: EvdevBitset,
    held_buttons: EvdevBitset,
    unacked: Vec<PendingReliable>,
}

impl Default for ReliableSender {
    fn default() -> Self {
        Self::new()
    }
}

impl ReliableSender {
    /// Creates a new [`ReliableSender`] with pre-allocated queue capacity.
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_seq: 1,
            held_keys: EvdevBitset::new(),
            held_buttons: EvdevBitset::new(),
            unacked: Vec::with_capacity(MAX_UNACKED_RELIABLE),
        }
    }

    /// Records a key or button transition, updates held-state tracking, and
    /// returns the assigned sequence number (`>= 1`).
    pub fn record_transition(&mut self, event: Event, now: BootTime) -> Result<u64, NetError> {
        self.record_transition_with_focus(event, 0, now)
    }

    /// Records a key or button transition tagged with its control-plane
    /// `focus_seq`, updates held-state tracking, and returns the assigned
    /// sequence number (`>= 1`).
    pub fn record_transition_with_focus(
        &mut self,
        event: Event,
        focus_seq: u64,
        now: BootTime,
    ) -> Result<u64, NetError> {
        match event {
            Event::Key { code, state } => match state {
                KeyState::Press => self.held_keys.insert(code.raw()),
                KeyState::Release => self.held_keys.remove(code.raw()),
            },
            Event::Button { code, state } => match state {
                KeyState::Press => self.held_buttons.insert(code.raw()),
                KeyState::Release => self.held_buttons.remove(code.raw()),
            },
            Event::PointerMotion { .. } | Event::Scroll { .. } => {
                return Err(omniput_proto::WireError::NonKeyOrButtonEvent.into());
            }
        }

        if self.unacked.len() >= MAX_UNACKED_RELIABLE {
            return Err(NetError::ReliableQueueFull);
        }

        let seq = self.next_seq;
        self.next_seq += 1;
        self.unacked.push(PendingReliable {
            seq,
            focus_seq,
            event,
            last_sent: now,
        });
        Ok(seq)
    }

    /// Acknowledges `seq`, removing it from the retransmission queue.
    pub fn ack(&mut self, seq: u64) -> bool {
        if let Some(pos) = self.unacked.iter().position(|p| p.seq == seq) {
            self.unacked.swap_remove(pos);
            true
        } else {
            false
        }
    }

    /// Number of transitions currently awaiting acknowledgement.
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.unacked.len()
    }

    /// Collects transitions due for retransmission at `now`, updating their
    /// `last_sent` timestamp. Reuses `out` without reallocating.
    pub fn collect_retransmits(
        &mut self,
        now: BootTime,
        interval: Duration,
        out: &mut Vec<(u64, Event)>,
    ) {
        out.clear();
        for item in &mut self.unacked {
            if now.saturating_duration_since(item.last_sent) >= interval {
                item.last_sent = now;
                out.push((item.seq, item.event));
            }
        }
    }

    /// Collects transitions due for retransmission along with their `focus_seq`.
    pub fn collect_retransmits_with_focus(
        &mut self,
        now: BootTime,
        interval: Duration,
        out: &mut Vec<(u64, u64, Event)>,
    ) {
        out.clear();
        for item in &mut self.unacked {
            if now.saturating_duration_since(item.last_sent) >= interval {
                item.last_sent = now;
                out.push((item.seq, item.focus_seq, item.event));
            }
        }
    }

    /// Fills `snapshot` with the latest sequence number (`next_seq - 1`) and
    /// currently held keys/buttons, reusing the snapshot's `Vec` allocations.
    pub fn fill_snapshot(&self, snapshot: &mut HeldStateSnapshot) {
        snapshot.seq = self.next_seq - 1;
        self.held_keys.collect_u32_into(&mut snapshot.held_keys);
        self.held_buttons
            .collect_u32_into(&mut snapshot.held_buttons);
    }

    /// Clears all pending retransmissions and held-state tracking (e.g. on
    /// session reset).
    pub fn reset(&mut self) {
        self.next_seq = 1;
        self.held_keys.clear();
        self.held_buttons.clear();
        self.unacked.clear();
    }
}

/// Receiver-side state ensuring exact-once, in-order application of reliable
/// transitions and stale-free `HeldStateSnapshot` reconciliation.
#[derive(Debug)]
pub struct ReliableReceiver {
    next_seq: u64,
    held_keys: EvdevBitset,
    held_buttons: EvdevBitset,
    reorder_buf: Vec<(u64, Event)>,
}

impl Default for ReliableReceiver {
    fn default() -> Self {
        Self::new()
    }
}

impl ReliableReceiver {
    /// Creates a new [`ReliableReceiver`] starting at `seq = 1`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_seq: 1,
            held_keys: EvdevBitset::new(),
            held_buttons: EvdevBitset::new(),
            reorder_buf: Vec::with_capacity(MAX_REORDER_BUFFER),
        }
    }

    /// Returns the next expected sequence number.
    #[must_use]
    pub const fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// Processes an incoming `ReliableEvent` `(seq, event)`, writing zero or
    /// more newly ready in-order events into `out`.
    ///
    /// Note: callers should always send `Ack { seq }` regardless of whether
    /// `out` received events, so duplicates still stop sender retransmission.
    pub fn on_reliable(&mut self, seq: u64, event: Event, out: &mut Vec<Event>) {
        out.clear();
        if seq == 0 || seq < self.next_seq {
            return;
        }
        if seq == self.next_seq {
            self.apply_event(event, out);
            self.next_seq += 1;
            self.drain_contiguous(out);
            return;
        }
        // Future out-of-order transition: buffer if within bounded window and not already present.
        if seq - self.next_seq >= MAX_REORDER_BUFFER as u64 {
            return;
        }
        if self.reorder_buf.iter().any(|(s, _)| *s == seq) {
            return;
        }
        if self.reorder_buf.len() < MAX_REORDER_BUFFER {
            self.reorder_buf.push((seq, event));
        }
    }

    /// Processes a periodic `HeldStateSnapshot` at `snap_seq`, writing any
    /// corrective `Press`/`Release` transitions (plus any newly unblocked
    /// contiguous buffered events) into `out`.
    ///
    /// Snapshots older than what has already been applied (`snap_seq < next_seq`)
    /// are ignored so stale/reordered snapshots never cause spurious presses or
    /// releases.
    pub fn on_snapshot(
        &mut self,
        snap_seq: u64,
        held_keys: &[u32],
        held_buttons: &[u32],
        out: &mut Vec<Event>,
    ) {
        out.clear();
        if snap_seq < self.next_seq {
            return;
        }

        let target_keys = EvdevBitset::from_u32_slice(held_keys);
        let target_buttons = EvdevBitset::from_u32_slice(held_buttons);

        reconcile_bitset(
            &mut self.held_keys,
            &target_keys,
            |code, state| Event::Key {
                code: KeyCode::from_raw(code),
                state,
            },
            out,
        );
        reconcile_bitset(
            &mut self.held_buttons,
            &target_buttons,
            |code, state| Event::Button {
                code: ButtonCode::from_raw(code),
                state,
            },
            out,
        );

        self.next_seq = snap_seq + 1;
        self.reorder_buf.retain(|(s, _)| *s >= self.next_seq);
        self.drain_contiguous(out);
    }

    /// Emits `Release` events for all currently held keys/buttons and clears
    /// receiver state (e.g. on peer liveness timeout).
    pub fn release_all(&mut self, out: &mut Vec<Event>) {
        out.clear();
        for code in 0..EvdevBitset::CAPACITY as u16 {
            if self.held_keys.contains(code) {
                out.push(Event::Key {
                    code: KeyCode::from_raw(code),
                    state: KeyState::Release,
                });
            }
        }
        for code in 0..EvdevBitset::CAPACITY as u16 {
            if self.held_buttons.contains(code) {
                out.push(Event::Button {
                    code: ButtonCode::from_raw(code),
                    state: KeyState::Release,
                });
            }
        }
        self.reset();
    }

    /// Resets sequence and held-state tracking.
    pub fn reset(&mut self) {
        self.next_seq = 1;
        self.held_keys.clear();
        self.held_buttons.clear();
        self.reorder_buf.clear();
    }

    /// Returns whether `code` is currently held according to the receiver.
    #[must_use]
    pub fn is_key_held(&self, code: KeyCode) -> bool {
        self.held_keys.contains(code.raw())
    }

    /// Returns whether `code` is currently held according to the receiver.
    #[must_use]
    pub fn is_button_held(&self, code: ButtonCode) -> bool {
        self.held_buttons.contains(code.raw())
    }

    fn apply_event(&mut self, event: Event, out: &mut Vec<Event>) {
        match event {
            Event::Key { code, state } => {
                let was_held = self.held_keys.contains(code.raw());
                match state {
                    KeyState::Press => {
                        self.held_keys.insert(code.raw());
                        if !was_held {
                            out.push(event);
                        }
                    }
                    KeyState::Release => {
                        self.held_keys.remove(code.raw());
                        if was_held {
                            out.push(event);
                        }
                    }
                }
            }
            Event::Button { code, state } => {
                let was_held = self.held_buttons.contains(code.raw());
                match state {
                    KeyState::Press => {
                        self.held_buttons.insert(code.raw());
                        if !was_held {
                            out.push(event);
                        }
                    }
                    KeyState::Release => {
                        self.held_buttons.remove(code.raw());
                        if was_held {
                            out.push(event);
                        }
                    }
                }
            }
            Event::PointerMotion { .. } | Event::Scroll { .. } => {}
        }
    }

    fn drain_contiguous(&mut self, out: &mut Vec<Event>) {
        while let Some(pos) = self
            .reorder_buf
            .iter()
            .position(|(s, _)| *s == self.next_seq)
        {
            let (_, ev) = self.reorder_buf.swap_remove(pos);
            self.apply_event(ev, out);
            self.next_seq += 1;
        }
    }
}

fn reconcile_bitset<F>(
    current: &mut EvdevBitset,
    target: &EvdevBitset,
    make_event: F,
    out: &mut Vec<Event>,
) where
    F: Fn(u16, KeyState) -> Event,
{
    for code in 0..EvdevBitset::CAPACITY as u16 {
        let have = current.contains(code);
        let want = target.contains(code);
        if have && !want {
            current.remove(code);
            out.push(make_event(code, KeyState::Release));
        } else if !have && want {
            current.insert(code);
            out.push(make_event(code, KeyState::Press));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_press(code: KeyCode) -> Event {
        Event::Key {
            code,
            state: KeyState::Press,
        }
    }

    fn key_release(code: KeyCode) -> Event {
        Event::Key {
            code,
            state: KeyState::Release,
        }
    }

    #[test]
    fn duplicate_and_reordered_reliable_events_apply_once_in_order() {
        let mut rx = ReliableReceiver::new();
        let mut out = Vec::new();

        // Release (seq 2) arrives before Press (seq 1)
        rx.on_reliable(2, key_release(KeyCode::A), &mut out);
        assert!(out.is_empty());

        // Duplicate seq 2
        rx.on_reliable(2, key_release(KeyCode::A), &mut out);
        assert!(out.is_empty());

        // Seq 1 arrives -> emits Press then Release in exact order
        rx.on_reliable(1, key_press(KeyCode::A), &mut out);
        assert_eq!(out, vec![key_press(KeyCode::A), key_release(KeyCode::A)]);
        assert!(!rx.is_key_held(KeyCode::A));

        // Late duplicate seq 1 or seq 2 must emit nothing
        rx.on_reliable(1, key_press(KeyCode::A), &mut out);
        assert!(out.is_empty());
        rx.on_reliable(2, key_release(KeyCode::A), &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn snapshot_heals_lost_transition_and_ignores_stale_snapshots() {
        let mut tx = ReliableSender::new();
        let mut rx = ReliableReceiver::new();
        let mut out = Vec::new();
        let now = BootTime::ZERO;

        let s1 = tx
            .record_transition(key_press(KeyCode::LEFT_CTRL), now)
            .unwrap();
        let s2 = tx.record_transition(key_press(KeyCode::A), now).unwrap();
        let _s3 = tx.record_transition(key_release(KeyCode::A), now).unwrap();

        // Receiver gets s1 and s2, misses s3
        rx.on_reliable(s1, key_press(KeyCode::LEFT_CTRL), &mut out);
        assert_eq!(out, vec![key_press(KeyCode::LEFT_CTRL)]);
        rx.on_reliable(s2, key_press(KeyCode::A), &mut out);
        assert_eq!(out, vec![key_press(KeyCode::A)]);

        // A stale snapshot from seq=2 (before s3) arrives when receiver is already at next_seq=3:
        // must NOT emit anything!
        rx.on_snapshot(
            2,
            &[
                u32::from(KeyCode::LEFT_CTRL.raw()),
                u32::from(KeyCode::A.raw()),
            ],
            &[],
            &mut out,
        );
        assert!(out.is_empty());

        // Current snapshot from sender at seq=3 heals missing s3 (releases A, keeps LeftCtrl)
        let mut snap = HeldStateSnapshot::default();
        tx.fill_snapshot(&mut snap);
        assert_eq!(snap.seq, 3);
        rx.on_snapshot(snap.seq, &snap.held_keys, &snap.held_buttons, &mut out);
        assert_eq!(out, vec![key_release(KeyCode::A)]);
        assert!(rx.is_key_held(KeyCode::LEFT_CTRL));
        assert!(!rx.is_key_held(KeyCode::A));

        // Delayed s3 arriving afterwards is already superseded -> ignored
        rx.on_reliable(3, key_release(KeyCode::A), &mut out);
        assert!(out.is_empty());

        // Stale snapshot seq=2 arriving after seq=4 must NOT press A again!
        let s4 = tx.record_transition(key_press(KeyCode::B), now).unwrap();
        rx.on_reliable(s4, key_press(KeyCode::B), &mut out);
        assert_eq!(out, vec![key_press(KeyCode::B)]);

        rx.on_snapshot(
            2,
            &[
                u32::from(KeyCode::LEFT_CTRL.raw()),
                u32::from(KeyCode::A.raw()),
            ],
            &[],
            &mut out,
        );
        assert!(out.is_empty());
        assert!(!rx.is_key_held(KeyCode::A));
        assert!(rx.is_key_held(KeyCode::B));
    }

    #[test]
    fn retransmit_stops_after_ack() {
        let mut tx = ReliableSender::new();
        let t0 = BootTime::ZERO;
        let interval = Duration::from_millis(15);
        let mut retrans = Vec::new();

        let s1 = tx.record_transition(key_press(KeyCode::SPACE), t0).unwrap();
        let s2 = tx
            .record_transition(
                Event::Button {
                    code: ButtonCode::LEFT,
                    state: KeyState::Press,
                },
                t0,
            )
            .unwrap();
        assert_eq!(tx.pending_count(), 2);

        tx.collect_retransmits(t0 + Duration::from_millis(5), interval, &mut retrans);
        assert!(retrans.is_empty());

        tx.collect_retransmits(t0 + Duration::from_millis(20), interval, &mut retrans);
        assert_eq!(retrans.len(), 2);

        assert!(tx.ack(s1));
        assert!(!tx.ack(s1));
        tx.collect_retransmits(t0 + Duration::from_millis(40), interval, &mut retrans);
        assert_eq!(retrans.len(), 1);
        assert_eq!(retrans[0].0, s2);
    }
}
