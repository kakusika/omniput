//! Safe, wait-free, allocation-free SPSC ring buffer for transporting events
//! out of Win32 low-level hook callbacks and `WM_INPUT` without blocking or
//! using `unsafe`.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use omniput_proto::{ButtonCode, KeyCode, KeyState};

/// Fixed capacity of [`HookEventRing`] (must be a power of two).
pub const RING_CAPACITY: usize = 1024;

const TAG_MOUSE_MOVE: u64 = 1;
const TAG_RAW_MOTION: u64 = 2;
const TAG_MOUSE_BUTTON: u64 = 3;
const TAG_MOUSE_WHEEL: u64 = 4;
const TAG_KEY: u64 = 5;
const TAG_DISPLAY_CHANGED: u64 = 6;
const TAG_HOOK_LOST: u64 = 7;
const TAG_LOCAL_TAKEOVER: u64 = 8;
const TAG_RELEASE_FENCE: u64 = 9;
const TAG_LOCAL_REMAP_KEY: u64 = 10;

/// Raw input event produced on the dedicated Windows hook/Raw-Input thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawHookEvent {
    /// Ungrabbed pointer screen coordinates from `WH_MOUSE_LL`.
    MouseMove { x: i32, y: i32 },
    /// Unaccelerated relative mouse motion from Raw Input `WM_INPUT`.
    RawMotion { dx: i32, dy: i32 },
    /// Pointer button press/release from `WH_MOUSE_LL`.
    MouseButton { button: ButtonCode, state: KeyState },
    /// Wheel scroll delta in `WHEEL_DELTA` (`120`) units from `WH_MOUSE_LL`.
    MouseWheel { vertical: i32, horizontal: i32 },
    /// Keyboard key press/release from `WH_KEYBOARD_LL`.
    Key {
        scan: u32,
        flags: u32,
        vk: u32,
        pressed: bool,
    },
    /// Monitor topology changed (`WM_DISPLAYCHANGE`).
    DisplayChanged,
    /// A low-level hook was silently removed while grabbed.
    HookLost,
    /// Physical local input occurred while this PC was remotely controlled.
    LocalTakeover,
    /// Fence pushed on the hook thread at grab release before `SetCursorPos`.
    ReleaseFence,
    /// Physical local key transition suppressed while ungrabbed for local remapping.
    LocalRemapKey { code: KeyCode, state: KeyState },
}

impl RawHookEvent {
    fn encode(self) -> (u64, u64) {
        match self {
            Self::MouseMove { x, y } => (TAG_MOUSE_MOVE, pack_i32_pair(x, y)),
            Self::RawMotion { dx, dy } => (TAG_RAW_MOTION, pack_i32_pair(dx, dy)),
            Self::MouseButton { button, state } => {
                let pressed_bit = u64::from(state.is_pressed());
                let w0 = TAG_MOUSE_BUTTON | (pressed_bit << 8) | (u64::from(button.raw()) << 16);
                (w0, 0)
            }
            Self::MouseWheel {
                vertical,
                horizontal,
            } => (TAG_MOUSE_WHEEL, pack_i32_pair(vertical, horizontal)),
            Self::Key {
                scan,
                flags,
                vk,
                pressed,
            } => {
                let w0 = TAG_KEY
                    | (u64::from(pressed) << 8)
                    | (u64::from((vk & 0xFFFF) as u16) << 16)
                    | (u64::from((flags & 0xFFFF) as u16) << 32);
                (w0, u64::from(scan))
            }
            Self::DisplayChanged => (TAG_DISPLAY_CHANGED, 0),
            Self::HookLost => (TAG_HOOK_LOST, 0),
            Self::LocalTakeover => (TAG_LOCAL_TAKEOVER, 0),
            Self::ReleaseFence => (TAG_RELEASE_FENCE, 0),
            Self::LocalRemapKey { code, state } => {
                let pressed_bit = u64::from(state.is_pressed());
                let w0 = TAG_LOCAL_REMAP_KEY
                    | (pressed_bit << 8)
                    | (u64::from(code.raw()) << 16);
                (w0, 0)
            }
        }
    }

