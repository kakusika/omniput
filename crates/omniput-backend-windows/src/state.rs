//! Allocation-free held key/button bitset, atomic Win32 VK bitset, and
//! absolute-to-relative mouse delta fallback tracker.

use std::any::Any;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use omniput_backend::{CannotInjectReason, KeyRepeat};
use omniput_proto::{KeyCode, KeyState};

use crate::error::WindowsError;
use crate::scancode::ll_hook_to_evdev;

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

    /// Returns `true` if `vk` is currently set.
    #[must_use]
    pub fn contains(&self, vk: u32) -> bool {
        let idx = vk as usize;
        if idx >= 256 {
            return false;
        }
        let mask = 1u64 << (idx % 64);
        (self.words[idx / 64].load(Ordering::Acquire) & mask) != 0
    }

    /// Clears all recorded virtual keys.
    pub fn clear(&self) {
        for w in &self.words {
            w.store(0, Ordering::Release);
        }
    }
}

/// Fixed-capacity lock-free bitset covering Linux evdev keycodes `0..768`
/// (`KEY_MAX = 767`), stored as `[AtomicU64; 12]` with zero heap allocation.
#[derive(Debug, Default)]
pub struct AtomicEvdevBitset {
    words: [AtomicU64; 12],
}

impl AtomicEvdevBitset {
    /// Maximum number of evdev keycodes representable (`768`, covering `KEY_MAX = 767`).
    pub const CAPACITY: usize = 12 * 64;

    /// Creates an empty atomic evdev bitset.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            words: [
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
            ],
        }
    }

    /// Returns `true` if `code` is currently set.
    #[must_use]
    pub fn contains(&self, code: u16) -> bool {
        let idx = code as usize;
        if idx >= Self::CAPACITY {
            return false;
        }
        let mask = 1u64 << (idx % 64);
        (self.words[idx / 64].load(Ordering::Acquire) & mask) != 0
    }

    /// Marks `code` as set. Returns `true` if it transitioned from unset to set.
    pub fn insert(&self, code: u16) -> bool {
        let idx = code as usize;
        if idx >= Self::CAPACITY {
            return false;
        }
        let mask = 1u64 << (idx % 64);
        let prev = self.words[idx / 64].fetch_or(mask, Ordering::AcqRel);
        (prev & mask) == 0
    }

    /// Clears `code`. Returns `true` if it had been set.
    pub fn remove(&self, code: u16) -> bool {
        let idx = code as usize;
        if idx >= Self::CAPACITY {
            return false;
        }
        let mask = 1u64 << (idx % 64);
        let prev = self.words[idx / 64].fetch_and(!mask, Ordering::AcqRel);
        (prev & mask) != 0
    }

    /// Replaces all bits from `keys` without allocating or transiently zeroing
    /// unchanged bits. Returns `true` if at least one valid keycode was set.
    pub fn replace(&self, keys: &[KeyCode]) -> bool {
        let mut next = [0u64; 12];
        let mut any = false;
        for &code in keys {
            let idx = code.raw() as usize;
            if idx < Self::CAPACITY {
                next[idx / 64] |= 1u64 << (idx % 64);
                any = true;
            }
        }
        for (dst, &val) in self.words.iter().zip(&next) {
            dst.store(val, Ordering::Release);
        }
        any
    }

    /// Clears all recorded keycodes.
    pub fn clear(&self) {
        for w in &self.words {
            w.store(0, Ordering::Release);
        }
    }
}

/// Lock-free active-key filter and per-key suppression tracker for ungrabbed
/// local-PC key remapping inside `WH_KEYBOARD_LL`.
///
/// Tracks:
/// - `active_keys`: evdev keycodes currently configured for local interception.
/// - `suppressed_keys`: evdev keycodes whose physical `Press` was suppressed
///   locally, ensuring their matching `Release` is also suppressed even if
///   `active_keys` is cleared or updated mid-hold.
#[derive(Debug, Default)]
pub struct LocalRemapFilter {
    active_keys: AtomicEvdevBitset,
    suppressed_keys: AtomicEvdevBitset,
    active_non_empty: AtomicBool,
    suppressed_count: AtomicU32,
}

impl LocalRemapFilter {
    /// Creates an empty filter that intercepts zero keys.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            active_keys: AtomicEvdevBitset::new(),
            suppressed_keys: AtomicEvdevBitset::new(),
            active_non_empty: AtomicBool::new(false),
            suppressed_count: AtomicU32::new(0),
        }
    }

    /// Replaces the set of active local-remap keycodes.
    ///
    /// Does not clear `suppressed_keys` so any key currently held down still
    /// has its matching physical `Release` suppressed cleanly.
    pub fn set_active_keys(&self, keys: &[KeyCode]) {
        let any = self.active_keys.replace(keys);
        self.active_non_empty.store(any, Ordering::Release);
    }

    /// Fast lock-free check whether any key is active or currently suppressed.
    #[must_use]
    pub fn may_intercept(&self) -> bool {
        self.active_non_empty.load(Ordering::Acquire)
            || self.suppressed_count.load(Ordering::Acquire) != 0
    }

    /// Evaluates a non-injected physical key transition for local remapping.
    ///
    /// Returns `true` if the physical key should be suppressed and forwarded as
    /// `LocalRemapKey`, or `false` to pass straight through to Windows.
    pub fn handle_key(&self, code: KeyCode, pressed: bool) -> bool {
        let raw = code.raw();
        if pressed {
            if self.active_keys.contains(raw) || self.suppressed_keys.contains(raw) {
                if self.suppressed_keys.insert(raw) {
                    self.suppressed_count.fetch_add(1, Ordering::AcqRel);
                }
                true
            } else {
                false
            }
        } else if self.suppressed_keys.remove(raw) {
            let _ = self
                .suppressed_count
                .try_update(Ordering::AcqRel, Ordering::Acquire, |c| {
                    Some(c.saturating_sub(1))
                });
            true
        } else {
            self.active_keys.contains(raw)
        }
    }

    /// Clears all locally suppressed key state (called on KVM grab transitions,
    /// power suspend/resume, session lock, or controlled-mode transitions).
    pub fn clear_suppressed(&self) {
        self.suppressed_keys.clear();
        self.suppressed_count.store(0, Ordering::Release);
    }
}

/// Decision produced by [`HookLossState::evaluate_ungrabbed_key`] for a
/// `WH_KEYBOARD_LL` callback while not in an exclusive KVM grab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UngrabbedKeyDecision {
    /// Pass the key event straight through to Windows untouched.
    PassThrough,
    /// Pass the key event through to Windows and report local takeover (while controlled).
    PassThroughLocalTakeover,
    /// Pass the key event through to Windows and enqueue an observed hotkey event.
    Observe { local_takeover: bool },
    /// Suppress the physical key event and enqueue `RawHookEvent::LocalRemapKey`.
    SuppressLocalRemap { code: KeyCode, state: KeyState },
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

