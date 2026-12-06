//! Synchronous Wayland input injection backend (`EmitBackend`) built on
//! `zwlr_virtual_pointer_v1` and `zwp_virtual_keyboard_v1`.

use std::os::unix::io::AsFd;
use std::sync::Arc;
use std::time::Instant;

use omniput_backend::{Edge, EmitAlertSink, EmitBackend, PointerMeasureTap};
use omniput_proto::{ButtonCode, Event, KeyState};
use wayland_client::protocol::{wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
};

use crate::error::WaylandError;
use crate::hyprland::{
    EmitMotionTap, HyprlandDivergenceThread, HyprlandIpcClient, HyprlandMeasureThread,
};
use crate::keymap::{XkbTracker, create_keymap_memfd, read_keymap_fd};
use crate::math::{
    EvdevBitset, OutputGeometry, ScrollEmitAccumulator, virtual_pointer_center_coords,
    virtual_pointer_edge_coords,
};
use crate::wayland_util::{OutputEntry, dispatch_nonblocking};

struct EmitState {
    seat: Option<wl_seat::WlSeat>,
    virtual_pointer_manager: Option<zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1>,
    virtual_keyboard_manager: Option<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1>,
    xdg_output_manager: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    seat_keyboard: Option<wl_keyboard::WlKeyboard>,
    virtual_keyboard: Option<zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1>,
    outputs: Vec<OutputEntry>,
    needs_output_sync: bool,
    motion_tap: Arc<EmitMotionTap>,

    xkb: XkbTracker,
    keymap_mirrored_from_seat: bool,
    held_buttons: EvdevBitset,
    scroll_acc: ScrollEmitAccumulator,
    pending_error: Option<WaylandError>,
}

impl EmitState {
    fn upload_keymap_to_virtual_keyboard(
        vk: &zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
        keymap_str: &str,
    ) -> Result<(), WaylandError> {
        let (mfd, total_len) = create_keymap_memfd(keymap_str)?;
        vk.keymap(
            wl_keyboard::KeymapFormat::XkbV1 as u32,
            mfd.as_file().as_fd(),
            total_len,
        );
        Ok(())
    }

    /// Completes any pending `wl_output` / `zxdg_output_v1` initial enumeration
    /// via `wl_display::sync` roundtrip(s). By Wayland protocol, the compositor
    /// sends all output geometry and `done` events before replying to the
    /// subsequent `wl_display::sync` callback. Any output still not ready after
    /// the roundtrip is ignored by [`Self::ready_geometries`].
    fn wait_for_outputs_ready(
        queue: &mut EventQueue<Self>,
        state: &mut Self,
    ) -> Result<(), WaylandError> {
        while state.needs_output_sync && state.outputs.iter().any(|o| !o.is_ready()) {
            state.needs_output_sync = false;
            queue.roundtrip(state)?;
            if let Some(err) = state.pending_error.take() {
                return Err(err);
            }
        }
        Ok(())
    }

    fn ready_geometries(&self) -> Vec<OutputGeometry> {
        self.outputs
            .iter()
            .filter(|o| o.is_ready())
            .map(|o| o.geometry)
            .collect()
    }
}

/// Synchronous Wayland input injection backend implementing [`EmitBackend`].
///
/// Owns one long-lived `zwlr_virtual_pointer_v1` and one long-lived
/// `zwp_virtual_keyboard_v1` for the lifetime of the backend, mirroring the
/// seat's `wl_keyboard::keymap` (and following runtime keymap changes) while
/// tracking modifier state via `xkbcommon`.
pub struct WaylandEmitBackend {
    conn: Connection,
    queue: EventQueue<EmitState>,
    state: EmitState,
    virtual_pointer: zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
    virtual_keyboard: zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
    start: Instant,
    measure_tap: Option<Arc<PointerMeasureTap>>,
    hypr_measure: Option<HyprlandMeasureThread>,
    motion_tap: Arc<EmitMotionTap>,
    alert_sink: Option<EmitAlertSink>,
    hypr_divergence: Option<HyprlandDivergenceThread>,
}