    fn decode(w0: u64, w1: u64) -> Option<Self> {
        let tag = w0 & 0xFF;
        match tag {
            TAG_MOUSE_MOVE => {
                let (x, y) = unpack_i32_pair(w1);
                Some(Self::MouseMove { x, y })
            }
            TAG_RAW_MOTION => {
                let (dx, dy) = unpack_i32_pair(w1);
                Some(Self::RawMotion { dx, dy })
            }
            TAG_MOUSE_BUTTON => {
                let pressed = ((w0 >> 8) & 1) != 0;
                let raw_btn = ((w0 >> 16) & 0xFFFF) as u16;
                Some(Self::MouseButton {
                    button: ButtonCode::from_raw(raw_btn),
                    state: if pressed {
                        KeyState::Press
                    } else {
                        KeyState::Release
                    },
                })
            }
            TAG_MOUSE_WHEEL => {
                let (vertical, horizontal) = unpack_i32_pair(w1);
                Some(Self::MouseWheel {
                    vertical,
                    horizontal,
                })
            }
            TAG_KEY => {
                let pressed = ((w0 >> 8) & 1) != 0;
                let vk = ((w0 >> 16) & 0xFFFF) as u32;
                let flags = ((w0 >> 32) & 0xFFFF) as u32;
                let scan = w1 as u32;
                Some(Self::Key {
                    scan,
                    flags,
                    vk,
                    pressed,
                })
            }
            TAG_DISPLAY_CHANGED => Some(Self::DisplayChanged),
            TAG_HOOK_LOST => Some(Self::HookLost),
            TAG_LOCAL_TAKEOVER => Some(Self::LocalTakeover),
            TAG_RELEASE_FENCE => Some(Self::ReleaseFence),
            TAG_LOCAL_REMAP_KEY => {
                let pressed = ((w0 >> 8) & 1) != 0;
                let raw_code = ((w0 >> 16) & 0xFFFF) as u16;
                Some(Self::LocalRemapKey {
                    code: KeyCode::from_raw(raw_code),
                    state: if pressed {
                        KeyState::Press
                    } else {
                        KeyState::Release
                    },
                })
            }
            _ => None,
        }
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

struct Slot {
    w0: AtomicU64,
    w1: AtomicU64,
}

impl Slot {
    const fn new() -> Self {
        Self {
            w0: AtomicU64::new(0),
            w1: AtomicU64::new(0),
        }
    }
}

/// Error returned by [`HookEventRing::push`] when the ring buffer is full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RingFull;

/// Safe, wait-free single-producer / single-consumer ring buffer holding up to
/// [`RING_CAPACITY`] [`RawHookEvent`] items.
pub struct HookEventRing {
    head: AtomicUsize,
    tail: AtomicUsize,
    slots: Box<[Slot; RING_CAPACITY]>,
}

impl HookEventRing {
    /// Allocates a new pre-sized ring buffer once during backend initialization.
    #[must_use]
    pub fn new() -> Self {
        let vec: Vec<Slot> = (0..RING_CAPACITY).map(|_| Slot::new()).collect();
        let boxed: Box<[Slot; RING_CAPACITY]> = vec
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| unreachable!("fixed RING_CAPACITY vector length"));
        Self {
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            slots: boxed,
        }
    }

    /// Pushes an event from the producer (hook) thread.
    ///
    /// Returns `Ok(true)` if the queue transitioned from empty to non-empty, or
    /// `Err(RingFull)` if the ring is full (never blocks or allocates).
    pub fn push(&self, event: RawHookEvent) -> Result<bool, RingFull> {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        let len = head.wrapping_sub(tail);
        if len >= RING_CAPACITY {
            return Err(RingFull);
        }
        let (w0, w1) = event.encode();
        let slot = &self.slots[head & (RING_CAPACITY - 1)];
        slot.w0.store(w0, Ordering::Relaxed);
        slot.w1.store(w1, Ordering::Relaxed);
        self.head.store(head.wrapping_add(1), Ordering::Release);
        Ok(len == 0)
    }

    /// Pops the next event on the consumer thread, or `None` if empty.
    #[must_use]
    pub fn pop(&self) -> Option<RawHookEvent> {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        if head == tail {
            return None;
        }
        let slot = &self.slots[tail & (RING_CAPACITY - 1)];
        let w0 = slot.w0.load(Ordering::Relaxed);
        let w1 = slot.w1.load(Ordering::Relaxed);
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        RawHookEvent::decode(w0, w1)
    }

    /// Returns `true` if the ring currently contains no unread events.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.head.load(Ordering::Acquire) == self.tail.load(Ordering::Acquire)
    }