/// Explicit classification of the active Windows input desktop and session state.
///
/// While [`Self::SecureDesktop`] or [`Self::SessionLocked`] is active, remote
/// input injection and local grabs are out of scope and must never be treated as
/// allowed even when `GetForegroundWindow` returns `NULL` / unreadable.
/// [`Self::Unknown`] records that the desktop query itself failed (e.g.
/// `OpenInputDesktop` access denied) without treating the normal user desktop
/// as locked or secure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputDesktopState {
    /// Normal interactive user desktop (`"Default"`), session unlocked and connected.
    UserDesktop,
    /// Secure desktop (UAC prompt, Winlogon, screen-saver) explicitly identified by name.
    SecureDesktop,
    /// Workstation session locked (`WTS_SESSION_LOCK`) or console/remote disconnected.
    SessionLocked,
    /// Desktop query (`OpenInputDesktop` / `GetUserObjectInformationW`) failed;
    /// state is unreadable rather than known-secure or locked.
    Unknown,
}

/// Pure classification of an input-desktop query result.
#[must_use]
pub fn classify_desktop_query(
    session_locked: bool,
    open_ok: bool,
    desktop_name: Option<&str>,
) -> InputDesktopState {
    if session_locked {
        return InputDesktopState::SessionLocked;
    }
    if !open_ok {
        return InputDesktopState::Unknown;
    }
    match desktop_name {
        Some(name) if name.eq_ignore_ascii_case("Default") => InputDesktopState::UserDesktop,
        Some(_) => InputDesktopState::SecureDesktop,
        None => InputDesktopState::Unknown,
    }
}

/// Decision whether `SendInput` from `daemon` can reach the foreground window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForegroundIntegrityVerdict {
    /// Foreground window is at or below the daemon's UIPI boundary on the normal user desktop.
    Allowed,
    /// Foreground window has a higher integrity level than the daemon (UIPI blocks `SendInput`).
    BlockedHigherIntegrity {
        daemon_rid: u32,
        foreground_rid: Option<u32>,
    },
    /// The input desktop is locked, disconnected, or switched to a secure desktop.
    BlockedSecureOrLockedDesktop(InputDesktopState),
}

/// Pure event fed into [`SessionDesktopState`] to model Windows session and
/// input-desktop transitions deterministically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionDesktopEvent {
    SessionLocked,
    SessionDisconnected,
    SessionUnlocked,
    SessionConnected,
    DesktopSwitched(InputDesktopState),
    EndSession,
}

/// Actions emitted by [`SessionDesktopState::on_event`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SessionTransitionActions {
    /// Release any active exclusive grab immediately (centering the cursor).
    pub release_grab_centered: bool,
    /// Notify peer and exit controlled mode (`release_all` + clear per-mode state).
    pub notify_cannot_inject: Option<CannotInjectReason>,
    /// Clear `ungrabbed_vks` and per-mode held key/button sets.
    pub clear_held_state: bool,
    /// Verify/reinstall low-level hooks on return to the interactive user desktop.
    pub verify_hooks: bool,
    /// Trigger clean daemon shutdown (`WM_ENDSESSION`).
    pub trigger_shutdown: bool,
}

/// Pure Windows session & input-desktop state machine shared across capture,
/// foreground monitoring, and unit tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SessionDesktopState {
    pub session_locked: bool,
    pub secure_desktop: bool,
    pub desktop_unknown: bool,
    pub grabbed: bool,
    pub controlled: bool,
    pub ending_session: bool,
}

impl SessionDesktopState {
    /// Creates an unlocked `UserDesktop` state.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            session_locked: false,
            secure_desktop: false,
            desktop_unknown: false,
            grabbed: false,
            controlled: false,
            ending_session: false,
        }
    }

    /// Returns the effective [`InputDesktopState`].
    #[must_use]
    pub const fn desktop_state(&self) -> InputDesktopState {
        if self.session_locked {
            InputDesktopState::SessionLocked
        } else if self.secure_desktop {
            InputDesktopState::SecureDesktop
        } else if self.desktop_unknown {
            InputDesktopState::Unknown
        } else {
            InputDesktopState::UserDesktop
        }
    }

    /// Returns `true` when input capture and injection are permitted on the normal
    /// user desktop (including [`InputDesktopState::Unknown`], where a desktop
    /// query failed without evidence of lock or secure desktop).
    #[must_use]
    pub const fn is_desktop_available(&self) -> bool {
        !self.ending_session
            && matches!(
                self.desktop_state(),
                InputDesktopState::UserDesktop | InputDesktopState::Unknown
            )
    }

    /// Applies a session or desktop event and returns the required actions.
    pub fn on_event(&mut self, event: SessionDesktopEvent) -> SessionTransitionActions {
        let was_available = self.is_desktop_available();
        let mut actions = SessionTransitionActions::default();

        match event {
            SessionDesktopEvent::SessionLocked | SessionDesktopEvent::SessionDisconnected => {
                self.session_locked = true;
            }
            SessionDesktopEvent::SessionUnlocked | SessionDesktopEvent::SessionConnected => {
                self.session_locked = false;
            }
            SessionDesktopEvent::DesktopSwitched(InputDesktopState::UserDesktop) => {
                self.secure_desktop = false;
                self.desktop_unknown = false;
            }
            SessionDesktopEvent::DesktopSwitched(InputDesktopState::Unknown) => {
                self.secure_desktop = false;
                self.desktop_unknown = true;
            }
            SessionDesktopEvent::DesktopSwitched(InputDesktopState::SecureDesktop) => {
                self.secure_desktop = true;
                self.desktop_unknown = false;
            }
            SessionDesktopEvent::DesktopSwitched(InputDesktopState::SessionLocked) => {
                self.session_locked = true;
            }
            SessionDesktopEvent::EndSession => {
                self.ending_session = true;
                actions.trigger_shutdown = true;
                actions.clear_held_state = true;
                if self.grabbed {
                    self.grabbed = false;
                    actions.release_grab_centered = true;
                }
                if self.controlled {
                    self.controlled = false;
                }
                return actions;
            }
        }

        let is_available = self.is_desktop_available();
        if was_available && !is_available {
            actions.clear_held_state = true;
            if self.grabbed {
                self.grabbed = false;
                actions.release_grab_centered = true;
            }
            if self.controlled {
                self.controlled = false;
                actions.notify_cannot_inject = Some(match self.desktop_state() {
                    InputDesktopState::SessionLocked => CannotInjectReason::TargetLocked,
                    InputDesktopState::SecureDesktop
                    | InputDesktopState::UserDesktop
                    | InputDesktopState::Unknown => CannotInjectReason::HigherIntegrityForeground,
                });
            }
        } else if !was_available && is_available {
            actions.clear_held_state = true;
            actions.verify_hooks = true;
        }

        actions
    }
}