impl WaylandEmitBackend {
    /// Connects to the default Wayland display, binds virtual input managers,
    /// creates persistent virtual pointer and keyboard devices, and uploads
    /// the seat's current keymap (or a fallback `"us"` keymap if none was sent).
    pub fn connect() -> Result<Self, WaylandError> {
        let conn = Connection::connect_to_env()?;
        let mut queue: EventQueue<EmitState> = conn.new_event_queue();
        let qh = queue.handle();

        let motion_tap = Arc::new(EmitMotionTap::new());
        let fallback_xkb = XkbTracker::new_default()?;
        let mut state = EmitState {
            seat: None,
            virtual_pointer_manager: None,
            virtual_keyboard_manager: None,
            xdg_output_manager: None,
            seat_keyboard: None,
            virtual_keyboard: None,
            outputs: Vec::new(),
            needs_output_sync: false,
            motion_tap: Arc::clone(&motion_tap),
            xkb: fallback_xkb,
            keymap_mirrored_from_seat: false,
            held_buttons: EvdevBitset::new(),
            scroll_acc: ScrollEmitAccumulator::new(),
            pending_error: None,
        };

        let _registry = conn.display().get_registry(&qh, ());
        queue.roundtrip(&mut state)?;

        let seat = state
            .seat
            .clone()
            .ok_or(WaylandError::MissingGlobal("wl_seat"))?;
        let vp_mgr = state
            .virtual_pointer_manager
            .clone()
            .ok_or(WaylandError::MissingGlobal(
                "zwlr_virtual_pointer_manager_v1",
            ))?;
        let vk_mgr = state
            .virtual_keyboard_manager
            .clone()
            .ok_or(WaylandError::MissingGlobal(
                "zwp_virtual_keyboard_manager_v1",
            ))?;

        let virtual_pointer = vp_mgr.create_virtual_pointer(Some(&seat), &qh, ());
        let virtual_keyboard = vk_mgr.create_virtual_keyboard(&seat, &qh, ());
        state.virtual_keyboard = Some(virtual_keyboard.clone());

        // Second roundtrip lets seat capabilities -> wl_keyboard -> keymap arrive.
        queue.roundtrip(&mut state)?;
        if let Some(err) = state.pending_error.take() {
            return Err(err);
        }

        // If the seat had no physical keyboard keymap yet, upload the fallback
        // keymap so zwp_virtual_keyboard_v1 never errors with `no_keymap`.
        if !state.keymap_mirrored_from_seat {
            EmitState::upload_keymap_to_virtual_keyboard(
                &virtual_keyboard,
                state.xkb.keymap_str(),
            )?;
            let mods = state.xkb.modifiers();
            virtual_keyboard.modifiers(mods.depressed, mods.latched, mods.locked, mods.group);
            queue.flush()?;
        }

        Ok(Self {
            conn,
            queue,
            state,
            virtual_pointer,
            virtual_keyboard,
            start: Instant::now(),
            measure_tap: None,
            hypr_measure: None,
            motion_tap,
            alert_sink: None,
            hypr_divergence: None,
        })
    }

    /// Returns whether the seat's `wl_keyboard::keymap` has been mirrored.
    #[must_use]
    pub fn has_mirrored_seat_keymap(&self) -> bool {
        self.state.keymap_mirrored_from_seat
    }

    fn timestamp_ms(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }

    fn sync_pending_events(&mut self) -> Result<(), WaylandError> {
        dispatch_nonblocking(&mut self.queue, &mut self.state)?;
        if let Some(err) = self.state.pending_error.take() {
            return Err(err);
        }
        Ok(())
    }
}

impl Drop for WaylandEmitBackend {
    fn drop(&mut self) {
        if let Some(mut d) = self.hypr_divergence.take() {
            d.stop_and_join();
        }
        if let Some(mut m) = self.hypr_measure.take() {
            m.stop_and_join();
        }
        let _ = self.release_all();
        if let Some(kbd) = self.state.seat_keyboard.take() {
            kbd.release();
        }
        for output in &self.state.outputs {
            output.destroy_proxies();
        }
        self.virtual_pointer.destroy();
        self.virtual_keyboard.destroy();
        let _ = self.queue.flush();
    }
}

impl EmitBackend for WaylandEmitBackend {
    type Error = WaylandError;

