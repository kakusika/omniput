//! Linux `evdev` → `omniput-remap-engine` → `uinput` host loop.
//!
//! # Safety & Hot-Path Guarantees
//!
//! - Zero `unsafe` code (`unsafe_code = "forbid"`).
//! - Every grabbed physical keyboard is wrapped in [`GrabbedDevice`], an RAII
//!   guard that unconditionally calls `ungrab()` on `Drop`.
//! - Our own `uinput` virtual device ([`VIRTUAL_DEVICE_NAME`]) is strictly
//!   excluded from discovery so infinite feedback loops are impossible.
//! - Hardware key-repeat events (`EV_KEY` with `value == 2`) are ignored so
//!   holding a key never falsely triggers the pre-stage emergency guard or
//!   double-presses `KeymapStage`; the Wayland compositor / kernel generates
//!   software repeat from Press/Release transitions.
//! - On `SIGINT` / `SIGTERM`, all held output keys are released on the virtual
//!   keyboard and every [`GrabbedDevice`] is dropped before exit.
//! - Never logs or persists which keys the user presses.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::Instant;

use evdev::uinput::VirtualDevice;
use evdev::{AttributeSet, AttributeSetRef, Device, EventType, InputEvent};
use omniput_config::RuleSet;
use omniput_ipc::IpcEndpoint;
use omniput_proto::{Event, KeyCode, KeyState};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
use rustix::io::{Errno, read, write};
use rustix::pipe::{PipeFlags, pipe_with};

use crate::ipc::{IpcSupervisorConfig, IpcSupervisorHandle, IpcUpdate};
use crate::pipeline::InputdEngine;

/// Device name advertised by our `uinput` virtual keyboard.
pub const VIRTUAL_DEVICE_NAME: &str = "omniput-inputd virtual keyboard";

const VIRTUAL_DEVICE_PREFIX: &str = "omniput-inputd";
const DEV_INPUT_DIR: &str = "/dev/input";

/// Highest standard Linux keyboard `KEY_*` code advertised on our `uinput`
/// virtual keyboard (`KEY_MICMUTE = 248`), strictly below `BTN_MISC` (`0x100`)
/// so `libinput`/`udev` always classify it as a pure keyboard.
const MAX_KEYBOARD_KEY_CODE: u16 = 248;

/// Maximum keycode tracked in our stack-allocated held-output bitset.
const HELD_BITSET_WORDS: usize = 12; // 12 * 64 = 768 codes (covers 0..=767)

/// Maximum number of simultaneously grabbed physical keyboards polled on the
/// stack without per-iteration heap allocation.
const MAX_GRABBED_DEVICES: usize = 32;
const MAX_POLL_FDS: usize = 2 + MAX_GRABBED_DEVICES;

/// Pure predicate deciding whether a Linux `evdev` device is a physical
/// keyboard that `omniput-inputd` should grab and remap.
///
/// Rejects our own `uinput` virtual keyboard, mice, touchpads, power buttons,
/// and consumer-control interfaces while accepting standard and compact/split
/// keyboards (e.g. Corne, HHKB, laptop keyboards).
pub(crate) fn is_remappable_keyboard_with(name: &str, has_key: impl Fn(u16) -> bool) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with(VIRTUAL_DEVICE_PREFIX)
        || lower.starts_with("omniput-tablet")
        || lower.contains("omniput virtual")
    {
        return false;
    }

    let has_alpha_keyboard =
        has_key(KeyCode::A.raw()) && has_key(KeyCode::Z.raw()) && has_key(KeyCode::ENTER.raw());
    let has_minimal_keyboard = has_key(KeyCode::ESC.raw())
        && has_key(KeyCode::ENTER.raw())
        && has_key(KeyCode::SPACE.raw());

    has_alpha_keyboard || has_minimal_keyboard
}

/// Slice-based wrapper around [`is_remappable_keyboard_with`] for unit tests.
#[cfg(test)]
pub(crate) fn is_remappable_keyboard(name: &str, supported_keys: &[u16]) -> bool {
    is_remappable_keyboard_with(name, |code| supported_keys.contains(&code))
}