/// Number of `WM_INPUT` mouse packets with zero `WH_MOUSE_LL` callbacks
/// (after [`HOOK_LOSS_SILENCE_MS`]) that indicates Windows dropped the hook.
pub const HOOK_LOSS_RAW_MOUSE_THRESHOLD: u32 = 16;
/// Number of `WM_INPUT` keyboard packets with zero `WH_KEYBOARD_LL` callbacks
/// (after [`HOOK_LOSS_SILENCE_MS`]) that indicates Windows dropped the hook.
pub const HOOK_LOSS_RAW_KBD_THRESHOLD: u32 = 4;
/// Minimum silence duration (ms) since the last hook callback before inferring hook loss.
pub const HOOK_LOSS_SILENCE_MS: u64 = 100;

/// Exponential backoff delays (ms) when `SetWindowsHookExW` fails during recovery.
pub const HOOK_REINSTALL_BACKOFF_MS: [u32; 6] = [50, 100, 200, 500, 1000, 2000];

/// Shared hook-loss, reinstall, and pre-grab held-key state used by the
/// Windows capture backend and message loop.
#[derive(Debug, Default)]
pub struct HookLossState {
    pub grabbed: AtomicBool,
    pub hook_lost: AtomicBool,
    pub reinstall_needed: AtomicBool,
    pub ungrabbed_vks: AtomicVkBitset,
    pub local_remap: LocalRemapFilter,
    pub raw_mouse_since_hook: AtomicU32,
    pub raw_kbd_since_hook: AtomicU32,
    pub last_mouse_hook_ms: AtomicU64,
    pub last_kbd_hook_ms: AtomicU64,
}

impl HookLossState {
    /// Creates an initialized [`HookLossState`] anchored at `now_ms`.
    #[must_use]
    pub const fn new(now_ms: u64) -> Self {
        Self {
            grabbed: AtomicBool::new(false),
            hook_lost: AtomicBool::new(false),
            reinstall_needed: AtomicBool::new(false),
            ungrabbed_vks: AtomicVkBitset::new(),
            local_remap: LocalRemapFilter::new(),
            raw_mouse_since_hook: AtomicU32::new(0),
            raw_kbd_since_hook: AtomicU32::new(0),
            last_mouse_hook_ms: AtomicU64::new(now_ms),
            last_kbd_hook_ms: AtomicU64::new(now_ms),
        }
    }

    /// Evaluates a `WH_KEYBOARD_LL` event while ungrabbed (`!grabbed`).
    ///
    /// Never blocks, allocates, or logs keycodes. Injected events always pass
    /// through untouched so `SendInput` local remaps can never recurse.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_ungrabbed_key(
        &self,
        injected: bool,
        controlled: bool,
        observe_ungrabbed_keys: bool,
        scan: u32,
        flags: u32,
        vk: u32,
        pressed: bool,
        local_takeover_reported: &AtomicBool,
    ) -> UngrabbedKeyDecision {
        if injected {
            return UngrabbedKeyDecision::PassThrough;
        }
        if !controlled && self.local_remap.may_intercept() {
            // If this key was already pressed locally before a rule was added,
            // let its release pass through to Windows so the physical key does
            // not stick down locally.
            let releasing_ungrabbed = !pressed && self.ungrabbed_vks.contains(vk);
            if !releasing_ungrabbed
                && let Some(code) = ll_hook_to_evdev(scan, flags, vk)
                && self.local_remap.handle_key(code, pressed)
            {
                return UngrabbedKeyDecision::SuppressLocalRemap {
                    code,
                    state: if pressed {
                        KeyState::Press
                    } else {
                        KeyState::Release
                    },
                };
            }
        }
        let was_held = if pressed {
            !self.ungrabbed_vks.insert(vk)
        } else {
            self.ungrabbed_vks.remove(vk)
        };
        let local_takeover = controlled
            && pressed
            && !was_held
            && !local_takeover_reported.swap(true, Ordering::AcqRel);
        let edge_transition = !pressed || !was_held;
        if edge_transition && observe_ungrabbed_keys {
            UngrabbedKeyDecision::Observe { local_takeover }
        } else if local_takeover {
            UngrabbedKeyDecision::PassThroughLocalTakeover
        } else {
            UngrabbedKeyDecision::PassThrough
        }
    }

    /// Records a real `WH_MOUSE_LL` callback at `now_ms`.
    pub fn record_mouse_hook(&self, now_ms: u64) {
        self.raw_mouse_since_hook.store(0, Ordering::Relaxed);
        self.last_mouse_hook_ms.store(now_ms, Ordering::Relaxed);
    }

    /// Records a real `WH_KEYBOARD_LL` callback at `now_ms`.
    pub fn record_kbd_hook(&self, now_ms: u64) {
        self.raw_kbd_since_hook.store(0, Ordering::Relaxed);
        self.last_kbd_hook_ms.store(now_ms, Ordering::Relaxed);
    }

    /// Evaluates a Raw Input `RIM_TYPEMOUSE` event for silent hook loss.
    ///
    /// Always sets `reinstall_needed` when hook loss is detected — regardless of
    /// `grabbed` — so hooks are reinstalled immediately rather than lingering
    /// dead after grab release. Returns `true` if `RawHookEvent::HookLost`
    /// should be emitted (only while grabbed, once per loss episode).
    pub fn on_raw_mouse(&self, hdevice_nonzero: bool, now_ms: u64) -> bool {
        if !hdevice_nonzero {
            return false;
        }
        let count = self
            .raw_mouse_since_hook
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        let last_ms = self.last_mouse_hook_ms.load(Ordering::Relaxed);
        if count >= HOOK_LOSS_RAW_MOUSE_THRESHOLD
            && now_ms.saturating_sub(last_ms) >= HOOK_LOSS_SILENCE_MS
        {
            self.raw_mouse_since_hook.store(0, Ordering::Relaxed);
            self.last_mouse_hook_ms.store(now_ms, Ordering::Relaxed);
            self.reinstall_needed.store(true, Ordering::Release);
            if self.grabbed.load(Ordering::Acquire) {
                return !self.hook_lost.swap(true, Ordering::AcqRel);
            }
        }
        false
    }

    /// Evaluates a Raw Input `RIM_TYPEKEYBOARD` event for silent hook loss.
    ///
    /// Always sets `reinstall_needed` when hook loss is detected — regardless of
    /// `grabbed` — and returns `true` when `RawHookEvent::HookLost` should be
    /// emitted while grabbed.
    pub fn on_raw_keyboard(&self, hdevice_nonzero: bool, now_ms: u64) -> bool {
        if !hdevice_nonzero {
            return false;
        }
        let count = self
            .raw_kbd_since_hook
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        let last_ms = self.last_kbd_hook_ms.load(Ordering::Relaxed);
        if count >= HOOK_LOSS_RAW_KBD_THRESHOLD
            && now_ms.saturating_sub(last_ms) >= HOOK_LOSS_SILENCE_MS
        {
            self.raw_kbd_since_hook.store(0, Ordering::Relaxed);
            self.last_kbd_hook_ms.store(now_ms, Ordering::Relaxed);
            self.reinstall_needed.store(true, Ordering::Release);
            if self.grabbed.load(Ordering::Acquire) {
                return !self.hook_lost.swap(true, Ordering::AcqRel);
            }
        }
        false
    }

    /// Transitions into grabbed mode without clearing `ungrabbed_vks` (so
    /// modifiers pressed before grab can still release locally right after).
    pub fn begin_grab(&self, now_ms: u64) {
        self.hook_lost.store(false, Ordering::Release);
        self.raw_mouse_since_hook.store(0, Ordering::Relaxed);
        self.raw_kbd_since_hook.store(0, Ordering::Relaxed);
        self.last_mouse_hook_ms.store(now_ms, Ordering::Relaxed);
        self.last_kbd_hook_ms.store(now_ms, Ordering::Relaxed);
        self.local_remap.clear_suppressed();
        self.grabbed.store(true, Ordering::Release);
    }

    /// Transitions out of grabbed mode and clears stale `ungrabbed_vks`.
    pub fn end_grab(&self) {
        self.grabbed.store(false, Ordering::Release);
        self.ungrabbed_vks.clear();
        self.local_remap.clear_suppressed();
    }

    /// Resets hook counters and `hook_lost` after `reinstall_hooks` succeeds.
    pub fn on_hooks_reinstalled(&self, now_ms: u64) {
        self.hook_lost.store(false, Ordering::Release);
        self.raw_mouse_since_hook.store(0, Ordering::Relaxed);
        self.raw_kbd_since_hook.store(0, Ordering::Relaxed);
        self.last_mouse_hook_ms.store(now_ms, Ordering::Relaxed);
        self.last_kbd_hook_ms.store(now_ms, Ordering::Relaxed);
    }

    /// Atomically consumes `reinstall_needed`.
    pub fn take_reinstall_needed(&self) -> bool {
        self.reinstall_needed.swap(false, Ordering::AcqRel)
    }

    /// Returns `true` when `reinstall_needed` is currently set.
    #[must_use]
    pub fn is_reinstall_needed(&self) -> bool {
        self.reinstall_needed.load(Ordering::Acquire)
    }

    /// Requests a hook reinstallation (e.g. from a backoff retry timer).
    pub fn request_reinstall(&self) {
        self.reinstall_needed.store(true, Ordering::Release);
    }
}

