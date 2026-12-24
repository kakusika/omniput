//! Linux `evdev` + `uinput` backend for `omniput-tablet`.
//!
//! - Pad devices (`BTN_0`.. / `ABS_WHEEL`) are grabbed exclusively and mapped to
//!   key chords (`uinput` virtual keyboard or `InjectKeyChord` IPC) and
//!   `omniput-overlay` control commands.
//! - Pen devices (`BTN_TOOL_PEN` + `ABS_X`/`ABS_Y`) are passed through to a
//!   cloned `uinput` virtual tablet (preserving axis ranges/resolutions,
//!   pressure, tilt, and nib touch) while replacing configured stylus buttons
//!   (`BTN_STYLUS*`) and rewriting the position to cover the chosen displays
//!   ([`crate::mapping`]).

use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender};

use evdev::uinput::VirtualDevice;
use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSet, Device, EventType, InputEvent, KeyCode as EvKey,
    UinputAbsSetup,
};
use omniput_ipc::IpcEndpoint;
use omniput_proto::KeyCode;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
use rustix::io::{Errno, read, write};
use rustix::pipe::{PipeFlags, pipe_with};

use crate::config::PointerMode;
use crate::engine::{TabletEngine, TabletOutputEvent};
use crate::ipc::{self, Notifier, TabletInput};
use crate::mapping::{Axis, PenMap};
use crate::outline;

const DEV_INPUT_DIR: &str = "/dev/input";
const VIRTUAL_PREFIX: &str = "omniput-tablet";
const VIRTUAL_KEYBOARD_NAME: &str = "omniput-tablet virtual keyboard";
const MAX_KEYBOARD_KEY_CODE: u16 = 248;

pub fn create_wakeup_notifier() -> (OwnedFd, Box<dyn Fn() + Send + Sync>) {
    let (read_fd, write_fd) =
        pipe_with(PipeFlags::NONBLOCK | PipeFlags::CLOEXEC).expect("failed to create wakeup pipe");
    let writer = Arc::new(write_fd);
    let wake = Box::new(move || {
        let _ = write(&*writer, &[1u8]);
    });
    (read_fd, wake)
}

fn is_position(abs_code: u16) -> bool {
    abs_code == AbsoluteAxisCode::ABS_X.0 || abs_code == AbsoluteAxisCode::ABS_Y.0
}

fn is_excluded_device(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with(VIRTUAL_PREFIX) || lower.contains("omniput virtual")
}

fn is_tablet_pen(dev: &Device) -> bool {
    let Some(keys) = dev.supported_keys() else {
        return false;
    };
    let Some(abs) = dev.supported_absolute_axes() else {
        return false;
    };
    keys.contains(EvKey::BTN_TOOL_PEN)
        && abs.contains(AbsoluteAxisCode::ABS_X)
        && abs.contains(AbsoluteAxisCode::ABS_Y)
}

fn is_tablet_pad(dev: &Device) -> bool {
    if is_tablet_pen(dev) {
        return false;
    }
    let has_pad_btn = dev.supported_keys().is_some_and(|keys| {
        keys.contains(EvKey::BTN_0)
            || keys.contains(EvKey::BTN_1)
            || keys.contains(EvKey::BTN_SOUTH)
    });
    let has_wheel = dev
        .supported_absolute_axes()
        .is_some_and(|abs| abs.contains(AbsoluteAxisCode::ABS_WHEEL));
    has_pad_btn || has_wheel
}

fn build_virtual_keyboard() -> io::Result<VirtualDevice> {
    let mut keys = AttributeSet::<EvKey>::new();
    for code in 1..=MAX_KEYBOARD_KEY_CODE {
        keys.insert(EvKey::new(code));
    }
    VirtualDevice::builder()?
        .name(VIRTUAL_KEYBOARD_NAME)
        .with_keys(&keys)?
        .build()
}