fn is_remappable_keyboard_attr(name: &str, keys: &AttributeSetRef<evdev::KeyCode>) -> bool {
    is_remappable_keyboard_with(name, |code| keys.contains(evdev::KeyCode::new(code)))
}

/// RAII guard owning an exclusively grabbed physical `evdev` keyboard.
///
/// Dropping [`GrabbedDevice`] unconditionally releases `EVIOCGRAB`.
struct GrabbedDevice {
    path: PathBuf,
    name: String,
    device: Device,
    grabbed: bool,
}

impl GrabbedDevice {
    fn open_and_grab(path: PathBuf) -> io::Result<Option<Self>> {
        let mut device = Device::open(&path)?;
        let name = device.name().unwrap_or("").to_string();

        let Some(keys) = device.supported_keys() else {
            return Ok(None);
        };
        if !is_remappable_keyboard_attr(&name, keys) {
            return Ok(None);
        }

        device.set_nonblocking(true)?;
        device.grab()?;

        Ok(Some(Self {
            path,
            name,
            device,
            grabbed: true,
        }))
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn name(&self) -> &str {
        &self.name
    }
}

impl AsFd for GrabbedDevice {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.device.as_fd()
    }
}

impl Drop for GrabbedDevice {
    fn drop(&mut self) {
        if self.grabbed {
            let _ = self.device.ungrab();
            self.grabbed = false;
        }
    }
}

/// Allocation-free `uinput` virtual keyboard with held-output key tracking so
/// emergency escapes and shutdowns never leave a key stuck down.
struct VirtualKeyboard {
    device: VirtualDevice,
    held: [u64; HELD_BITSET_WORDS],
}

impl VirtualKeyboard {
    fn create() -> io::Result<Self> {
        let mut keys = AttributeSet::<evdev::KeyCode>::new();
        for code in 1..=MAX_KEYBOARD_KEY_CODE {
            keys.insert(evdev::KeyCode::new(code));
        }

        let device = VirtualDevice::builder()?
            .name(VIRTUAL_DEVICE_NAME)
            .with_keys(&keys)?
            .build()?;

        Ok(Self {
            device,
            held: [0u64; HELD_BITSET_WORDS],
        })
    }

    fn set_held(&mut self, raw: u16, pressed: bool) {
        let idx = usize::from(raw) / 64;
        let bit = usize::from(raw) % 64;
        if idx < HELD_BITSET_WORDS {
            if pressed {
                self.held[idx] |= 1u64 << bit;
            } else {
                self.held[idx] &= !(1u64 << bit);
            }
        }
    }

    fn emit_event(&mut self, ev: Event) {
        if let Event::Key { code, state } = ev {
            let pressed = state.is_pressed();
            let value = i32::from(pressed);
            self.set_held(code.raw(), pressed);
            let input_ev = InputEvent::new(EventType::KEY.0, code.raw(), value);
            let _ = self.device.emit(&[input_ev]);
        }
    }

    fn release_all_held(&mut self) {
        for word_idx in 0..HELD_BITSET_WORDS {
            let mut word = self.held[word_idx];
            if word == 0 {
                continue;
            }
            self.held[word_idx] = 0;
            while word != 0 {
                let bit = word.trailing_zeros() as usize;
                word &= word - 1;
                let code = (word_idx * 64 + bit) as u16;
                let input_ev = InputEvent::new(EventType::KEY.0, code, 0);
                let _ = self.device.emit(&[input_ev]);
            }
        }
    }
}

impl Drop for VirtualKeyboard {
    fn drop(&mut self) {
        self.release_all_held();
    }
}

/// Options passed from the CLI to the Linux `evdev` host loop.
pub struct HostOptions {
    pub ipc_endpoint: Option<IpcEndpoint>,
    pub local_name: Option<String>,
    pub standalone_rules: Option<(String, RuleSet)>,
}