/// Bounded exponential backoff tracker for failed hook reinstallations.
#[derive(Debug, Default, Clone, Copy)]
pub struct HookReinstallTracker {
    attempts: u32,
}

impl HookReinstallTracker {
    /// Creates a new tracker with zero failed attempts.
    #[must_use]
    pub const fn new() -> Self {
        Self { attempts: 0 }
    }

    /// Resets failure count after a successful hook reinstall.
    pub fn on_success(&mut self) {
        self.attempts = 0;
    }

    /// Records a failed reinstall attempt. Returns `Some(delay_ms)` while
    /// retries remain, or `None` once retries are exhausted (fatal).
    pub fn on_failure(&mut self) -> Option<u32> {
        let idx = self.attempts as usize;
        self.attempts = self.attempts.saturating_add(1);
        HOOK_REINSTALL_BACKOFF_MS.get(idx).copied()
    }

    /// Total consecutive failed reinstall attempts so far.
    #[must_use]
    pub const fn attempts(&self) -> u32 {
        self.attempts
    }
}

/// Evaluates whether a daemon with `daemon` token privileges can inject input
/// given the current `desktop` state and foreground token query result.
///
/// Secure desktops (e.g. UAC / Winlogon) and locked/disconnected sessions are
/// never reported as [`ForegroundIntegrityVerdict::Allowed`], even when the
/// foreground window handle is unreadable (`Unavailable`).
#[must_use]
pub const fn evaluate_foreground_integrity(
    daemon: ProcessPrivilege,
    desktop: InputDesktopState,
    foreground: Result<u32, IntegrityReadError>,
) -> ForegroundIntegrityVerdict {
    if matches!(
        desktop,
        InputDesktopState::SecureDesktop | InputDesktopState::SessionLocked
    ) {
        return ForegroundIntegrityVerdict::BlockedSecureOrLockedDesktop(desktop);
    }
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

/// Cloneable record of why the dedicated capture message-loop thread exited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadExitReason {
    /// Clean exit after shutdown was explicitly requested (`WM_APP_QUIT`).
    ShutdownRequested,
    /// A Win32 API call inside the message loop returned an OS error.
    MessageLoopWin32 {
        api: &'static str,
        raw_os_error: Option<i32>,
        message: String,
    },
    /// Low-level hook reinstallation failed after bounded retries.
    HookReinstall {
        attempts: u32,
        raw_os_error: Option<i32>,
        message: String,
    },
    /// Message loop exited without an explicit shutdown request (e.g. unexpected `WM_QUIT`).
    UnexpectedExit(String),
    /// The message-loop thread panicked.
    Panicked {
        thread: &'static str,
        detail: String,
    },
}

impl ThreadExitReason {
    /// Converts a [`WindowsError`] returned by the message-loop into a
    /// [`ThreadExitReason`].
    #[must_use]
    pub fn from_windows_error(err: &WindowsError) -> Self {
        match err {
            WindowsError::Win32 { api, source }
            | WindowsError::MessageLoopFailed { api, source } => Self::MessageLoopWin32 {
                api,
                raw_os_error: source.raw_os_error(),
                message: source.to_string(),
            },
            WindowsError::HookReinstallFailed { attempts, source } => Self::HookReinstall {
                attempts: *attempts,
                raw_os_error: source.raw_os_error(),
                message: source.to_string(),
            },
            WindowsError::UnexpectedMessageLoopExit { reason } => {
                Self::UnexpectedExit(reason.clone())
            }
            WindowsError::ThreadPanicked { thread, detail } => Self::Panicked {
                thread,
                detail: detail.clone(),
            },
            other => Self::UnexpectedExit(other.to_string()),
        }
    }

    fn to_windows_error(&self) -> WindowsError {
        match self {
            Self::ShutdownRequested => WindowsError::UnexpectedMessageLoopExit {
                reason: "message loop exited after shutdown request".to_string(),
            },
            Self::MessageLoopWin32 {
                api,
                raw_os_error,
                message,
            } => WindowsError::MessageLoopFailed {
                api,
                source: io_err_from_parts(*raw_os_error, message),
            },
            Self::HookReinstall {
                attempts,
                raw_os_error,
                message,
            } => WindowsError::HookReinstallFailed {
                attempts: *attempts,
                source: io_err_from_parts(*raw_os_error, message),
            },
            Self::UnexpectedExit(reason) => WindowsError::UnexpectedMessageLoopExit {
                reason: reason.clone(),
            },
            Self::Panicked { thread, detail } => WindowsError::ThreadPanicked {
                thread,
                detail: detail.clone(),
            },
        }
    }
}