fn build_virtual_pen(src: &Device, src_name: &str) -> io::Result<VirtualDevice> {
    let vname = format!("{VIRTUAL_PREFIX} pen: {src_name}");
    let mut builder = VirtualDevice::builder()?
        .name(&vname)
        .input_id(src.input_id());
    if let Some(keys) = src.supported_keys() {
        builder = builder.with_keys(keys)?;
    }
    if let Some(props) = src.properties().iter().next().map(|_| src.properties()) {
        builder = builder.with_properties(props)?;
    }
    if let Some(msc) = src.misc_properties() {
        builder = builder.with_msc(msc)?;
    }
    if let Ok(abs_state) = src.get_abs_state()
        && let Some(axes) = src.supported_absolute_axes()
    {
        for axis in axes.iter() {
            let idx = axis.0 as usize;
            if let Some(info) = abs_state.get(idx) {
                let setup = UinputAbsSetup::new(
                    axis,
                    AbsInfo::new(
                        info.value,
                        info.minimum,
                        info.maximum,
                        // The kernel already filtered the position of the real
                        // device; filtering the rewritten one again would
                        // swallow small movements.
                        if is_position(axis.0) { 0 } else { info.fuzz },
                        info.flat,
                        info.resolution,
                    ),
                );
                builder = builder.with_absolute_axis(&setup)?;
            }
        }
    }
    builder.build()
}

fn build_virtual_mouse(src: &Device, src_name: &str) -> io::Result<VirtualDevice> {
    let vname = format!("{VIRTUAL_PREFIX} mouse: {src_name}");
    let mut keys = AttributeSet::<EvKey>::new();
    keys.insert(EvKey::BTN_LEFT);
    keys.insert(EvKey::BTN_RIGHT);
    keys.insert(EvKey::BTN_MIDDLE);

    let mut builder = VirtualDevice::builder()?.name(&vname).with_keys(&keys)?;
    if let Ok(abs_state) = src.get_abs_state()
        && let Some(axes) = src.supported_absolute_axes()
    {
        for axis in [AbsoluteAxisCode::ABS_X, AbsoluteAxisCode::ABS_Y] {
            if axes.contains(axis)
                && let Some(info) = abs_state.get(axis.0 as usize)
            {
                let setup = UinputAbsSetup::new(
                    axis,
                    AbsInfo::new(
                        info.value,
                        info.minimum,
                        info.maximum,
                        0,
                        info.flat,
                        info.resolution,
                    ),
                );
                builder = builder.with_absolute_axis(&setup)?;
            }
        }
    }
    builder.build()
}

/// Position of one pen and the transform applied to it.
struct PenPosition {
    x: Axis,
    y: Axis,
    raw: (i32, i32),
    moved: bool,
    tip_down: bool,
    map: Option<PenMap>,
    /// Engine revision `map` was built from; `None` before the first build.
    map_revision: Option<u64>,
}

impl PenPosition {
    fn new(dev: &Device) -> io::Result<Self> {
        let abs = dev.get_abs_state()?;
        let x = abs[AbsoluteAxisCode::ABS_X.0 as usize];
        let y = abs[AbsoluteAxisCode::ABS_Y.0 as usize];
        Ok(Self {
            x: Axis {
                min: x.minimum,
                max: x.maximum,
                resolution: x.resolution,
            },
            y: Axis {
                min: y.minimum,
                max: y.maximum,
                resolution: y.resolution,
            },
            raw: (x.value, y.value),
            moved: false,
            tip_down: false,
            map: None,
            map_revision: None,
        })
    }

    fn on_axis(&mut self, abs_code: u16, value: i32) {
        if abs_code == AbsoluteAxisCode::ABS_X.0 {
            self.raw.0 = value;
        } else {
            self.raw.1 = value;
        }
        self.moved = true;
    }

    /// Position to report in the frame that just ended, if it changed.
    ///
    /// A new target waits until the tip was up for a whole frame, so a stroke
    /// always starts and ends on the same display.
    fn finish_frame(
        &mut self,
        engine: &TabletEngine,
        rule_idx: usize,
        tip_down: bool,
    ) -> Option<[InputEvent; 2]> {
        let revision = Some(engine.map_revision());
        if !self.tip_down && self.map_revision != revision {
            self.map = engine.pen_map(rule_idx, self.x, self.y);
            self.map_revision = revision;
            self.moved = true;
        }
        self.tip_down = tip_down;
        if !std::mem::take(&mut self.moved) {
            return None;
        }
        let (x, y) = match &self.map {
            Some(map) => map.map(self.raw.0, self.raw.1),
            None => self.raw,
        };
        Some([
            InputEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_X.0, x),
            InputEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_Y.0, y),
        ])
    }
}