/// Runs the Linux `evdev` → `omniput-remap-engine` → `uinput` host loop until
/// `SIGINT` or `SIGTERM` is received.
pub fn run(options: HostOptions) -> Result<(), String> {
    let shutdown = Arc::new(AtomicBool::new(false));
    let (wake_rx, wake_tx) = pipe_with(PipeFlags::NONBLOCK | PipeFlags::CLOEXEC)
        .map_err(|e| format!("failed to create wake pipe: {e}"))?;

    let sigint_fd = wake_tx
        .try_clone()
        .map_err(|e| format!("failed to clone wake fd for SIGINT: {e}"))?;
    let sigterm_fd = wake_tx
        .try_clone()
        .map_err(|e| format!("failed to clone wake fd for SIGTERM: {e}"))?;

    signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&shutdown))
        .map_err(|e| format!("failed to register SIGINT flag: {e}"))?;
    signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&shutdown))
        .map_err(|e| format!("failed to register SIGTERM flag: {e}"))?;
    signal_hook::low_level::pipe::register(signal_hook::consts::SIGINT, fs::File::from(sigint_fd))
        .map_err(|e| format!("failed to register SIGINT wake pipe: {e}"))?;
    signal_hook::low_level::pipe::register(
        signal_hook::consts::SIGTERM,
        fs::File::from(sigterm_fd),
    )
    .map_err(|e| format!("failed to register SIGTERM wake pipe: {e}"))?;

    let mut vkbd = VirtualKeyboard::create().map_err(|e| {
        format!("failed to create uinput virtual keyboard (ensure /dev/uinput is accessible): {e}")
    })?;

    let inotify_fd = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC)
        .map_err(|e| format!("failed to initialize inotify: {e}"))?;
    inotify::add_watch(
        &inotify_fd,
        DEV_INPUT_DIR,
        WatchFlags::CREATE | WatchFlags::ATTRIB | WatchFlags::DELETE,
    )
    .map_err(|e| format!("failed to watch {DEV_INPUT_DIR} with inotify: {e}"))?;

    let mut engine = InputdEngine::new();
    if let Some((local_name, ruleset)) = &options.standalone_rules {
        engine.update_rules(local_name, ruleset, |ev| vkbd.emit_event(ev));
    }

    let wake_tx_ipc = wake_tx;
    let wake_cb: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let _ = write(&wake_tx_ipc, &[1u8]);
    });

    let (mut ipc_handle, ipc_rx): (IpcSupervisorHandle, Receiver<IpcUpdate>) =
        IpcSupervisorHandle::spawn(
            IpcSupervisorConfig {
                endpoint: options.ipc_endpoint,
                local_name_override: options.local_name,
            },
            wake_cb,
        )
        .map_err(|e| format!("failed to spawn IPC supervisor thread: {e}"))?;

    let mut devices: Vec<GrabbedDevice> = Vec::new();
    scan_and_grab_keyboards(&mut devices);

    eprintln!(
        "omniput-inputd: started ({} physical keyboard(s) grabbed; virtual output `{VIRTUAL_DEVICE_NAME}`)",
        devices.len()
    );

    let mut inotify_buf = [MaybeUninit::<u8>::uninit(); 4096];
    let mut wake_buf = [0u8; 64];
    let mut device_events: Vec<(usize, PollFlags)> = Vec::with_capacity(MAX_GRABBED_DEVICES);
    let mut disconnected_indices: Vec<usize> = Vec::with_capacity(MAX_GRABBED_DEVICES);

    while !shutdown.load(Ordering::Acquire) {
        let timeout = engine.next_deadline().map(|dl| {
            let dur = dl.saturating_duration_since(Instant::now());
            Timespec {
                tv_sec: dur.as_secs() as i64,
                tv_nsec: dur.subsec_nanos() as i64,
            }
        });

        device_events.clear();
        let (res, wake_ready, inotify_ready) = {
            let mut poll_fds: [PollFd<'_>; MAX_POLL_FDS] =
                std::array::from_fn(|_| PollFd::new(&wake_rx, PollFlags::empty()));
            poll_fds[0] = PollFd::new(&wake_rx, PollFlags::IN);
            poll_fds[1] = PollFd::new(&inotify_fd, PollFlags::IN);
            let dev_count = devices.len().min(MAX_GRABBED_DEVICES);
            for (idx, dev) in devices.iter().take(dev_count).enumerate() {
                poll_fds[2 + idx] = PollFd::new(dev, PollFlags::IN);
            }

            let res = poll(&mut poll_fds[..2 + dev_count], timeout.as_ref());
            let wake_ready = poll_fds[0].revents().contains(PollFlags::IN);
            let inotify_ready = poll_fds[1].revents().contains(PollFlags::IN);
            for (idx, pfd) in poll_fds[2..2 + dev_count].iter().enumerate() {
                let rev = pfd.revents();
                if !rev.is_empty() {
                    device_events.push((idx, rev));
                }
            }
            (res, wake_ready, inotify_ready)
        };
        if let Err(err) = res
            && err != Errno::INTR
        {
            eprintln!("omniput-inputd: poll error: {err}");
            break;
        }

        if shutdown.load(Ordering::Acquire) {
            break;
        }

        if wake_ready {
            drain_pipe(&wake_rx, &mut wake_buf);
            while let Ok(update) = ipc_rx.try_recv() {
                match update {
                    IpcUpdate::Rules(snapshot) => {
                        engine.update_rules(&snapshot.local_name, &snapshot.ruleset, |ev| {
                            vkbd.emit_event(ev);
                        });
                        engine.set_paused(snapshot.paused, |ev| vkbd.emit_event(ev));
                    }
                    IpcUpdate::OverlayHotkeys(bindings) => {
                        engine.set_overlay_hotkeys(bindings);
                    }
                    IpcUpdate::FocusLocal(is_local) => {
                        engine.set_focus_local(is_local, |ev| vkbd.emit_event(ev));
                    }
                }
            }
        }

        if inotify_ready {
            drain_inotify(&inotify_fd, &mut inotify_buf);
            scan_and_grab_keyboards(&mut devices);
        }

        disconnected_indices.clear();
        let now = Instant::now();
        for &(idx, revents) in &device_events {
            if revents.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL) {
                disconnected_indices.push(idx);
                continue;
            }
            if !revents.contains(PollFlags::IN) {
                continue;
            }

            let dev = &mut devices[idx];
            match dev.device.fetch_events() {
                Ok(events) => {
                    for ev in events {
                        if ev.event_type() != EventType::KEY {
                            continue;
                        }
                        // 0 = Release, 1 = Press, 2 = Repeat (ignored so
                        // compositor handles software repeat and held keys
                        // never trip the pre-stage emergency guard).
                        let state = match ev.value() {
                            0 => KeyState::Release,
                            1 => KeyState::Press,
                            _ => continue,
                        };
                        let code = KeyCode::from_raw(ev.code());
                        let outcome = engine.on_raw_key(code, state, now, |out_ev| {
                            vkbd.emit_event(out_ev);
                        });
                        if outcome.emergency_tripped {
                            vkbd.release_all_held();
                            ipc_handle.report_emergency_pause();
                            eprintln!(
                                "omniput-inputd: emergency escape triggered; remapping paused"
                            );
                        }
                        if let Some((binding_idx, event)) = outcome.overlay_event
                            && let Some(id) = engine.overlay_hotkey_id(binding_idx)
                        {
                            ipc_handle.trigger_overlay_event(Arc::clone(id), event);
                        }
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => {
                    disconnected_indices.push(idx);
                }
            }
        }

        // Drop disconnected devices in reverse order so indices stay valid.
        disconnected_indices.sort_unstable();
        disconnected_indices.dedup();
        for idx in disconnected_indices.iter().rev().copied() {
            let removed = devices.swap_remove(idx);
            eprintln!(
                "omniput-inputd: detached keyboard `{}` ({})",
                removed.name(),
                removed.path().display()
            );
        }

        // Drive time-based stages (`tap_hold` timeouts).
        engine.on_tick(Instant::now(), |ev| vkbd.emit_event(ev));
    }

    eprintln!("omniput-inputd: shutting down, releasing held keys and ungrabbing keyboards");
    engine.flush_all(|ev| vkbd.emit_event(ev));
    vkbd.release_all_held();
    devices.clear();
    ipc_handle.shutdown();

    Ok(())
}

fn scan_and_grab_keyboards(devices: &mut Vec<GrabbedDevice>) {
    let grabbed_paths: HashSet<PathBuf> = devices.iter().map(|d| d.path().to_path_buf()).collect();

    let Ok(entries) = fs::read_dir(DEV_INPUT_DIR) else {
        return;
    };

    let mut candidates: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("event"))
        })
        .collect();
    candidates.sort();

    for path in candidates {
        if devices.len() >= MAX_GRABBED_DEVICES {
            break;
        }
        if grabbed_paths.contains(&path) {
            continue;
        }
        match GrabbedDevice::open_and_grab(path.clone()) {
            Ok(Some(grabbed)) => {
                eprintln!(
                    "omniput-inputd: grabbed keyboard `{}` ({})",
                    grabbed.name(),
                    grabbed.path().display()
                );
                devices.push(grabbed);
            }
            Ok(None) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::PermissionDenied
                        | io::ErrorKind::NotFound
                        | io::ErrorKind::ResourceBusy
                ) => {}
            Err(err) => {
                eprintln!("omniput-inputd: skipping {}: {err}", path.display());
            }
        }
    }
}