fn io_err_from_parts(raw_os_error: Option<i32>, message: &str) -> std::io::Error {
    match raw_os_error {
        Some(code) => {
            let os_err = std::io::Error::from_raw_os_error(code);
            if os_err.to_string() == message {
                os_err
            } else {
                std::io::Error::other(message.to_string())
            }
        }
        None => std::io::Error::other(message.to_string()),
    }
}

/// Extracts a human-readable message from a panic payload caught by `catch_unwind`.
#[must_use]
pub fn format_panic_payload(payload: &(dyn Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

/// Thread-safe health and exit-reason tracker for the Windows capture message-loop thread.
#[derive(Debug, Default)]
pub struct CaptureThreadHealth {
    exited: AtomicBool,
    shutdown_requested: AtomicBool,
    reason: Mutex<Option<ThreadExitReason>>,
}

impl CaptureThreadHealth {
    /// Creates an active, healthy thread state.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            exited: AtomicBool::new(false),
            shutdown_requested: AtomicBool::new(false),
            reason: Mutex::new(None),
        }
    }

    /// Marks that an intentional backend shutdown was requested.
    pub fn mark_shutdown_requested(&self) {
        self.shutdown_requested.store(true, Ordering::Release);
    }

    /// Returns `true` if intentional shutdown was requested.
    #[must_use]
    pub fn is_shutdown_requested(&self) -> bool {
        self.shutdown_requested.load(Ordering::Acquire)
    }

    /// Returns `true` once the message-loop thread has exited.
    #[must_use]
    pub fn is_exited(&self) -> bool {
        self.exited.load(Ordering::Acquire)
    }

    /// Records the first exit reason and marks the thread as exited.
    pub fn record_exit(&self, reason: ThreadExitReason) {
        let mut guard = self
            .reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.is_none() {
            *guard = Some(reason);
        }
        drop(guard);
        self.exited.store(true, Ordering::Release);
    }

    /// Records the completion `Result` of the capture message loop.
    pub fn record_loop_result(&self, res: Result<(), WindowsError>) {
        let reason = match res {
            Ok(()) if self.is_shutdown_requested() => ThreadExitReason::ShutdownRequested,
            Ok(()) => ThreadExitReason::UnexpectedExit(
                "message loop returned Ok(()) without shutdown request".to_string(),
            ),
            Err(err) => ThreadExitReason::from_windows_error(&err),
        };
        self.record_exit(reason);
    }

    /// Checks whether the capture thread is still healthy, returning the exact
    /// [`WindowsError`] if it exited unexpectedly.
    pub fn check_health(&self) -> Result<(), WindowsError> {
        if !self.exited.load(Ordering::Acquire) {
            return Ok(());
        }
        let guard = self
            .reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.as_ref() {
            Some(reason) => Err(reason.to_windows_error()),
            None => Err(WindowsError::ThreadExited),
        }
    }
}

/// Fallback Windows typematic repeat parameters (`SPI_GETKEYBOARDDELAY = 1` ->
/// 500 ms delay; `SPI_GETKEYBOARDSPEED = 31` -> ~30 repeats/s) used if a
/// read-only `SystemParametersInfoW` query fails.
pub const DEFAULT_WINDOWS_KEY_REPEAT: KeyRepeat = KeyRepeat {
    delay: Duration::from_millis(500),
    interval: Duration::from_nanos(33_333_333),
};