/// Mouse button standing in for a pen button in [`PointerMode::Mouse`].
fn mouse_button_for(pen_button: u16) -> Option<u16> {
    if pen_button == EvKey::BTN_TOUCH.code() {
        Some(EvKey::BTN_LEFT.code())
    } else if pen_button == EvKey::BTN_STYLUS.code() {
        Some(EvKey::BTN_RIGHT.code())
    } else if pen_button == EvKey::BTN_STYLUS2.code() {
        Some(EvKey::BTN_MIDDLE.code())
    } else {
        None
    }
}

/// Virtual devices standing in for one pen.
struct VirtualPointer {
    pen: VirtualDevice,
    mouse: VirtualDevice,
    position: PenPosition,
    /// Events of the current input frame, without the position.
    frame: Vec<InputEvent>,
    /// Whether the tip touches, including changes in the current frame.
    tip_down: bool,
}

impl VirtualPointer {
    fn new(dev: &Device, name: &str) -> io::Result<Self> {
        Ok(Self {
            pen: build_virtual_pen(dev, name)?,
            mouse: build_virtual_mouse(dev, name)?,
            position: PenPosition::new(dev)?,
            frame: Vec::new(),
            tip_down: false,
        })
    }

    fn on_event(&mut self, engine: &TabletEngine, rule_idx: usize, ev: InputEvent) {
        let mode = engine.pointer_mode(rule_idx);
        match ev.event_type() {
            EventType::SYNCHRONIZATION => {
                let position = self.position.finish_frame(engine, rule_idx, self.tip_down);
                let mut frame = std::mem::take(&mut self.frame);
                if let Some(position) = position {
                    frame.splice(0..0, position);
                }
                if !frame.is_empty() {
                    let (device, kind) = match mode {
                        PointerMode::Tablet => (&mut self.pen, "pen"),
                        PointerMode::Mouse => (&mut self.mouse, "mouse"),
                    };
                    if let Err(err) = device.emit(&frame) {
                        eprintln!("omniput-tablet: virtual {kind} emit failed: {err}");
                    }
                }
                // Keep the allocation for the next frame.
                frame.clear();
                self.frame = frame;
            }
            EventType::ABSOLUTE if is_position(ev.code()) => {
                self.position.on_axis(ev.code(), ev.value());
            }
            kind => {
                if kind == EventType::KEY && ev.code() == EvKey::BTN_TOUCH.code() {
                    self.tip_down = ev.value() != 0;
                }
                match mode {
                    PointerMode::Tablet => self.frame.push(ev),
                    PointerMode::Mouse if kind == EventType::KEY && ev.value() != 2 => {
                        if let Some(button) = mouse_button_for(ev.code()) {
                            self.frame
                                .push(InputEvent::new(EventType::KEY.0, button, ev.value()));
                        }
                    }
                    PointerMode::Mouse => {}
                }
            }
        }
    }

    fn release_buttons(&mut self) {
        let up = |button: EvKey| InputEvent::new(EventType::KEY.0, button.code(), 0);
        let _ = self.pen.emit(&[up(EvKey::BTN_TOUCH)]);
        let _ = self.mouse.emit(&[
            up(EvKey::BTN_LEFT),
            up(EvKey::BTN_RIGHT),
            up(EvKey::BTN_MIDDLE),
        ]);
    }
}

struct ManagedDevice {
    path: PathBuf,
    rule_idx: usize,
    wheel_max: i32,
    device: Device,
    /// Present for a pen, absent for a pad.
    pointer: Option<VirtualPointer>,
}

impl Drop for ManagedDevice {
    fn drop(&mut self) {
        let _ = self.device.ungrab();
    }
}