    /// Drains all currently queued events on the consumer thread.
    pub fn clear(&self) {
        let head = self.head.load(Ordering::Acquire);
        self.tail.store(head, Ordering::Release);
    }
}

impl Default for HookEventRing {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn all_variants_round_trip_through_slot_encoding() {
        let samples = [
            RawHookEvent::MouseMove { x: -120, y: 1439 },
            RawHookEvent::RawMotion { dx: -42, dy: 17 },
            RawHookEvent::MouseButton {
                button: ButtonCode::EXTRA,
                state: KeyState::Press,
            },
            RawHookEvent::MouseButton {
                button: ButtonCode::LEFT,
                state: KeyState::Release,
            },
            RawHookEvent::MouseWheel {
                vertical: -120,
                horizontal: 30,
            },
            RawHookEvent::Key {
                scan: 0x45,
                flags: 0x81,
                vk: 0x90,
                pressed: false,
            },
            RawHookEvent::DisplayChanged,
            RawHookEvent::HookLost,
            RawHookEvent::LocalTakeover,
            RawHookEvent::ReleaseFence,
            RawHookEvent::LocalRemapKey {
                code: KeyCode::A,
                state: KeyState::Press,
            },
            RawHookEvent::LocalRemapKey {
                code: KeyCode::CAPS_LOCK,
                state: KeyState::Release,
            },
        ];

        for ev in samples {
            let (w0, w1) = ev.encode();
            assert_eq!(RawHookEvent::decode(w0, w1), Some(ev));
        }
    }

    #[test]
    fn ring_respects_capacity_and_spsc_ordering() {
        let ring = HookEventRing::new();
        assert!(ring.is_empty());

        for i in 0..RING_CAPACITY {
            let became_non_empty = ring
                .push(RawHookEvent::RawMotion {
                    dx: i as i32,
                    dy: -(i as i32),
                })
                .expect("push within capacity");
            assert_eq!(became_non_empty, i == 0);
        }
        assert!(ring.push(RawHookEvent::HookLost).is_err());

        for i in 0..RING_CAPACITY {
            assert_eq!(
                ring.pop(),
                Some(RawHookEvent::RawMotion {
                    dx: i as i32,
                    dy: -(i as i32)
                })
            );
        }
        assert_eq!(ring.pop(), None);
        assert!(ring.is_empty());
    }

    #[test]
    fn ring_transfers_across_threads_losslessly() {
        let ring = Arc::new(HookEventRing::new());
        let producer_ring = Arc::clone(&ring);
        const TOTAL: i32 = 10_000;

        let handle = std::thread::spawn(move || {
            for i in 0..TOTAL {
                while producer_ring
                    .push(RawHookEvent::RawMotion { dx: i, dy: i + 1 })
                    .is_err()
                {
                    std::thread::yield_now();
                }
            }
        });

        let mut next = 0;
        while next < TOTAL {
            if let Some(ev) = ring.pop() {
                assert_eq!(
                    ev,
                    RawHookEvent::RawMotion {
                        dx: next,
                        dy: next + 1
                    }
                );
                next += 1;
            } else {
                std::thread::yield_now();
            }
        }
        handle.join().unwrap();
    }
}