fn drain_pipe(fd: &OwnedFd, buf: &mut [u8]) {
    loop {
        match read(fd, &mut *buf) {
            Ok(0) => break,
            Ok(_) => continue,
            Err(Errno::AGAIN | Errno::INTR) => break,
            Err(_) => break,
        }
    }
}

fn drain_inotify(fd: &OwnedFd, buf: &mut [MaybeUninit<u8>]) {
    loop {
        match read(fd, &mut *buf) {
            Ok(([], _)) => break,
            Ok(_) => continue,
            Err(Errno::AGAIN | Errno::INTR) => break,
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn standard_keyboard_keys() -> Vec<u16> {
        (1..=MAX_KEYBOARD_KEY_CODE).collect()
    }

    #[test]
    fn accepts_physical_keyboards_including_corne() {
        let keys = standard_keyboard_keys();
        assert!(is_remappable_keyboard("foostan Corne Keyboard", &keys));
        assert!(is_remappable_keyboard(
            "AT Translated Set 2 keyboard",
            &keys
        ));
        assert!(is_remappable_keyboard(
            "HHKB-Hybrid_1 Keyboard",
            &[
                KeyCode::ESC.raw(),
                KeyCode::ENTER.raw(),
                KeyCode::SPACE.raw(),
            ]
        ));
    }

    #[test]
    fn rejects_own_virtual_keyboard() {
        let keys = standard_keyboard_keys();
        assert!(!is_remappable_keyboard(VIRTUAL_DEVICE_NAME, &keys));
        assert!(!is_remappable_keyboard("omniput-inputd test", &keys));
        assert!(!is_remappable_keyboard("OMNIPUT-INPUTD Virtual", &keys));
        assert!(!is_remappable_keyboard(
            "omniput-tablet virtual keyboard",
            &keys
        ));
    }

    #[test]
    fn rejects_mice_touchpads_and_power_buttons() {
        // Mouse buttons (BTN_LEFT = 0x110, BTN_RIGHT = 0x111, BTN_MIDDLE = 0x112)
        assert!(!is_remappable_keyboard(
            "Logitech MX Master 3",
            &[0x110, 0x111, 0x112]
        ));
        // Touchpad (BTN_LEFT, BTN_TOUCH = 0x14a, BTN_TOOL_FINGER = 0x145)
        assert!(!is_remappable_keyboard(
            "ELAN0678:00 Touchpad",
            &[0x110, 0x145, 0x14a]
        ));
        // Power button (KEY_POWER = 116)
        assert!(!is_remappable_keyboard(
            "Power Button",
            &[KeyCode::POWER.raw()]
        ));
        // Empty key set
        assert!(!is_remappable_keyboard("Some Sensor", &[]));
    }
}