    fn place_cursor(&mut self, edge: Edge, position: f64) -> Result<(), Self::Error> {
        self.motion_tap.record_place_reset();
        self.sync_pending_events()?;
        EmitState::wait_for_outputs_ready(&mut self.queue, &mut self.state)?;
        let geometries = self.state.ready_geometries();
        let (x, y, x_extent, y_extent) = virtual_pointer_edge_coords(&geometries, edge, position);
        let time = self.timestamp_ms();
        self.virtual_pointer
            .motion_absolute(time, x, y, x_extent, y_extent);
        self.virtual_pointer.frame();
        self.queue.flush()?;
        Ok(())
    }

    fn center_cursor(&mut self) -> Result<(), Self::Error> {
        self.motion_tap.record_place_reset();
        self.sync_pending_events()?;
        EmitState::wait_for_outputs_ready(&mut self.queue, &mut self.state)?;
        let geometries = self.state.ready_geometries();
        let (x, y, x_extent, y_extent) = virtual_pointer_center_coords(&geometries);
        let time = self.timestamp_ms();
        self.virtual_pointer
            .motion_absolute(time, x, y, x_extent, y_extent);
        self.virtual_pointer.frame();
        self.queue.flush()?;
        Ok(())
    }

    fn emit(&mut self, event: Event) -> Result<(), Self::Error> {
        self.sync_pending_events()?;
        let time = self.timestamp_ms();

        match event {
            Event::Key { code, state } => {
                if let Some(mods) = self.state.xkb.transition_key(code, state) {
                    let wl_state = match state {
                        KeyState::Press => wl_keyboard::KeyState::Pressed as u32,
                        KeyState::Release => wl_keyboard::KeyState::Released as u32,
                    };
                    self.virtual_keyboard
                        .key(time, u32::from(code.raw()), wl_state);
                    self.virtual_keyboard.modifiers(
                        mods.depressed,
                        mods.latched,
                        mods.locked,
                        mods.group,
                    );
                }
            }
            Event::Button { code, state } => {
                let raw = code.raw();
                let changed = match state {
                    KeyState::Press => self.state.held_buttons.insert(raw),
                    KeyState::Release => self.state.held_buttons.remove(raw),
                };
                if changed {
                    let wl_state = match state {
                        KeyState::Press => wl_pointer::ButtonState::Pressed,
                        KeyState::Release => wl_pointer::ButtonState::Released,
                    };
                    self.virtual_pointer.button(time, u32::from(raw), wl_state);
                    self.virtual_pointer.frame();
                }
            }
            Event::PointerMotion { dx, dy } => {
                if dx != 0 || dy != 0 {
                    self.motion_tap.record_motion(dx, dy);
                    self.virtual_pointer
                        .motion(time, f64::from(dx), f64::from(dy));
                    self.virtual_pointer.frame();
                }
            }
            Event::Scroll {
                vertical,
                horizontal,
            } => {
                let (v_step, h_step) = self.state.scroll_acc.push(vertical, horizontal);
                if v_step.is_some() || h_step.is_some() {
                    self.virtual_pointer
                        .axis_source(wl_pointer::AxisSource::Wheel);
                    if let Some(step) = v_step {
                        emit_axis_step(
                            &self.virtual_pointer,
                            time,
                            wl_pointer::Axis::VerticalScroll,
                            step,
                        );
                    }
                    if let Some(step) = h_step {
                        emit_axis_step(
                            &self.virtual_pointer,
                            time,
                            wl_pointer::Axis::HorizontalScroll,
                            step,
                        );
                    }
                    self.virtual_pointer.frame();
                }
            }
        }

        self.queue.flush()?;
        Ok(())
    }

    fn release_all(&mut self) -> Result<(), Self::Error> {
        let _ = self.sync_pending_events();
        let time = self.timestamp_ms();

        if let Some(mods) = self.state.xkb.release_all_keys(|code| {
            self.virtual_keyboard.key(
                time,
                u32::from(code.raw()),
                wl_keyboard::KeyState::Released as u32,
            );
        }) {
            self.virtual_keyboard
                .modifiers(mods.depressed, mods.latched, mods.locked, mods.group);
        }

        if !self.state.held_buttons.is_empty() {
            let vp = &self.virtual_pointer;
            self.state.held_buttons.for_each(|raw| {
                let _ = ButtonCode::from_raw(raw);
                vp.button(time, u32::from(raw), wl_pointer::ButtonState::Released);
            });
            self.state.held_buttons.clear();
            self.virtual_pointer.frame();
        }

        self.state.scroll_acc.reset();
        self.queue.flush()?;
        Ok(())
    }

