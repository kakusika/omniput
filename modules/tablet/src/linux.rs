//! Linux `evdev` + `uinput` backend for `omniput-tablet`.
//!
//! - Pad devices (`BTN_0`.. / `ABS_WHEEL`) are grabbed exclusively and mapped to
//!   key chords (`uinput` virtual keyboard or `InjectKeyChord` IPC) and
//!   `omniput-overlay` control commands.
//! - Pen devices (`BTN_TOOL_PEN` + `ABS_X`/`ABS_Y`) are passed through to a
//!   cloned `uinput` virtual tablet (preserving axis ranges/resolutions,
//!   pressure, tilt, and nib touch) while replacing only configured stylus
//!   buttons (`BTN_STYLUS*`).

use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::Receiver;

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

use crate::config::{PointerMode, ResolvedTabletConfig};
use crate::engine::{TabletEngine, TabletOutputEvent};
use crate::ipc::{self, TabletControlCommand};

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
                        info.fuzz,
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
                        info.fuzz,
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

struct ManagedDevice {
    path: PathBuf,
    rule_idx: usize,
    is_stylus: bool,
    wheel_max: i32,
    device: Device,
    virtual_pen: Option<VirtualDevice>,
    virtual_mouse: Option<VirtualDevice>,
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

fn release_virtual_pointer_buttons(managed: &mut [ManagedDevice], rule_idx: usize) {
    for dev in managed
        .iter_mut()
        .filter(|d| d.is_stylus && d.rule_idx == rule_idx)
    {
        if let Some(vp) = dev.virtual_pen.as_mut() {
            let _ = vp.emit(&[InputEvent::new(
                EventType::KEY.0,
                EvKey::BTN_TOUCH.code(),
                0,
            )]);
        }
        if let Some(vm) = dev.virtual_mouse.as_mut() {
            let _ = vm.emit(&[
                InputEvent::new(EventType::KEY.0, EvKey::BTN_LEFT.code(), 0),
                InputEvent::new(EventType::KEY.0, EvKey::BTN_RIGHT.code(), 0),
                InputEvent::new(EventType::KEY.0, EvKey::BTN_MIDDLE.code(), 0),
            ]);
        }
    }
}

fn dispatch_outputs(
    outputs: Vec<TabletOutputEvent>,
    vkbd: &mut VirtualDevice,
    managed: &mut [ManagedDevice],
    ipc_override: Option<&IpcEndpoint>,
) {
    for ev in outputs {
        match ev {
            TabletOutputEvent::KeyChordDown(keys) => emit_uinput_chord(vkbd, &keys, true),
            TabletOutputEvent::KeyChordUp(keys) => emit_uinput_chord(vkbd, &keys, false),
            TabletOutputEvent::KeyChordTap(keys) => {
                if !ipc::try_inject_key_chord(ipc_override, &keys) {
                    emit_uinput_chord(vkbd, &keys, true);
                    emit_uinput_chord(vkbd, &keys, false);
                }
            }
            TabletOutputEvent::OverlayPress(id) => ipc::send_overlay_command("press", &id),
            TabletOutputEvent::OverlayRelease(id) => ipc::send_overlay_command("release", &id),
            TabletOutputEvent::OverlayToggle(id) => ipc::send_overlay_command("toggle", &id),
            TabletOutputEvent::PointerModeChanged(rule_idx, mode) => {
                release_virtual_pointer_buttons(managed, rule_idx);
                eprintln!("omniput-tablet: pointer_mode -> {mode:?}");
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

        let (virtual_pen, virtual_mouse) = if is_pen {
            let vp = match build_virtual_pen(&dev, &name) {
                Ok(vp) => vp,
                Err(err) => {
                    eprintln!("omniput-tablet: failed to create virtual pen for '{name}': {err}");
                    continue;
                }
            };
            let vm = match build_virtual_mouse(&dev, &name) {
                Ok(vm) => vm,
                Err(err) => {
                    eprintln!("omniput-tablet: failed to create virtual mouse for '{name}': {err}");
                    continue;
                }
            };
            (Some(vp), Some(vm))
        } else {
            (None, None)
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
            is_stylus: is_pen,
            wheel_max,
            device: dev,
            virtual_pen,
            virtual_mouse,
        });
    }
}

pub fn run(
    wake_rx_fd: OwnedFd,
    cfg_rx: Receiver<ResolvedTabletConfig>,
    ctrl_rx: Receiver<TabletControlCommand>,
    ipc_override: Option<IpcEndpoint>,
) {
    let mut vkbd = match build_virtual_keyboard() {
        Ok(k) => k,
        Err(err) => {
            eprintln!("omniput-tablet: failed to create uinput virtual keyboard: {err}");
            return;
        }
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
        while let Ok(new_cfg) = cfg_rx.try_recv() {
            let released = engine.update_config(new_cfg);
            dispatch_outputs(released, &mut vkbd, &mut managed, ipc_override.as_ref());
            managed.clear();
            rescan = true;
        }
        while let Ok(cmd) = ctrl_rx.try_recv() {
            match cmd {
                TabletControlCommand::TogglePointerMode => {
                    let out = engine.toggle_all_pointer_modes();
                    dispatch_outputs(out, &mut vkbd, &mut managed, ipc_override.as_ref());
                }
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
            let pointer_mode = engine.pointer_mode(dev.rule_idx);
            let mut forward_pen_batch = Vec::new();
            let mut forward_mouse_batch = Vec::new();
            match dev.device.fetch_events() {
                Ok(events) => {
                    for ev in events {
                        let mut intercepted = false;
                        match ev.event_type() {
                            EventType::KEY if ev.value() != 2 => {
                                let code = ev.code();
                                if engine.handles_button(dev.rule_idx, dev.is_stylus, code) {
                                    intercepted = true;
                                    pending_outputs.extend(engine.on_button(
                                        dev.rule_idx,
                                        dev.is_stylus,
                                        code,
                                        ev.value() == 1,
                                    ));
                                }
                            }
                            EventType::ABSOLUTE
                                if !dev.is_stylus && ev.code() == AbsoluteAxisCode::ABS_WHEEL.0 =>
                            {
                                let raw = ev.value();
                                pending_outputs.extend(engine.on_wheel(
                                    dev.rule_idx,
                                    raw,
                                    raw != 0,
                                    dev.wheel_max,
                                ));
                                intercepted = true;
                            }
                            _ => {}
                        }
                        if !intercepted && dev.is_stylus {
                            match pointer_mode {
                                PointerMode::Tablet => forward_pen_batch.push(ev),
                                PointerMode::Mouse => match ev.event_type() {
                                    EventType::ABSOLUTE
                                        if ev.code() == AbsoluteAxisCode::ABS_X.0
                                            || ev.code() == AbsoluteAxisCode::ABS_Y.0 =>
                                    {
                                        forward_mouse_batch.push(ev);
                                    }
                                    EventType::KEY if ev.value() != 2 => {
                                        let mapped = if ev.code() == EvKey::BTN_TOUCH.code() {
                                            Some(EvKey::BTN_LEFT.code())
                                        } else if ev.code() == EvKey::BTN_STYLUS.code() {
                                            Some(EvKey::BTN_RIGHT.code())
                                        } else if ev.code() == EvKey::BTN_STYLUS2.code() {
                                            Some(EvKey::BTN_MIDDLE.code())
                                        } else {
                                            None
                                        };
                                        if let Some(btn) = mapped {
                                            forward_mouse_batch.push(InputEvent::new(
                                                EventType::KEY.0,
                                                btn,
                                                ev.value(),
                                            ));
                                        }
                                    }
                                    _ => {}
                                },
                            }
                        }
                    }
                    if let Some(vp) = dev.virtual_pen.as_mut()
                        && !forward_pen_batch.is_empty()
                        && let Err(err) = vp.emit(&forward_pen_batch)
                    {
                        eprintln!("omniput-tablet: virtual pen emit failed: {err}");
                    }
                    if let Some(vm) = dev.virtual_mouse.as_mut()
                        && !forward_mouse_batch.is_empty()
                        && let Err(err) = vm.emit(&forward_mouse_batch)
                    {
                        eprintln!("omniput-tablet: virtual mouse emit failed: {err}");
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => {
                    eprintln!("omniput-tablet: device disconnected: {}", dev.path.display());
                    disconnected.push(idx);
                }
            }
        }
        if !pending_outputs.is_empty() {
            dispatch_outputs(pending_outputs, &mut vkbd, &mut managed, ipc_override.as_ref());
        }
        if !disconnected.is_empty() {
            for idx in disconnected.into_iter().rev() {
                managed.swap_remove(idx);
            }
            let released = engine.release_all();
            dispatch_outputs(released, &mut vkbd, &mut managed, ipc_override.as_ref());
            scan_devices(&engine, &mut managed);
        }
    }
}