/// Converts raw Win32 `SPI_GETKEYBOARDDELAY` (`0..=3`) and
/// `SPI_GETKEYBOARDSPEED` (`0..=31`) values into [`KeyRepeat`].
///
/// Out-of-range values are clamped to `[0, 3]` and `[0, 31]`:
/// - `delay`: `250 ms * (n + 1)` (`250 ms ..= 1000 ms`)
/// - `speed`: linear `2.5 ..= 30.0` repeats/s (`400 ms ..= ~33.3 ms`)
#[must_use]
pub fn windows_key_repeat_from_spi(delay: u32, speed: u32) -> KeyRepeat {
    let clamped_delay = delay.min(3);
    let delay_dur = Duration::from_millis(250 * u64::from(clamped_delay + 1));

    let clamped_speed = speed.min(31);
    let repeats_per_sec = 2.5 + (30.0 - 2.5) * f64::from(clamped_speed) / 31.0;
    let interval = Duration::from_secs_f64(1.0 / repeats_per_sec);

    KeyRepeat {
        delay: delay_dur,
        interval,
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
    fn foreground_integrity_comparison_enforces_uipi_boundaries_and_desktop_state() {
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
            evaluate_foreground_integrity(
                medium,
                InputDesktopState::UserDesktop,
                Ok(SECURITY_MANDATORY_LOW_RID)
            ),
            ForegroundIntegrityVerdict::Allowed
        );
        assert_eq!(
            evaluate_foreground_integrity(
                medium,
                InputDesktopState::UserDesktop,
                Ok(SECURITY_MANDATORY_MEDIUM_RID)
            ),
            ForegroundIntegrityVerdict::Allowed
        );
        assert_eq!(
            evaluate_foreground_integrity(
                medium,
                InputDesktopState::UserDesktop,
                Ok(SECURITY_MANDATORY_MEDIUM_PLUS_RID)
            ),
            ForegroundIntegrityVerdict::BlockedHigherIntegrity {
                daemon_rid: SECURITY_MANDATORY_MEDIUM_RID,
                foreground_rid: Some(SECURITY_MANDATORY_MEDIUM_PLUS_RID),
            }
        );
        assert_eq!(
            evaluate_foreground_integrity(
                medium,
                InputDesktopState::UserDesktop,
                Ok(SECURITY_MANDATORY_HIGH_RID)
            ),
            ForegroundIntegrityVerdict::BlockedHigherIntegrity {
                daemon_rid: SECURITY_MANDATORY_MEDIUM_RID,
                foreground_rid: Some(SECURITY_MANDATORY_HIGH_RID),
            }
        );
        assert_eq!(
            evaluate_foreground_integrity(
                medium,
                InputDesktopState::UserDesktop,
                Err(IntegrityReadError::AccessDenied)
            ),
            ForegroundIntegrityVerdict::BlockedHigherIntegrity {
                daemon_rid: SECURITY_MANDATORY_MEDIUM_RID,
                foreground_rid: None,
            }
        );
        assert_eq!(
            evaluate_foreground_integrity(
                medium,
                InputDesktopState::UserDesktop,
                Err(IntegrityReadError::Unavailable)
            ),
            ForegroundIntegrityVerdict::Allowed
        );

        // `uiAccess` can cross up to High integrity, but not System.
        assert_eq!(
            evaluate_foreground_integrity(
                medium_ui_access,
                InputDesktopState::UserDesktop,
                Ok(SECURITY_MANDATORY_HIGH_RID)
            ),
            ForegroundIntegrityVerdict::Allowed
        );
        assert_eq!(
            evaluate_foreground_integrity(
                medium_ui_access,
                InputDesktopState::UserDesktop,
                Ok(SECURITY_MANDATORY_SYSTEM_RID)
            ),
            ForegroundIntegrityVerdict::BlockedHigherIntegrity {
                daemon_rid: SECURITY_MANDATORY_MEDIUM_RID,
                foreground_rid: Some(SECURITY_MANDATORY_SYSTEM_RID),
            }
        );

        // Elevated daemon can inject into High, blocked on System.
        assert_eq!(
            evaluate_foreground_integrity(
                high,
                InputDesktopState::UserDesktop,
                Ok(SECURITY_MANDATORY_HIGH_RID)
            ),
            ForegroundIntegrityVerdict::Allowed
        );
        assert_eq!(
            evaluate_foreground_integrity(
                high,
                InputDesktopState::UserDesktop,
                Ok(SECURITY_MANDATORY_SYSTEM_RID)
            ),
            ForegroundIntegrityVerdict::BlockedHigherIntegrity {
                daemon_rid: SECURITY_MANDATORY_HIGH_RID,
                foreground_rid: Some(SECURITY_MANDATORY_SYSTEM_RID),
            }
        );

        // Secure desktop and locked session MUST NEVER report Allowed even when
        // foreground window is unreadable (`Unavailable`) or low integrity.
        for desktop in [
            InputDesktopState::SecureDesktop,
            InputDesktopState::SessionLocked,
        ] {
            assert_eq!(
                evaluate_foreground_integrity(high, desktop, Err(IntegrityReadError::Unavailable)),
                ForegroundIntegrityVerdict::BlockedSecureOrLockedDesktop(desktop)
            );
            assert_eq!(
                evaluate_foreground_integrity(high, desktop, Ok(SECURITY_MANDATORY_LOW_RID)),
                ForegroundIntegrityVerdict::BlockedSecureOrLockedDesktop(desktop)
            );
        }
    }

    #[test]
    fn session_desktop_state_machine_handles_lock_unlock_secure_desktop_and_endsession() {
        let mut st = SessionDesktopState::new();
        assert!(st.is_desktop_available());
        assert_eq!(st.desktop_state(), InputDesktopState::UserDesktop);

        // 1. Lock while grabbed -> release centered + clear held state.
        st.grabbed = true;
        let act = st.on_event(SessionDesktopEvent::SessionLocked);
        assert!(!st.is_desktop_available());
        assert!(!st.grabbed);
        assert!(act.release_grab_centered);
        assert!(act.clear_held_state);
        assert_eq!(act.notify_cannot_inject, None);

        // Unlock -> returns to user desktop, clears held state, verifies hooks.
        let act = st.on_event(SessionDesktopEvent::SessionUnlocked);
        assert!(st.is_desktop_available());
        assert!(act.clear_held_state);
        assert!(act.verify_hooks);

        // 2. Lock while controlled -> notify peer TargetLocked + clear held state.
        st.controlled = true;
        let act = st.on_event(SessionDesktopEvent::SessionLocked);
        assert!(!st.is_desktop_available());
        assert!(!st.controlled);
        assert_eq!(
            act.notify_cannot_inject,
            Some(CannotInjectReason::TargetLocked)
        );
        assert!(act.clear_held_state);

        // Secure desktop switch while already locked stays unavailable without duplicate notify.
        let act = st.on_event(SessionDesktopEvent::DesktopSwitched(
            InputDesktopState::SecureDesktop,
        ));
        assert!(!st.is_desktop_available());
        assert_eq!(act, SessionTransitionActions::default());

        // Switching back to UserDesktop while session is still locked stays unavailable.
        let act = st.on_event(SessionDesktopEvent::DesktopSwitched(
            InputDesktopState::UserDesktop,
        ));
        assert!(!st.is_desktop_available());
        assert_eq!(st.desktop_state(), InputDesktopState::SessionLocked);
        assert_eq!(act, SessionTransitionActions::default());

        // Now unlock -> becomes available and verifies hooks.
        let act = st.on_event(SessionDesktopEvent::SessionUnlocked);
        assert!(st.is_desktop_available());
        assert!(act.verify_hooks);

        // 3. Secure desktop switch while controlled -> notify HigherIntegrityForeground.
        st.controlled = true;
        let act = st.on_event(SessionDesktopEvent::DesktopSwitched(
            InputDesktopState::SecureDesktop,
        ));
        assert!(!st.is_desktop_available());
        assert!(!st.controlled);
        assert_eq!(
            act.notify_cannot_inject,
            Some(CannotInjectReason::HigherIntegrityForeground)
        );
        assert!(act.clear_held_state);

        let act = st.on_event(SessionDesktopEvent::DesktopSwitched(
            InputDesktopState::UserDesktop,
        ));
        assert!(st.is_desktop_available());
        assert!(act.verify_hooks);

        // 4. Console/remote disconnect acts like session lock; connect restores.
        st.controlled = true;
        let act = st.on_event(SessionDesktopEvent::SessionDisconnected);
        assert_eq!(
            act.notify_cannot_inject,
            Some(CannotInjectReason::TargetLocked)
        );
        assert!(!st.is_desktop_available());
        let act = st.on_event(SessionDesktopEvent::SessionConnected);
        assert!(st.is_desktop_available());
        assert!(act.verify_hooks);

        // 5. EndSession triggers shutdown and releases any active grab centered.
        st.grabbed = true;
        let act = st.on_event(SessionDesktopEvent::EndSession);
        assert!(act.trigger_shutdown);
        assert!(act.release_grab_centered);
        assert!(act.clear_held_state);
        assert!(!st.is_desktop_available());
    }

    #[test]
    fn hook_loss_while_grabbed_sets_reinstall_and_end_grab_clears_ungrabbed_vks() {
        let state = HookLossState::new(1000);
        assert!(state.ungrabbed_vks.insert(0x5B)); // VK_LWIN
        assert!(state.ungrabbed_vks.insert(0x12)); // VK_MENU

        state.begin_grab(1000);
        // Grab entry keeps ungrabbed_vks so modifiers held before grab release locally.
        assert!(state.grabbed.load(Ordering::Acquire));

        let mut triggered = false;
        for _ in 0..HOOK_LOSS_RAW_MOUSE_THRESHOLD {
            if state.on_raw_mouse(true, 1000 + HOOK_LOSS_SILENCE_MS) {
                triggered = true;
            }
        }
        assert!(triggered, "should emit HookLost once while grabbed");
        assert!(state.hook_lost.load(Ordering::Acquire));
        assert!(
            state.is_reinstall_needed(),
            "hook loss while grabbed must still schedule hook reinstallation"
        );
        assert!(state.take_reinstall_needed());
        assert!(!state.take_reinstall_needed());

        // Ending grab clears stale pre-grab VKs so they cannot leak into subsequent grabs.
        state.end_grab();
        assert!(!state.grabbed.load(Ordering::Acquire));
        assert!(!state.ungrabbed_vks.remove(0x5B));
        assert!(!state.ungrabbed_vks.remove(0x12));

        // Keyboard hook loss while ungrabbed does not emit grabbed HookLost,
        // yet still flags reinstall_needed so hooks recover in the background.
        let mut ungrabbed_triggered = false;
        for _ in 0..HOOK_LOSS_RAW_KBD_THRESHOLD {
            if state.on_raw_keyboard(true, 1500 + HOOK_LOSS_SILENCE_MS) {
                ungrabbed_triggered = true;
            }
        }
        assert!(!ungrabbed_triggered);
        assert!(state.is_reinstall_needed());
    }

    #[test]
    fn hook_reinstall_tracker_backs_off_and_resets() {
        let mut tracker = HookReinstallTracker::new();
        for &expected_ms in &HOOK_REINSTALL_BACKOFF_MS {
            assert_eq!(tracker.on_failure(), Some(expected_ms));
        }
        assert_eq!(tracker.on_failure(), None);

        tracker.on_success();
        assert_eq!(tracker.on_failure(), Some(HOOK_REINSTALL_BACKOFF_MS[0]));
    }

    #[test]
    fn unreadable_desktop_query_is_unknown_never_secure_or_unavailable() {
        assert_eq!(
            classify_desktop_query(false, false, None),
            InputDesktopState::Unknown
        );
        assert_eq!(
            classify_desktop_query(false, true, None),
            InputDesktopState::Unknown
        );
        assert_eq!(
            classify_desktop_query(false, true, Some("Default")),
            InputDesktopState::UserDesktop
        );
        assert_eq!(
            classify_desktop_query(false, true, Some("default")),
            InputDesktopState::UserDesktop
        );
        assert_eq!(
            classify_desktop_query(false, true, Some("Winlogon")),
            InputDesktopState::SecureDesktop
        );
        assert_eq!(
            classify_desktop_query(true, true, Some("Default")),
            InputDesktopState::SessionLocked
        );

        let mut st = SessionDesktopState::new();
        st.controlled = true;
        let act = st.on_event(SessionDesktopEvent::DesktopSwitched(
            InputDesktopState::Unknown,
        ));
        assert_eq!(st.desktop_state(), InputDesktopState::Unknown);
        assert!(st.is_desktop_available());
        assert!(st.controlled);
        assert_eq!(act, SessionTransitionActions::default());

        // Switching back to UserDesktop after Unknown does not trigger spurious hook reinstall.
        let act = st.on_event(SessionDesktopEvent::DesktopSwitched(
            InputDesktopState::UserDesktop,
        ));
        assert_eq!(st.desktop_state(), InputDesktopState::UserDesktop);
        assert!(st.is_desktop_available());
        assert_eq!(act, SessionTransitionActions::default());

        // Foreground integrity still evaluates normally when desktop state is Unknown.
        let high = ProcessPrivilege {
            integrity_rid: SECURITY_MANDATORY_HIGH_RID,
            ui_access: false,
        };
        assert_eq!(
            evaluate_foreground_integrity(
                high,
                InputDesktopState::Unknown,
                Ok(SECURITY_MANDATORY_MEDIUM_RID)
            ),
            ForegroundIntegrityVerdict::Allowed
        );
        assert_eq!(
            evaluate_foreground_integrity(
                high,
                InputDesktopState::Unknown,
                Err(IntegrityReadError::AccessDenied)
            ),
            ForegroundIntegrityVerdict::BlockedHigherIntegrity {
                daemon_rid: SECURITY_MANDATORY_HIGH_RID,
                foreground_rid: None,
            }
        );
    }

    #[test]
    fn capture_thread_health_propagates_precise_exit_reasons_and_first_reason_wins() {
        let h_win32 = CaptureThreadHealth::new();
        assert!(h_win32.check_health().is_ok());
        h_win32.record_loop_result(Err(WindowsError::MessageLoopFailed {
            api: "GetMessageW",
            source: std::io::Error::from_raw_os_error(5),
        }));
        assert!(h_win32.is_exited());
        let err = h_win32.check_health().unwrap_err();
        match err {
            WindowsError::MessageLoopFailed { api, source } => {
                assert_eq!(api, "GetMessageW");
                assert_eq!(source.raw_os_error(), Some(5));
            }
            other => panic!("expected MessageLoopFailed, got {other:?}"),
        }

        // Subsequent record_exit calls do not overwrite the initial cause.
        h_win32.record_exit(ThreadExitReason::UnexpectedExit("later".to_string()));
        assert!(matches!(
            h_win32.check_health().unwrap_err(),
            WindowsError::MessageLoopFailed {
                api: "GetMessageW",
                ..
            }
        ));

        // Returning Ok(()) without shutdown requested surfaces UnexpectedMessageLoopExit.
        let h_unreq = CaptureThreadHealth::new();
        h_unreq.record_loop_result(Ok(()));
        let err = h_unreq.check_health().unwrap_err();
        assert!(matches!(
            err,
            WindowsError::UnexpectedMessageLoopExit { .. }
        ));

        // Returning Ok(()) after mark_shutdown_requested records ShutdownRequested.
        let h_shut = CaptureThreadHealth::new();
        h_shut.mark_shutdown_requested();
        h_shut.record_loop_result(Ok(()));
        assert!(h_shut.is_exited());
        assert!(
            h_shut
                .check_health()
                .unwrap_err()
                .to_string()
                .contains("shutdown request")
        );

        // Hook reinstall failure preserves attempts and OS error.
        let h_reinstall = CaptureThreadHealth::new();
        h_reinstall.record_loop_result(Err(WindowsError::HookReinstallFailed {
            attempts: 7,
            source: std::io::Error::from_raw_os_error(1428),
        }));
        match h_reinstall.check_health().unwrap_err() {
            WindowsError::HookReinstallFailed { attempts, source } => {
                assert_eq!(attempts, 7);
                assert_eq!(source.raw_os_error(), Some(1428));
            }
            other => panic!("expected HookReinstallFailed, got {other:?}"),
        }

        // Panic payload formatting and propagation.
        let str_payload: Box<dyn Any + Send> = Box::new("index out of bounds");
        assert_eq!(format_panic_payload(&*str_payload), "index out of bounds");
        let string_payload: Box<dyn Any + Send> = Box::new(String::from("owned panic"));
        assert_eq!(format_panic_payload(&*string_payload), "owned panic");

        let h_panic = CaptureThreadHealth::new();
        h_panic.record_exit(ThreadExitReason::Panicked {
            thread: "omniput-win-capture",
            detail: format_panic_payload(&*str_payload),
        });
        match h_panic.check_health().unwrap_err() {
            WindowsError::ThreadPanicked { thread, detail } => {
                assert_eq!(thread, "omniput-win-capture");
                assert_eq!(detail, "index out of bounds");
            }
            other => panic!("expected ThreadPanicked, got {other:?}"),
        }
    }

    #[test]
    fn windows_key_repeat_from_spi_maps_and_clamps_ranges() {
        let min = windows_key_repeat_from_spi(0, 0);
        assert_eq!(min.delay, Duration::from_millis(250));
        assert_eq!(min.interval, Duration::from_millis(400));

        let mid = windows_key_repeat_from_spi(1, 15);
        assert_eq!(mid.delay, Duration::from_millis(500));
        // rate = 2.5 + 27.5 * 15 / 31 ~= 15.806 repeats/s -> ~63.265 ms
        assert!(
            mid.interval > Duration::from_millis(62) && mid.interval < Duration::from_millis(65)
        );

        let max = windows_key_repeat_from_spi(3, 31);
        assert_eq!(max.delay, Duration::from_millis(1000));
        assert!(
            max.interval > Duration::from_millis(33) && max.interval < Duration::from_millis(34)
        );

        // Out-of-range values clamp to (3, 31).
        assert_eq!(windows_key_repeat_from_spi(99, 99), max);
    }

    #[test]
    fn local_remap_suppresses_active_key_and_passes_unmapped_keys() {
        let state = HookLossState::new(0);
        let takeover = AtomicBool::new(false);
        state.local_remap.set_active_keys(&[KeyCode::A]);

        // Physical 'A' (Set 1 scancode 0x1E, VK_A = 0x41) is suppressed on Press, repeat Press, and Release.
        assert_eq!(
            state.evaluate_ungrabbed_key(false, false, true, 0x1E, 0, 0x41, true, &takeover),
            UngrabbedKeyDecision::SuppressLocalRemap {
                code: KeyCode::A,
                state: KeyState::Press,
            }
        );
        // Typematic repeat while held is also suppressed and forwarded as Press.
        assert_eq!(
            state.evaluate_ungrabbed_key(false, false, true, 0x1E, 0, 0x41, true, &takeover),
            UngrabbedKeyDecision::SuppressLocalRemap {
                code: KeyCode::A,
                state: KeyState::Press,
            }
        );
        assert_eq!(
            state.evaluate_ungrabbed_key(false, false, true, 0x1E, 0, 0x41, false, &takeover),
            UngrabbedKeyDecision::SuppressLocalRemap {
                code: KeyCode::A,
                state: KeyState::Release,
            }
        );

        // Physical 'B' (Set 1 scancode 0x30, VK_B = 0x42) is unmapped and passes through untouched.
        assert_eq!(
            state.evaluate_ungrabbed_key(false, false, false, 0x30, 0, 0x42, true, &takeover),
            UngrabbedKeyDecision::PassThrough
        );
        assert_eq!(
            state.evaluate_ungrabbed_key(false, false, false, 0x30, 0, 0x42, false, &takeover),
            UngrabbedKeyDecision::PassThrough
        );
        // With observe_ungrabbed_keys enabled, unmapped keys are still observed without suppression.
        assert_eq!(
            state.evaluate_ungrabbed_key(false, false, true, 0x30, 0, 0x42, true, &takeover),
            UngrabbedKeyDecision::Observe {
                local_takeover: false,
            }
        );
        assert_eq!(
            state.evaluate_ungrabbed_key(false, false, true, 0x30, 0, 0x42, false, &takeover),
            UngrabbedKeyDecision::Observe {
                local_takeover: false,
            }
        );
    }

    #[test]
    fn local_remap_never_triggers_on_injected_or_controlled_keys() {
        let state = HookLossState::new(0);
        let takeover = AtomicBool::new(false);
        state.local_remap.set_active_keys(&[KeyCode::A]);

        // Injected 'A' never triggers local remap (zero recursion on swap(A, B) or remap(A, A)).
        assert_eq!(
            state.evaluate_ungrabbed_key(true, false, true, 0x1E, 0, 0x41, true, &takeover),
            UngrabbedKeyDecision::PassThrough
        );
        assert_eq!(
            state.evaluate_ungrabbed_key(true, false, true, 0x1E, 0, 0x41, false, &takeover),
            UngrabbedKeyDecision::PassThrough
        );

        // While remotely controlled, physical 'A' reports LocalTakeover instead of local remap.
        assert_eq!(
            state.evaluate_ungrabbed_key(false, true, false, 0x1E, 0, 0x41, true, &takeover),
            UngrabbedKeyDecision::PassThroughLocalTakeover
        );
        assert!(takeover.load(Ordering::Acquire));
    }

    #[test]
    fn local_remap_clearing_bitset_mid_hold_still_suppresses_matching_release() {
        let state = HookLossState::new(0);
        let takeover = AtomicBool::new(false);
        state.local_remap.set_active_keys(&[KeyCode::A]);

        // Press 'A' while active -> suppressed.
        assert_eq!(
            state.evaluate_ungrabbed_key(false, false, false, 0x1E, 0, 0x41, true, &takeover),
            UngrabbedKeyDecision::SuppressLocalRemap {
                code: KeyCode::A,
                state: KeyState::Press,
            }
        );

        // Clear active filter mid-hold (e.g. pause or rule hot-reload).
        state.local_remap.set_active_keys(&[]);
        assert!(state.local_remap.may_intercept());

        // Matching Release of 'A' is still suppressed cleanly.
        assert_eq!(
            state.evaluate_ungrabbed_key(false, false, false, 0x1E, 0, 0x41, false, &takeover),
            UngrabbedKeyDecision::SuppressLocalRemap {
                code: KeyCode::A,
                state: KeyState::Release,
            }
        );
        assert!(!state.local_remap.may_intercept());

        // Subsequent Press/Release of 'A' passes straight through untouched.
        assert_eq!(
            state.evaluate_ungrabbed_key(false, false, false, 0x1E, 0, 0x41, true, &takeover),
            UngrabbedKeyDecision::PassThrough
        );
        assert_eq!(
            state.evaluate_ungrabbed_key(false, false, false, 0x1E, 0, 0x41, false, &takeover),
            UngrabbedKeyDecision::PassThrough
        );
    }

    #[test]
    fn local_remap_begin_grab_clears_suppressed_state() {
        let state = HookLossState::new(0);
        let takeover = AtomicBool::new(false);
        state.local_remap.set_active_keys(&[KeyCode::A]);

        // Press 'A' while ungrabbed -> suppressed.
        assert_eq!(
            state.evaluate_ungrabbed_key(false, false, false, 0x1E, 0, 0x41, true, &takeover),
            UngrabbedKeyDecision::SuppressLocalRemap {
                code: KeyCode::A,
                state: KeyState::Press,
            }
        );
        assert!(state.local_remap.may_intercept());

        // Clear active keys and enter/exit a KVM grab: no stale suppressed state lingers.
        state.local_remap.set_active_keys(&[]);
        state.begin_grab(10);
        assert!(!state.local_remap.may_intercept());
        state.end_grab();
        assert!(!state.local_remap.may_intercept());
    }
}