    fn set_pointer_measure_tap(&mut self, tap: Option<Arc<PointerMeasureTap>>) {
        self.measure_tap = tap;
    }

    fn set_pointer_measuring(&mut self, active: bool) {
        if let Some(mut prev) = self.hypr_measure.take() {
            prev.stop_and_join();
        }
        if active
            && let (Some(tap), Some(client)) = (&self.measure_tap, HyprlandIpcClient::from_env())
            && let Ok(thread) = HyprlandMeasureThread::spawn(client, Arc::clone(tap))
        {
            self.hypr_measure = Some(thread);
        }
    }

    fn set_alert_sink(&mut self, sink: Option<EmitAlertSink>) {
        self.alert_sink = sink;
    }

    fn set_controlled_mode(&mut self, controlled: bool) {
        if let Some(mut prev) = self.hypr_divergence.take() {
            prev.stop_and_join();
        }
        if controlled
            && let (Some(sink), Some(client)) = (&self.alert_sink, HyprlandIpcClient::from_env())
            && let Ok(thread) = HyprlandDivergenceThread::spawn(
                client,
                self.conn.clone(),
                Arc::clone(&self.motion_tap),
                Arc::clone(sink),
            )
        {
            self.hypr_divergence = Some(thread);
        }
    }
}

fn emit_axis_step(
    vp: &zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
    time: u32,
    axis: wl_pointer::Axis,
    step: crate::math::WaylandScrollStep,
) {
    if let Some(discrete) = step.discrete {
        vp.axis_discrete(time, axis, step.value, discrete);
    } else {
        vp.axis(time, axis, step.value);
    }
}

// ============================================================================
// Wayland protocol Dispatch implementations for EmitState
// ============================================================================