fn emit_uinput_chord(vkbd: &mut VirtualDevice, keys: &[KeyCode], pressed: bool) {
    let val = i32::from(pressed);
    let mut batch = Vec::with_capacity(keys.len());
    if pressed {
        for &k in keys {
            batch.push(InputEvent::new(EventType::KEY.0, k.raw(), val));
        }
    } else {
        for &k in keys.iter().rev() {
            batch.push(InputEvent::new(EventType::KEY.0, k.raw(), val));
        }
    }
    let _ = vkbd.emit(&batch);
}

/// Where [`TabletOutputEvent`]s go.
struct Outputs {
    vkbd: VirtualDevice,
    outline: Sender<Vec<String>>,
    notifier: Notifier,
    ipc_override: Option<IpcEndpoint>,
}

impl Outputs {
    fn dispatch(&mut self, events: Vec<TabletOutputEvent>, managed: &mut [ManagedDevice]) {
        for ev in events {
            match ev {
                TabletOutputEvent::KeyChordDown(keys) => {
                    emit_uinput_chord(&mut self.vkbd, &keys, true);
                }
                TabletOutputEvent::KeyChordUp(keys) => {
                    emit_uinput_chord(&mut self.vkbd, &keys, false);
                }
                TabletOutputEvent::KeyChordTap(keys) => {
                    if !ipc::try_inject_key_chord(self.ipc_override.as_ref(), &keys) {
                        emit_uinput_chord(&mut self.vkbd, &keys, true);
                        emit_uinput_chord(&mut self.vkbd, &keys, false);
                    }
                }
                TabletOutputEvent::OverlayPress(id) => ipc::send_overlay_command("press", &id),
                TabletOutputEvent::OverlayRelease(id) => ipc::send_overlay_command("release", &id),
                TabletOutputEvent::OverlayToggle(id) => ipc::send_overlay_command("toggle", &id),
                TabletOutputEvent::PointerModeChanged(rule_idx, mode) => {
                    for dev in managed.iter_mut().filter(|d| d.rule_idx == rule_idx) {
                        if let Some(pointer) = &mut dev.pointer {
                            pointer.release_buttons();
                        }
                    }
                    eprintln!("omniput-tablet: pointer_mode -> {mode:?}");
                }
                TabletOutputEvent::OutlineDisplays(names) => {
                    let _ = self.outline.send(names);
                }
                TabletOutputEvent::Notice(message) => self.notifier.warn(&message),
            }
        }
    }
}

fn scan_devices(engine: &TabletEngine, managed: &mut Vec<ManagedDevice>) {
    let Ok(entries) = fs::read_dir(DEV_INPUT_DIR) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if managed.iter().any(|m| m.path == path) {
            continue;
        }
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !fname.starts_with("event") {
            continue;
        }
        let Ok(mut dev) = Device::open(&path) else {
            continue;
        };
        let name = dev.name().unwrap_or("").to_string();
        if is_excluded_device(&name) {
            continue;
        }
        let Some(rule_idx) = engine.match_device(&name) else {
            continue;
        };
        let is_pen = is_tablet_pen(&dev);
        let is_pad = is_tablet_pad(&dev);
        if !is_pen && !is_pad {
            continue;
        }
        let wheel_max = dev
            .get_abs_state()
            .ok()
            .and_then(|s| s.get(AbsoluteAxisCode::ABS_WHEEL.0 as usize).copied())
            .map_or(0, |i| i.maximum);

        let pointer = if is_pen {
            match VirtualPointer::new(&dev, &name) {
                Ok(pointer) => Some(pointer),
                Err(err) => {
                    eprintln!("omniput-tablet: failed to create virtual pen for '{name}': {err}");
                    continue;
                }
            }
        } else {
            None
        };

        if dev.set_nonblocking(true).is_err() || dev.grab().is_err() {
            continue;
        }
        eprintln!(
            "omniput-tablet: grabbed {} '{}' ({})",
            if is_pen { "pen" } else { "pad" },
            name,
            path.display()
        );
        managed.push(ManagedDevice {
            path,
            rule_idx,
            wheel_max,
            device: dev,
            pointer,
        });
    }
}