impl Dispatch<wl_registry::WlRegistry, ()> for EmitState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, version.clamp(5, 9), qh, ()));
                }
                "zwlr_virtual_pointer_manager_v1" if state.virtual_pointer_manager.is_none() => {
                    state.virtual_pointer_manager =
                        Some(registry.bind(name, version.min(2), qh, ()));
                }
                "zwp_virtual_keyboard_manager_v1" if state.virtual_keyboard_manager.is_none() => {
                    state.virtual_keyboard_manager =
                        Some(registry.bind(name, version.min(1), qh, ()));
                }
                "zxdg_output_manager_v1" if state.xdg_output_manager.is_none() => {
                    let mgr: zxdg_output_manager_v1::ZxdgOutputManagerV1 =
                        registry.bind(name, version.min(3), qh, ());
                    for output in &mut state.outputs {
                        if output.xdg_output.is_none() {
                            output.attach_xdg_output(mgr.get_xdg_output(
                                &output.wl_output,
                                qh,
                                output.id,
                            ));
                            state.needs_output_sync = true;
                        }
                    }
                    state.xdg_output_manager = Some(mgr);
                }
                "wl_output" => {
                    let wl_out: wl_output::WlOutput = registry.bind(name, version.min(4), qh, name);
                    let xdg_out = state
                        .xdg_output_manager
                        .as_ref()
                        .map(|mgr| mgr.get_xdg_output(&wl_out, qh, name));
                    state.outputs.push(OutputEntry::new(name, wl_out, xdg_out));
                    state.needs_output_sync = true;
                    state.motion_tap.record_place_reset();
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(pos) = state.outputs.iter().position(|o| o.id == name) {
                    let removed = state.outputs.swap_remove(pos);
                    removed.destroy_proxies();
                    state.motion_tap.record_place_reset();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for EmitState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Keyboard) {
                if state.seat_keyboard.is_none() {
                    state.seat_keyboard = Some(seat.get_keyboard(qh, ()));
                }
            } else if let Some(kbd) = state.seat_keyboard.take() {
                kbd.release();
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for EmitState {
    fn event(
        state: &mut Self,
        _proxy: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Keymap { format, fd, size } = event {
            if !matches!(format, WEnum::Value(wl_keyboard::KeymapFormat::XkbV1)) {
                return;
            }
            let keymap_str = match read_keymap_fd(fd, size) {
                Ok(s) => s,
                Err(err) => {
                    state.pending_error = Some(err);
                    return;
                }
            };
            let changed = match state.xkb.update_keymap(keymap_str) {
                Ok(c) => c,
                Err(err) => {
                    state.pending_error = Some(err);
                    return;
                }
            };
            let first_mirror = !state.keymap_mirrored_from_seat;
            state.keymap_mirrored_from_seat = true;

            if (changed || first_mirror)
                && let Some(vk) = &state.virtual_keyboard
            {
                if let Err(err) =
                    Self::upload_keymap_to_virtual_keyboard(vk, state.xkb.keymap_str())
                {
                    state.pending_error = Some(err);
                    return;
                }
                let mods = state.xkb.modifiers();
                vk.modifiers(mods.depressed, mods.latched, mods.locked, mods.group);
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for EmitState {
    fn event(
        state: &mut Self,
        _proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        output_id: &u32,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let Some(entry) = state.outputs.iter_mut().find(|o| o.id == *output_id)
            && entry.apply_wl_event(event)
        {
            state.motion_tap.record_place_reset();
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for EmitState {
    fn event(
        state: &mut Self,
        _proxy: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        output_id: &u32,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let Some(entry) = state.outputs.iter_mut().find(|o| o.id == *output_id)
            && entry.apply_xdg_event(event)
        {
            state.motion_tap.record_place_reset();
        }
    }
}

delegate_noop!(EmitState: ignore zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1);
delegate_noop!(EmitState: ignore zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1);
delegate_noop!(EmitState: ignore zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1);
delegate_noop!(EmitState: ignore zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1);
delegate_noop!(EmitState: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use wayland_client::Proxy;

    fn read_until_wl_display_sync(stream: &mut UnixStream) -> u32 {
        let mut hdr = [0u8; 8];
        let mut payload = Vec::new();
        loop {
            stream.read_exact(&mut hdr).unwrap();
            let obj_id = u32::from_ne_bytes(hdr[0..4].try_into().unwrap());
            let word = u32::from_ne_bytes(hdr[4..8].try_into().unwrap());
            let size = (word >> 16) as usize;
            let opcode = word & 0xffff;
            let body_len = size.saturating_sub(8);
            payload.resize(body_len, 0);
            if body_len > 0 {
                stream.read_exact(&mut payload).unwrap();
            }
            if obj_id == 1 && opcode == 0 && body_len == 4 {
                return u32::from_ne_bytes(payload[0..4].try_into().unwrap());
            }
        }
    }

    fn push_wl_callback_done(wire: &mut Vec<u8>, callback_id: u32) {
        wire.extend_from_slice(&callback_id.to_ne_bytes());
        wire.extend_from_slice(&(12u32 << 16).to_ne_bytes());
        wire.extend_from_slice(&0u32.to_ne_bytes());
    }

    #[test]
    fn place_cursor_waits_for_hotplugged_output_done_via_sync_and_ignores_unready() {
        let (sock_client, mut sock_server) = UnixStream::pair().unwrap();
        let conn = Connection::from_socket(sock_client).unwrap();
        let mut queue: EventQueue<EmitState> = conn.new_event_queue();
        let qh = queue.handle();

        let motion_tap = Arc::new(EmitMotionTap::new());
        let mut state = EmitState {
            seat: None,
            virtual_pointer_manager: None,
            virtual_keyboard_manager: None,
            xdg_output_manager: None,
            seat_keyboard: None,
            virtual_keyboard: None,
            outputs: Vec::new(),
            needs_output_sync: false,
            motion_tap: Arc::clone(&motion_tap),
            xkb: XkbTracker::new_default().unwrap(),
            keymap_mirrored_from_seat: false,
            held_buttons: EvdevBitset::new(),
            scroll_acc: ScrollEmitAccumulator::new(),
            pending_error: None,
        };

        let reg = conn.display().get_registry(&qh, ());
        let wl_out_ready: wl_output::WlOutput = reg.bind(1, 4, &qh, 1u32);
        let wl_out_ready_id = wl_out_ready.id().protocol_id();
        state.outputs.push(OutputEntry::new(1, wl_out_ready, None));

        // Second output never receives `mode`/`done` before `wl_display.sync`:
        // protocol fact must be handled by ignoring it rather than falling back to 0x0.
        let wl_out_unready: wl_output::WlOutput = reg.bind(2, 4, &qh, 2u32);
        state
            .outputs
            .push(OutputEntry::new(2, wl_out_unready, None));
        state.needs_output_sync = true;
        assert!(!state.outputs[0].is_ready());
        assert!(!state.outputs[1].is_ready());
        let seq_before = motion_tap.reset_seq();

        // Server answers `wl_display::sync` after delivering `wl_output::mode` + `done`
        // for output 1, and leaves output 2 unready.
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let srv_handle = std::thread::spawn(move || {
            let cb_id = read_until_wl_display_sync(&mut sock_server);
            let mut wire = Vec::with_capacity(44);
            // wl_output::mode (opcode 1, 24 bytes: flags=Current(1), 1280x720)
            wire.extend_from_slice(&wl_out_ready_id.to_ne_bytes());
            wire.extend_from_slice(&((24u32 << 16) | 1u32).to_ne_bytes());
            wire.extend_from_slice(&1u32.to_ne_bytes());
            wire.extend_from_slice(&1280i32.to_ne_bytes());
            wire.extend_from_slice(&720i32.to_ne_bytes());
            wire.extend_from_slice(&60000i32.to_ne_bytes());
            // wl_output::done (opcode 2, 8 bytes)
            wire.extend_from_slice(&wl_out_ready_id.to_ne_bytes());
            wire.extend_from_slice(&((8u32 << 16) | 2u32).to_ne_bytes());
            // wl_callback::done
            push_wl_callback_done(&mut wire, cb_id);
            sock_server.write_all(&wire).unwrap();

            // Wait for second sync check to verify existing-output scale/rearrange reset.
            let cb2_id = read_until_wl_display_sync(&mut sock_server);
            let mut wire2 = Vec::with_capacity(32);
            // wl_output::scale (opcode 3, 12 bytes: factor=2)
            wire2.extend_from_slice(&wl_out_ready_id.to_ne_bytes());
            wire2.extend_from_slice(&((12u32 << 16) | 3u32).to_ne_bytes());
            wire2.extend_from_slice(&2i32.to_ne_bytes());
            // wl_output::done (opcode 2, 8 bytes)
            wire2.extend_from_slice(&wl_out_ready_id.to_ne_bytes());
            wire2.extend_from_slice(&((8u32 << 16) | 2u32).to_ne_bytes());
            push_wl_callback_done(&mut wire2, cb2_id);
            sock_server.write_all(&wire2).unwrap();

            let _ = done_rx.recv();
        });

        EmitState::wait_for_outputs_ready(&mut queue, &mut state).unwrap();

        assert!(state.outputs[0].is_ready());
        assert!(!state.outputs[1].is_ready());
        assert!(
            motion_tap.reset_seq() > seq_before,
            "wl_output geometry readiness must bump EmitMotionTap reset_seq"
        );
        let geoms = state.ready_geometries();
        assert_eq!(geoms.len(), 1, "unready output 2 must be ignored");
        assert_eq!((geoms[0].width, geoms[0].height), (1280, 720));
        let (_, _, xe, ye) = virtual_pointer_edge_coords(&geoms, Edge::Left, 0.5);
        assert_eq!((xe, ye), (1280 * 256, 720 * 256));

        // Existing output scale/geometry change + done must also bump reset_seq.
        let seq_after_ready = motion_tap.reset_seq();
        queue.roundtrip(&mut state).unwrap();
        assert!(
            motion_tap.reset_seq() > seq_after_ready,
            "scale/geometry change on existing output must trigger record_place_reset()"
        );
        let geoms2 = state.ready_geometries();
        assert_eq!((geoms2[0].width, geoms2[0].height), (640, 360));

        let _ = done_tx.send(());
        srv_handle.join().unwrap();
    }
}