pub fn run(
    wake_rx_fd: OwnedFd,
    input_rx: Receiver<TabletInput>,
    notifier: Notifier,
    ipc_override: Option<IpcEndpoint>,
) {
    let vkbd = match build_virtual_keyboard() {
        Ok(k) => k,
        Err(err) => {
            eprintln!("omniput-tablet: failed to create uinput virtual keyboard: {err}");
            return;
        }
    };
    let mut outputs = Outputs {
        vkbd,
        outline: outline::spawn(),
        notifier,
        ipc_override,
    };

    let inotify_fd = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).ok();
    if let Some(fd) = &inotify_fd {
        let _ = inotify::add_watch(
            fd,
            Path::new(DEV_INPUT_DIR),
            WatchFlags::CREATE | WatchFlags::DELETE | WatchFlags::ATTRIB,
        );
    }

    let mut engine = TabletEngine::default();
    let mut managed: Vec<ManagedDevice> = Vec::new();
    scan_devices(&engine, &mut managed);

    loop {
        let mut poll_fds = Vec::with_capacity(2 + managed.len());
        poll_fds.push(PollFd::new(&wake_rx_fd, PollFlags::IN));
        if let Some(fd) = &inotify_fd {
            poll_fds.push(PollFd::new(fd, PollFlags::IN));
        }
        for dev in &managed {
            poll_fds.push(PollFd::new(&dev.device, PollFlags::IN));
        }

        let timeout = Timespec {
            tv_sec: 5,
            tv_nsec: 0,
        };
        if let Err(err) = poll(&mut poll_fds, Some(&timeout))
            && err != Errno::INTR
        {
            break;
        }

        let mut buf = [0u8; 256];
        while read(&wake_rx_fd, &mut buf).is_ok() {}

        let mut rescan = false;
        while let Ok(input) = input_rx.try_recv() {
            let events = match input {
                TabletInput::Config(config) => {
                    rescan = true;
                    engine.update_config(config)
                }
                TabletInput::Displays { pc_name, displays } => {
                    engine.update_displays(pc_name, displays)
                }
                TabletInput::FocusedDisplay(name) => {
                    engine.update_focused_display(name);
                    Vec::new()
                }
                TabletInput::Command(command) => engine.run_command(None, &command),
            };
            outputs.dispatch(events, &mut managed);
            if rescan {
                managed.clear();
            }
        }
        if let Some(fd) = &inotify_fd {
            let mut inotify_buf = [0u8; 1024];
            while read(fd, &mut inotify_buf).is_ok() {
                rescan = true;
            }
        }
        if rescan {
            scan_devices(&engine, &mut managed);
            continue;
        }

        let mut pending_outputs = Vec::new();
        let mut disconnected = Vec::new();
        for (idx, dev) in managed.iter_mut().enumerate() {
            let is_stylus = dev.pointer.is_some();
            match dev.device.fetch_events() {
                Ok(events) => {
                    for ev in events {
                        let code = ev.code();
                        match ev.event_type() {
                            EventType::KEY
                                if ev.value() != 2
                                    && engine.handles_button(dev.rule_idx, is_stylus, code) =>
                            {
                                pending_outputs.extend(engine.on_button(
                                    dev.rule_idx,
                                    is_stylus,
                                    code,
                                    ev.value() == 1,
                                ));
                            }
                            EventType::ABSOLUTE
                                if !is_stylus && code == AbsoluteAxisCode::ABS_WHEEL.0 =>
                            {
                                let raw = ev.value();
                                pending_outputs.extend(engine.on_wheel(
                                    dev.rule_idx,
                                    raw,
                                    raw != 0,
                                    dev.wheel_max,
                                ));
                            }
                            _ => {
                                if let Some(pointer) = &mut dev.pointer {
                                    pointer.on_event(&engine, dev.rule_idx, ev);
                                }
                            }
                        }
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => {
                    eprintln!(
                        "omniput-tablet: device disconnected: {}",
                        dev.path.display()
                    );
                    disconnected.push(idx);
                }
            }
        }
        if !pending_outputs.is_empty() {
            outputs.dispatch(pending_outputs, &mut managed);
        }
        if !disconnected.is_empty() {
            for idx in disconnected.into_iter().rev() {
                managed.swap_remove(idx);
            }
            let released = engine.release_all();
            outputs.dispatch(released, &mut managed);
            scan_devices(&engine, &mut managed);
        }
    }
}
