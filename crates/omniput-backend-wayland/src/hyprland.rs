//! Hyprland-specific IPC client and dedicated measurement cursor sampler.
//!
//! Hyprland is not a wlroots protocol, so Hyprland-specific queries
//! (`cursorpos`, `j/getoption`, `j/devices`, `j/monitors`) live in this
//! dedicated module rather than the wlroots capture/emit code.
//!
//! - [`HyprlandIpcClient`] talks to `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket.sock`
//!   (or an explicit socket path in tests).
//! - [`HyprlandMeasureThread`] is spawned **only** during an active
//!   pointer-measurement window and stopped/joined immediately afterward; it
//!   never runs on or blocks the Wayland input hot path.

use std::env;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use omniput_backend::{
    EmitAlert, EmitAlertSink, HyprlandDevicePointer, HyprlandPointerSettings, OsPointerSettings,
    PointerEnvironment, PointerMeasureTap, ScreenOutput,
};
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};

use crate::error::WaylandError;
use crate::wayland_util::{OutputEntry, dispatch_nonblocking};

const IPC_TIMEOUT: Duration = Duration::from_millis(200);
const MEASURE_SAMPLE_INTERVAL: Duration = Duration::from_millis(15);
const DIVERGENCE_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Synchronous client for Hyprland's command socket (`.socket.sock`).
#[derive(Debug, Clone)]
pub struct HyprlandIpcClient {
    socket_path: PathBuf,
}

impl HyprlandIpcClient {
    /// Resolves the active Hyprland IPC socket from `XDG_RUNTIME_DIR` and
    /// `HYPRLAND_INSTANCE_SIGNATURE`, returning `None` if either is unset or
    /// the socket does not exist.
    #[must_use]
    pub fn from_env() -> Option<Self> {
        let runtime_dir = env::var_os("XDG_RUNTIME_DIR")?;
        let sig = env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
        if runtime_dir.is_empty() || sig.is_empty() {
            return None;
        }
        let path = PathBuf::from(runtime_dir)
            .join("hypr")
            .join(sig)
            .join(".socket.sock");
        path.exists().then_some(Self { socket_path: path })
    }

    /// Resolves the active Hyprland event socket (`.socket2.sock`) from
    /// `XDG_RUNTIME_DIR` and `HYPRLAND_INSTANCE_SIGNATURE`, returning `None` if
    /// either is unset or the socket does not exist.
    #[must_use]
    pub fn event_socket_path_from_env() -> Option<PathBuf> {
        let runtime_dir = env::var_os("XDG_RUNTIME_DIR")?;
        let sig = env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
        if runtime_dir.is_empty() || sig.is_empty() {
            return None;
        }
        let path = PathBuf::from(runtime_dir)
            .join("hypr")
            .join(sig)
            .join(".socket2.sock");
        path.exists().then_some(path)
    }

    /// Creates a client targeting an explicit Unix socket path (for testing).
    #[must_use]
    pub fn with_socket_path(socket_path: PathBuf) -> Self {
        Self { socket_path }
    }

    /// Returns the socket path this client connects to.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Sends one Hyprland IPC request and reads the complete response string.
    pub fn request(&self, command: &str) -> Result<String, WaylandError> {
        let mut stream = UnixStream::connect(&self.socket_path)?;
        let _ = stream.set_read_timeout(Some(IPC_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IPC_TIMEOUT));
        stream.write_all(command.as_bytes())?;
        stream.flush()?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        Ok(response)
    }

    /// Queries the current cursor position in logical desktop coordinates via `cursorpos`.
    pub fn cursor_pos(&self) -> Result<(i32, i32), WaylandError> {
        let raw = self.request("cursorpos")?;
        parse_cursorpos(&raw)
    }

    /// Reads Hyprland pointer settings (`input:sensitivity`, `input:accel_profile`,
    /// per-device overrides) and monitor layout (`j/monitors`) read-only.
    pub fn read_pointer_environment(&self) -> Result<PointerEnvironment, WaylandError> {
        let mut hypr = HyprlandPointerSettings::default();

        if let Ok(raw) = self.request("j/getoption input:sensitivity")
            && let Ok((val, is_set)) = parse_getoption_float(&raw)
        {
            hypr.sensitivity = Some(val);
            if !is_set && val == 0.0 {
                // Keep default value visible while marking sensitivity present.
                hypr.sensitivity = Some(val);
            }
        }

        if let Ok(raw) = self.request("j/getoption input:accel_profile")
            && let Ok((val, is_set)) = parse_getoption_str(&raw)
        {
            if is_set || !val.is_empty() {
                hypr.accel_profile = Some(val);
            } else {
                hypr.accel_profile = Some("default".to_string());
            }
        }

        if let Ok(raw) = self.request("j/devices")
            && let Ok(mut devs) = parse_devices(&raw)
        {
            for dev in &mut devs {
                if dev.sensitivity.is_none()
                    && let Ok(opt_raw) =
                        self.request(&format!("j/getoption device[{}]:sensitivity", dev.name))
                    && let Ok((val, is_set)) = parse_getoption_float(&opt_raw)
                    && is_set
                {
                    dev.sensitivity = Some(val);
                }
                if dev.accel_profile.is_none()
                    && let Ok(opt_raw) =
                        self.request(&format!("j/getoption device[{}]:accel_profile", dev.name))
                    && let Ok((val, is_set)) = parse_getoption_str(&opt_raw)
                    && is_set
                    && !val.is_empty()
                {
                    dev.accel_profile = Some(val);
                }
            }
            hypr.devices = devs;
        }

        let outputs = self
            .request("j/monitors")
            .and_then(|raw| parse_monitors(&raw))
            .unwrap_or_default();

        Ok(PointerEnvironment {
            settings: OsPointerSettings {
                os: "hyprland".to_string(),
                windows: None,
                hyprland: Some(hypr),
            },
            outputs,
        })
    }
}

/// Dedicated `cursorpos` polling thread active **only** during a measurement window.
///
/// Correlation strategy: samples `cursorpos` at a fixed `15 ms` cadence
/// whenever [`PointerMeasureTap::emit_seq`] advances (plus an initial baseline
/// read and a `15 ms` quiet-settle read after motion stops), pushing timestamped
/// cursor coordinates into [`PointerMeasureTap::push_position`]. Because the
/// analyzer integrates emitted counts between settled position updates and
/// totals `sum(|delta_px|) / sum(|delta_counts|)` per speed bucket, any single
/// compositor-frame lag cancels out across continuous sweeps while avoiding
/// any Hyprland IPC I/O on the Wayland input hot path.
pub struct HyprlandMeasureThread {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl HyprlandMeasureThread {
    /// Spawns the dedicated `cursorpos` polling thread for `client` and `tap`.
    pub fn spawn(client: HyprlandIpcClient, tap: Arc<PointerMeasureTap>) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("omniput-hypr-measure".to_string())
            .spawn(move || {
                if let Ok((x, y)) = client.cursor_pos() {
                    tap.push_position(x, y);
                }
                let mut last_seq = tap.emit_seq();
                let mut settle_pending = false;

                while !stop_clone.load(Ordering::Acquire) {
                    thread::sleep(MEASURE_SAMPLE_INTERVAL);
                    let cur_seq = tap.emit_seq();
                    if cur_seq != last_seq {
                        last_seq = cur_seq;
                        settle_pending = true;
                        if let Ok((x, y)) = client.cursor_pos() {
                            tap.push_position(x, y);
                        }
                    } else if settle_pending {
                        settle_pending = false;
                        if let Ok((x, y)) = client.cursor_pos() {
                            tap.push_position(x, y);
                        }
                    }
                }

                // Final read on stop to capture any motion from the last tick.
                if (tap.emit_seq() != last_seq || settle_pending)
                    && let Ok((x, y)) = client.cursor_pos()
                {
                    tap.push_position(x, y);
                }
            })?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }

    /// Signals the polling thread to exit and joins it cleanly.
    pub fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for HyprlandMeasureThread {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// Lock-free, allocation-free atomic bridge recording injected relative pointer
/// motion and `place_cursor` resets from [`crate::WaylandEmitBackend`] for
/// [`HyprlandDivergenceThread`].
#[derive(Debug, Default)]
pub struct EmitMotionTap {
    inj_dx: AtomicI64,
    inj_dy: AtomicI64,
    reset_seq: AtomicU64,
}

impl EmitMotionTap {
    /// Creates an empty tap.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            inj_dx: AtomicI64::new(0),
            inj_dy: AtomicI64::new(0),
            reset_seq: AtomicU64::new(0),
        }
    }

    /// Records injected relative motion on the emit hot path (wait-free).
    pub fn record_motion(&self, dx: i32, dy: i32) {
        self.inj_dx.fetch_add(i64::from(dx), Ordering::Relaxed);
        self.inj_dy.fetch_add(i64::from(dy), Ordering::Relaxed);
    }

    /// Signals a cursor placement warp (`place_cursor`) so divergence detection
    /// re-anchors after compositor settling.
    pub fn record_place_reset(&self) {
        self.inj_dx.store(0, Ordering::Relaxed);
        self.inj_dy.store(0, Ordering::Relaxed);
        self.reset_seq.fetch_add(1, Ordering::Release);
    }

    /// Drains accumulated injected motion deltas since the previous poll.
    #[must_use]
    pub fn take_motion(&self) -> (i64, i64) {
        (
            self.inj_dx.swap(0, Ordering::AcqRel),
            self.inj_dy.swap(0, Ordering::AcqRel),
        )
    }

    /// Returns the monotonic placement-reset counter.
    #[must_use]
    pub fn reset_seq(&self) -> u64 {
        self.reset_seq.load(Ordering::Acquire)
    }
}

/// Tuning parameters for [`CursorDivergenceDetector`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CursorDivergenceConfig {
    /// Minimum unexplained cursor motion (pixels) when no injection occurred recently.
    pub quiet_threshold_px: i32,
    /// Tolerance margin (pixels) during active injection for sub-pixel rounding / 1-frame lag.
    pub active_margin_px: i32,
    /// Generous upper multiplier on injected counts for OS sensitivity scaling.
    pub max_gain: f64,
    /// Quiet settle window after the last injection or `place_cursor` reset.
    pub settle_grace: Duration,
}

impl Default for CursorDivergenceConfig {
    fn default() -> Self {
        Self {
            quiet_threshold_px: 4,
            active_margin_px: 28,
            max_gain: 3.0,
            settle_grace: Duration::from_millis(80),
        }
    }
}

/// Pure state machine comparing observed Hyprland `cursorpos` positions against
/// omniput's injected relative motion to detect local physical mouse use while
/// remotely controlled.
#[derive(Debug, Clone)]
pub struct CursorDivergenceDetector {
    cfg: CursorDivergenceConfig,
    anchor: Option<(i32, i32)>,
    recent_inj_dx: i64,
    recent_inj_dy: i64,
    last_inject_at: Option<Instant>,
    reset_until: Option<Instant>,
}

impl CursorDivergenceDetector {
    /// Creates a fresh detector with `cfg`.
    #[must_use]
    pub const fn new(cfg: CursorDivergenceConfig) -> Self {
        Self {
            cfg,
            anchor: None,
            recent_inj_dx: 0,
            recent_inj_dy: 0,
            last_inject_at: None,
            reset_until: None,
        }
    }

    /// Resets the baseline after `place_cursor` or entering controlled mode.
    pub fn on_place_reset(&mut self, now: Instant) {
        self.anchor = None;
        self.recent_inj_dx = 0;
        self.recent_inj_dy = 0;
        self.last_inject_at = None;
        self.reset_until = Some(now + self.cfg.settle_grace);
    }

    /// Feeds an observed `cursorpos` and the injected `(inj_dx, inj_dy)` deltas
    /// accumulated since the previous sample. Returns `true` when cursor motion
    /// cannot be explained by omniput's injections (indicating local mouse use).
    pub fn on_sample(&mut self, pos: (i32, i32), inj_dx: i64, inj_dy: i64, now: Instant) -> bool {
        if self.anchor.is_none() && self.reset_until.is_none() {
            self.anchor = Some(pos);
            return false;
        }

        if inj_dx != 0 || inj_dy != 0 {
            self.recent_inj_dx = self.recent_inj_dx.saturating_add(inj_dx);
            self.recent_inj_dy = self.recent_inj_dy.saturating_add(inj_dy);
            self.last_inject_at = Some(now);
        }

        if self.reset_until.is_some_and(|dl| now < dl) {
            self.anchor = Some(pos);
            return false;
        }
        self.reset_until = None;

        let Some((ax, ay)) = self.anchor else {
            self.anchor = Some(pos);
            return false;
        };

        let obs_dx = i64::from(pos.0) - i64::from(ax);
        let obs_dy = i64::from(pos.1) - i64::from(ay);
        self.anchor = Some(pos);

        let in_active_window = self
            .last_inject_at
            .is_some_and(|t| now.saturating_duration_since(t) < self.cfg.settle_grace);

        if !in_active_window {
            self.recent_inj_dx = 0;
            self.recent_inj_dy = 0;
            let thresh = i64::from(self.cfg.quiet_threshold_px.max(1));
            return obs_dx.abs() >= thresh || obs_dy.abs() >= thresh;
        }

        let margin = i64::from(self.cfg.active_margin_px.max(1));
        let div_x = axis_diverged(obs_dx, self.recent_inj_dx, self.cfg.max_gain, margin);
        let div_y = axis_diverged(obs_dy, self.recent_inj_dy, self.cfg.max_gain, margin);
        if div_x || div_y {
            return true;
        }

        consume_explained_delta(obs_dx, &mut self.recent_inj_dx);
        consume_explained_delta(obs_dy, &mut self.recent_inj_dy);
        false
    }
}

fn axis_diverged(obs: i64, inj: i64, max_gain: f64, margin: i64) -> bool {
    let scaled = (inj as f64 * max_gain).round() as i64;
    let (min_allowed, max_allowed) = if inj >= 0 {
        (-margin, scaled.saturating_add(margin))
    } else {
        (scaled.saturating_sub(margin), margin)
    };
    obs < min_allowed || obs > max_allowed
}

fn consume_explained_delta(obs: i64, recent: &mut i64) {
    if obs == 0 || *recent == 0 || obs.signum() != recent.signum() {
        return;
    }
    if obs.abs() < recent.abs() {
        *recent -= obs;
    } else {
        *recent = 0;
    }
}

/// Non-hot-path thread active only while Hyprland is remotely controlled,
/// polling `cursorpos` and invoking `alert_sink(EmitAlert::LocalTakeover)` when
/// [`CursorDivergenceDetector`] detects unexplained cursor motion.
pub struct HyprlandDivergenceThread {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

struct WaylandTopologyState {
    xdg_output_manager: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    outputs: Vec<OutputEntry>,
    tap: Arc<EmitMotionTap>,
    needs_sync: bool,
    armed: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandTopologyState {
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
                            state.needs_sync = true;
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
                    state.needs_sync = true;
                    if state.armed {
                        state.tap.record_place_reset();
                    }
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(pos) = state.outputs.iter().position(|o| o.id == name) {
                    let removed = state.outputs.swap_remove(pos);
                    removed.destroy_proxies();
                    if state.armed {
                        state.tap.record_place_reset();
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for WaylandTopologyState {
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
            && state.armed
        {
            state.tap.record_place_reset();
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for WaylandTopologyState {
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
            && state.armed
        {
            state.tap.record_place_reset();
        }
    }
}

delegate_noop!(WaylandTopologyState: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);

impl HyprlandDivergenceThread {
    /// Spawns the non-hot-path divergence watcher thread, driving output
    /// topology resets from Wayland `wl_registry` / `wl_output` / `zxdg_output_v1`
    /// events on `wayland_conn`.
    pub fn spawn(
        client: HyprlandIpcClient,
        wayland_conn: Connection,
        tap: Arc<EmitMotionTap>,
        alert_sink: EmitAlertSink,
    ) -> io::Result<Self> {
        Self::spawn_with_wayland_and_interval(
            client,
            Some(wayland_conn),
            tap,
            alert_sink,
            DIVERGENCE_POLL_INTERVAL,
        )
    }

    /// Spawns the divergence watcher with a custom poll interval (for testing).
    pub fn spawn_with_interval(
        client: HyprlandIpcClient,
        tap: Arc<EmitMotionTap>,
        alert_sink: EmitAlertSink,
        poll_interval: Duration,
    ) -> io::Result<Self> {
        Self::spawn_with_wayland_and_interval(client, None, tap, alert_sink, poll_interval)
    }

    /// Spawns the divergence watcher with an optional Wayland [`Connection`]
    /// for topology-change baseline resets and a custom poll interval.
    pub fn spawn_with_wayland_and_interval(
        client: HyprlandIpcClient,
        wayland_conn: Option<Connection>,
        tap: Arc<EmitMotionTap>,
        alert_sink: EmitAlertSink,
        poll_interval: Duration,
    ) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("omniput-hypr-takeover".to_string())
            .spawn(move || {
                let mut detector = CursorDivergenceDetector::new(CursorDivergenceConfig::default());
                let mut wayland_monitor = wayland_conn.map(|conn| {
                    let mut queue: EventQueue<WaylandTopologyState> = conn.new_event_queue();
                    let qh = queue.handle();
                    let _reg = conn.display().get_registry(&qh, ());
                    let mut state = WaylandTopologyState {
                        xdg_output_manager: None,
                        outputs: Vec::new(),
                        tap: Arc::clone(&tap),
                        needs_sync: true,
                        armed: false,
                    };
                    while state.needs_sync {
                        state.needs_sync = false;
                        if queue.roundtrip(&mut state).is_err() {
                            break;
                        }
                    }
                    state.armed = true;
                    (queue, state)
                });
                let mut last_reset_seq = tap.reset_seq();
                let _ = tap.take_motion();
                if let Ok(pos) = client.cursor_pos() {
                    let _ = detector.on_sample(pos, 0, 0, Instant::now());
                }

                while !stop_c.load(Ordering::Acquire) {
                    thread::sleep(poll_interval);
                    if stop_c.load(Ordering::Acquire) {
                        break;
                    }
                    let now = Instant::now();
                    if let Some((queue, state)) = &mut wayland_monitor {
                        let _ = dispatch_nonblocking(queue, state);
                    }

                    let cur_reset_seq = tap.reset_seq();
                    if cur_reset_seq != last_reset_seq {
                        last_reset_seq = cur_reset_seq;
                        detector.on_place_reset(now);
                    }
                    let (dx, dy) = tap.take_motion();
                    if let Ok(pos) = client.cursor_pos()
                        && detector.on_sample(pos, dx, dy, now)
                    {
                        alert_sink(EmitAlert::LocalTakeover);
                        break;
                    }
                }

                if let Some((queue, state)) = wayland_monitor {
                    for output in &state.outputs {
                        output.destroy_proxies();
                    }
                    let _ = queue.flush();
                }
            })?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }

    /// Signals the watcher thread to stop and joins it cleanly.
    pub fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for HyprlandDivergenceThread {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// Returns `true` if a Hyprland `.socket2.sock` event line indicates a change
/// to pointer settings or monitor configuration.
#[must_use]
pub fn is_hyprland_env_event(line: &str) -> bool {
    let event_name = line.split_once(">>").map_or(line, |(name, _)| name).trim();
    matches!(
        event_name,
        "configreloaded"
            | "monitoradded"
            | "monitoraddedv2"
            | "monitorremoved"
            | "monitorremovedv2"
    )
}

/// Parses Hyprland's `cursorpos` response (e.g. `"1234, 567\n"`).
pub fn parse_cursorpos(raw: &str) -> Result<(i32, i32), WaylandError> {
    let trimmed = raw.trim();
    let (x_str, y_str) = trimmed.split_once(',').ok_or_else(|| {
        WaylandError::Keymap(format!("invalid Hyprland cursorpos response `{trimmed}`"))
    })?;
    let x = parse_coord(x_str.trim())?;
    let y = parse_coord(y_str.trim())?;
    Ok((x, y))
}

fn parse_coord(s: &str) -> Result<i32, WaylandError> {
    if let Ok(v) = s.parse::<i32>() {
        return Ok(v);
    }
    let f = s
        .parse::<f64>()
        .map_err(|_| WaylandError::Keymap(format!("invalid Hyprland coordinate `{s}`")))?;
    if !f.is_finite() {
        return Err(WaylandError::Keymap(format!(
            "non-finite Hyprland coordinate `{s}`"
        )));
    }
    Ok(f.round() as i32)
}

/// Parses a Hyprland `j/getoption` JSON response for a numeric option.
pub fn parse_getoption_float(json: &str) -> Result<(f64, bool), WaylandError> {
    let val = parse_json(json).map_err(WaylandError::Keymap)?;
    let obj = val
        .as_object()
        .ok_or_else(|| WaylandError::Keymap("expected JSON object from j/getoption".to_string()))?;
    let is_set = obj.get("set").and_then(JsonValue::as_bool).unwrap_or(false);
    let num = obj
        .get("float")
        .and_then(JsonValue::as_f64)
        .or_else(|| obj.get("int").and_then(JsonValue::as_f64))
        .ok_or_else(|| {
            WaylandError::Keymap("missing `float`/`int` field in j/getoption".to_string())
        })?;
    Ok((num, is_set))
}

/// Parses a Hyprland `j/getoption` JSON response for a string option.
pub fn parse_getoption_str(json: &str) -> Result<(String, bool), WaylandError> {
    let val = parse_json(json).map_err(WaylandError::Keymap)?;
    let obj = val
        .as_object()
        .ok_or_else(|| WaylandError::Keymap("expected JSON object from j/getoption".to_string()))?;
    let is_set = obj.get("set").and_then(JsonValue::as_bool).unwrap_or(false);
    let raw_s = obj
        .get("str")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| WaylandError::Keymap("missing `str` field in j/getoption".to_string()))?;
    let normalized = if raw_s == "[[EMPTY]]" {
        String::new()
    } else {
        raw_s.to_string()
    };
    Ok((normalized, is_set))
}

/// Parses Hyprland `j/devices` JSON and extracts pointer (`mice`) entries.
pub fn parse_devices(json: &str) -> Result<Vec<HyprlandDevicePointer>, WaylandError> {
    let val = parse_json(json).map_err(WaylandError::Keymap)?;
    let obj = val
        .as_object()
        .ok_or_else(|| WaylandError::Keymap("expected JSON object from j/devices".to_string()))?;
    let Some(mice) = obj.get("mice").and_then(JsonValue::as_array) else {
        return Ok(Vec::new());
    };

    let mut out = Vec::with_capacity(mice.len());
    for item in mice {
        let Some(dev) = item.as_object() else {
            continue;
        };
        let Some(name) = dev.get("name").and_then(JsonValue::as_str) else {
            continue;
        };
        let default_speed = dev.get("defaultSpeed").and_then(JsonValue::as_f64);
        let sensitivity = dev.get("sensitivity").and_then(JsonValue::as_f64);
        let accel_profile = dev
            .get("accelProfile")
            .or_else(|| dev.get("accel_profile"))
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty() && *s != "[[EMPTY]]")
            .map(str::to_string);

        out.push(HyprlandDevicePointer {
            name: name.to_string(),
            default_speed,
            sensitivity,
            accel_profile,
        });
    }
    Ok(out)
}

/// Parses Hyprland `j/monitors` JSON into logical [`ScreenOutput`] descriptors.
pub fn parse_monitors(json: &str) -> Result<Vec<ScreenOutput>, WaylandError> {
    let val = parse_json(json).map_err(WaylandError::Keymap)?;
    let arr = val
        .as_array()
        .ok_or_else(|| WaylandError::Keymap("expected JSON array from j/monitors".to_string()))?;

    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(m) = item.as_object() else {
            continue;
        };
        if m.get("disabled").and_then(JsonValue::as_bool) == Some(true) {
            continue;
        }
        let name = m
            .get("name")
            .and_then(JsonValue::as_str)
            .unwrap_or("unknown")
            .to_string();
        let x = m.get("x").and_then(JsonValue::as_i64).unwrap_or(0) as i32;
        let y = m.get("y").and_then(JsonValue::as_i64).unwrap_or(0) as i32;
        let raw_w = m.get("width").and_then(JsonValue::as_i64).unwrap_or(0) as i32;
        let raw_h = m.get("height").and_then(JsonValue::as_i64).unwrap_or(0) as i32;
        let scale = m
            .get("scale")
            .and_then(JsonValue::as_f64)
            .filter(|s| s.is_finite() && *s > 0.0)
            .unwrap_or(1.0);
        let transform = m.get("transform").and_then(JsonValue::as_i64).unwrap_or(0);
        let swaps = matches!(transform, 1 | 3 | 5 | 7);
        let (mode_w, mode_h) = if swaps {
            (raw_h, raw_w)
        } else {
            (raw_w, raw_h)
        };
        let logical_w = (f64::from(mode_w) / scale).round() as i32;
        let logical_h = (f64::from(mode_h) / scale).round() as i32;
        let primary = m
            .get("focused")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false)
            || m.get("id").and_then(JsonValue::as_i64) == Some(0);
        let dpi = (scale * 96.0).round().max(1.0) as u32;

        out.push(ScreenOutput {
            name,
            x,
            y,
            width: logical_w,
            height: logical_h,
            scale,
            dpi,
            primary,
        });
    }
    Ok(out)
}

// --- Minimal zero-dependency JSON parser ---

#[derive(Debug, Clone, PartialEq)]
enum JsonValue {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

struct JsonObjectRef<'a>(&'a [(String, JsonValue)]);

impl<'a> JsonObjectRef<'a> {
    fn get(&self, key: &str) -> Option<&'a JsonValue> {
        self.0.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v)
    }
}

impl JsonValue {
    fn as_object(&self) -> Option<JsonObjectRef<'_>> {
        match self {
            Self::Object(entries) => Some(JsonObjectRef(entries)),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Number(n) => Some(*n),
            _ => None,
        }
    }

    fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Number(n) if n.is_finite() => Some(n.round() as i64),
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Result<JsonValue, String> {
        match self.peek() {
            Some(b'{') => self.parse_object(),
            Some(b'[') => self.parse_array(),
            Some(b'"') => self.parse_string().map(JsonValue::String),
            Some(b't') => self.expect_literal(b"true", JsonValue::Bool(true)),
            Some(b'f') => self.expect_literal(b"false", JsonValue::Bool(false)),
            Some(b'n') => self.expect_literal(b"null", JsonValue::Null),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(other) => Err(format!(
                "unexpected JSON byte `{}` at {}",
                other as char, self.pos
            )),
            None => Err("unexpected end of JSON".to_string()),
        }
    }

    fn expect_literal(&mut self, lit: &[u8], val: JsonValue) -> Result<JsonValue, String> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(format!("invalid JSON literal at {}", self.pos))
        }
    }

    fn parse_object(&mut self) -> Result<JsonValue, String> {
        self.pos += 1; // '{'
        let mut entries = Vec::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(entries));
        }
        loop {
            if self.peek() != Some(b'"') {
                return Err(format!("expected JSON object key at {}", self.pos));
            }
            let key = self.parse_string()?;
            if self.peek() != Some(b':') {
                return Err(format!("expected `:` after JSON key at {}", self.pos));
            }
            self.pos += 1;
            let val = self.parse_value()?;
            entries.push((key, val));
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(entries));
                }
                _ => {
                    return Err(format!(
                        "expected `,` or `}}` in JSON object at {}",
                        self.pos
                    ));
                }
            }
        }
    }

    fn parse_array(&mut self) -> Result<JsonValue, String> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => return Err(format!("expected `,` or `]` in JSON array at {}", self.pos)),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.pos += 1; // '"'
        let mut out = String::new();
        while let Some(&b) = self.bytes.get(self.pos) {
            self.pos += 1;
            if b == b'"' {
                return Ok(out);
            }
            if b == b'\\' {
                let esc = *self
                    .bytes
                    .get(self.pos)
                    .ok_or_else(|| "unterminated JSON escape".to_string())?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let hex = self
                            .bytes
                            .get(self.pos..self.pos + 4)
                            .ok_or_else(|| "short \\u escape in JSON".to_string())?;
                        self.pos += 4;
                        let hex_str = std::str::from_utf8(hex)
                            .map_err(|_| "invalid utf8 in \\u escape".to_string())?;
                        let code = u32::from_str_radix(hex_str, 16)
                            .map_err(|_| "invalid hex in \\u escape".to_string())?;
                        if let Some(ch) = char::from_u32(code) {
                            out.push(ch);
                        }
                    }
                    other => return Err(format!("invalid JSON escape \\{}", other as char)),
                }
            } else if b < 0x80 {
                out.push(b as char);
            } else {
                // Multi-byte UTF-8 sequence starting at `self.pos - 1`.
                let start = self.pos - 1;
                let rest = std::str::from_utf8(&self.bytes[start..])
                    .map_err(|_| "invalid UTF-8 in JSON string".to_string())?;
                let ch = rest
                    .chars()
                    .next()
                    .ok_or_else(|| "empty UTF-8 char".to_string())?;
                self.pos = start + ch.len_utf8();
                out.push(ch);
            }
        }
        Err("unterminated JSON string".to_string())
    }

    fn parse_number(&mut self) -> Result<JsonValue, String> {
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-') {
                self.pos += 1;
            } else {
                break;
            }
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "invalid UTF-8 in JSON number".to_string())?;
        let n = s
            .parse::<f64>()
            .map_err(|_| format!("invalid JSON number `{s}`"))?;
        Ok(JsonValue::Number(n))
    }
}

fn parse_json(input: &str) -> Result<JsonValue, String> {
    let mut parser = JsonParser::new(input);
    let val = parser.parse_value()?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(format!("trailing JSON content at {}", parser.pos));
    }
    Ok(val)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn parses_captured_cursorpos_responses() {
        assert_eq!(parse_cursorpos("1234, 567\n").unwrap(), (1234, 567));
        assert_eq!(parse_cursorpos("-120,450").unwrap(), (-120, 450));
        assert_eq!(parse_cursorpos("960.4, 539.6\n").unwrap(), (960, 540));
        assert!(parse_cursorpos("not-a-pos").is_err());
    }

    #[test]
    fn parses_captured_getoption_responses() {
        let sens = r#"{
            "option": "input:sensitivity",
            "float": -0.35,
            "set": true
        }"#;
        assert_eq!(parse_getoption_float(sens).unwrap(), (-0.35, true));

        let prof = r#"{
            "option": "input:accel_profile",
            "str": "flat",
            "set": true
        }"#;
        assert_eq!(
            parse_getoption_str(prof).unwrap(),
            ("flat".to_string(), true)
        );

        let empty_prof = r#"{
            "option": "input:accel_profile",
            "str": "[[EMPTY]]",
            "set": false
        }"#;
        assert_eq!(
            parse_getoption_str(empty_prof).unwrap(),
            (String::new(), false)
        );
    }

    #[test]
    fn parses_captured_devices_and_monitors_responses() {
        let devices_json = r#"{
            "mice": [
                {
                    "address": "0x55d8c12a3010",
                    "name": "logitech-g-pro-x-superlight",
                    "defaultSpeed": 0.0,
                    "scrollFactor": 1.0
                },
                {
                    "address": "0x55d8c12a3920",
                    "name": "elan-touchpad",
                    "defaultSpeed": 0.25,
                    "sensitivity": -0.2,
                    "accelProfile": "adaptive"
                }
            ],
            "keyboards": []
        }"#;
        let devs = parse_devices(devices_json).unwrap();
        assert_eq!(devs.len(), 2);
        assert_eq!(devs[0].name, "logitech-g-pro-x-superlight");
        assert_eq!(devs[0].default_speed, Some(0.0));
        assert_eq!(devs[0].sensitivity, None);
        assert_eq!(devs[1].name, "elan-touchpad");
        assert_eq!(devs[1].default_speed, Some(0.25));
        assert_eq!(devs[1].sensitivity, Some(-0.2));
        assert_eq!(devs[1].accel_profile.as_deref(), Some("adaptive"));

        let monitors_json = r#"[
            {
                "id": 0,
                "name": "DP-1",
                "width": 2560,
                "height": 1440,
                "x": 0,
                "y": 0,
                "scale": 1.25,
                "transform": 0,
                "focused": true,
                "disabled": false
            },
            {
                "id": 1,
                "name": "HDMI-A-1",
                "width": 1920,
                "height": 1080,
                "x": 2048,
                "y": 0,
                "scale": 1.0,
                "transform": 1,
                "focused": false,
                "disabled": false
            }
        ]"#;
        let mons = parse_monitors(monitors_json).unwrap();
        assert_eq!(mons.len(), 2);
        assert_eq!(mons[0].name, "DP-1");
        assert_eq!(mons[0].width, 2048);
        assert_eq!(mons[0].height, 1152);
        assert_eq!(mons[0].dpi, 120);
        assert!(mons[0].primary);
        assert_eq!(mons[1].name, "HDMI-A-1");
        // transform 1 swaps 1920x1080 -> 1080x1920
        assert_eq!(mons[1].width, 1080);
        assert_eq!(mons[1].height, 1920);
        assert!(!mons[1].primary);
    }

    #[test]
    fn ipc_client_talks_to_fake_unix_socket() {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let sock_path = std::env::temp_dir().join(format!(
            "omniput-hypr-test-{}-{}.sock",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();

        let srv = thread::spawn(move || {
            for stream in listener.incoming().take(7) {
                let mut stream = stream.unwrap();
                let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                let mut buf = [0u8; 256];
                let n = stream.read(&mut buf).unwrap();
                let req = std::str::from_utf8(&buf[..n]).unwrap();
                let reply = match req {
                    "cursorpos" => "842, 319\n",
                    "j/getoption input:sensitivity" => {
                        r#"{"option":"input:sensitivity","float":0.15,"set":true}"#
                    }
                    "j/getoption input:accel_profile" => {
                        r#"{"option":"input:accel_profile","str":"flat","set":true}"#
                    }
                    "j/devices" => r#"{"mice":[{"name":"test-mouse","defaultSpeed":0.0}]}"#,
                    "j/monitors" => {
                        r#"[{"id":0,"name":"DP-1","width":1920,"height":1080,"x":0,"y":0,"scale":1.0,"transform":0,"focused":true}]"#
                    }
                    _ => r#"{"option":"unknown","float":0.0,"set":false}"#,
                };
                stream.write_all(reply.as_bytes()).unwrap();
            }
        });

        let client = HyprlandIpcClient::with_socket_path(sock_path.clone());
        assert_eq!(client.cursor_pos().unwrap(), (842, 319));
        let env = client.read_pointer_environment().unwrap();
        assert_eq!(env.settings.os, "hyprland");
        let hypr = env.settings.hyprland.unwrap();
        assert_eq!(hypr.sensitivity, Some(0.15));
        assert_eq!(hypr.accel_profile.as_deref(), Some("flat"));
        assert_eq!(hypr.devices.len(), 1);
        assert_eq!(hypr.devices[0].name, "test-mouse");
        assert_eq!(env.outputs.len(), 1);
        assert_eq!(env.outputs[0].width, 1920);

        srv.join().unwrap();
        let _ = std::fs::remove_file(&sock_path);
    }

    #[test]
    fn filters_hyprland_socket2_env_events() {
        assert!(is_hyprland_env_event("configreloaded>>"));
        assert!(is_hyprland_env_event("monitoradded>>DP-1"));
        assert!(is_hyprland_env_event("monitoraddedv2>>1,DP-1,Dell"));
        assert!(is_hyprland_env_event("monitorremoved>>HDMI-A-1"));
        assert!(is_hyprland_env_event("monitorremovedv2>>2,HDMI-A-1,LG"));
        assert!(!is_hyprland_env_event("activewindow>>kitty,zsh"));
        assert!(!is_hyprland_env_event("workspace>>2"));
        assert!(!is_hyprland_env_event("focusedmon>>DP-1,2"));
    }

    #[test]
    fn cursor_divergence_detector_distinguishes_injected_lag_from_local_mouse() {
        let mut det = CursorDivergenceDetector::new(CursorDivergenceConfig::default());
        let t0 = Instant::now();

        // Prime baseline at (500, 500).
        assert!(!det.on_sample((500, 500), 0, 0, t0));

        // 1-frame compositor lag: injection (+40, 0) arrives before cursorpos moves, then settles.
        assert!(!det.on_sample((500, 500), 40, 0, t0 + Duration::from_millis(20)));
        assert!(!det.on_sample((540, 500), 0, 0, t0 + Duration::from_millis(45)));
        assert!(!det.on_sample((540, 500), 0, 0, t0 + Duration::from_millis(120)));

        // Sensitivity scaling (e.g. 2.0x) and edge clamping (0 movement) do not false-trigger.
        assert!(!det.on_sample((580, 500), 20, 0, t0 + Duration::from_millis(140)));
        assert!(!det.on_sample((580, 500), 20, 0, t0 + Duration::from_millis(160)));

        // Past settle_grace (80ms), small unexplained local mouse move (>= 4px) triggers takeover.
        assert!(det.on_sample((585, 500), 0, 0, t0 + Duration::from_millis(260)));

        // Reset after place_cursor absorbs the jump during settle_grace.
        let t_reset = t0 + Duration::from_millis(300);
        det.on_place_reset(t_reset);
        assert!(!det.on_sample((0, 540), 0, 0, t_reset + Duration::from_millis(20)));
        assert!(!det.on_sample((0, 540), 0, 0, t_reset + Duration::from_millis(90)));

        // Opposite-direction local mouse movement during active remote injection triggers takeover.
        assert!(!det.on_sample((20, 540), 20, 0, t_reset + Duration::from_millis(110)));
        assert!(det.on_sample((-30, 540), 20, 0, t_reset + Duration::from_millis(130)));
    }

    #[test]
    fn divergence_thread_detects_unexplained_motion_over_fake_socket() {
        use std::sync::Mutex;
        use std::sync::atomic::AtomicUsize;

        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let sock_path = std::env::temp_dir().join(format!(
            "omniput-hypr-div-{}-{}.sock",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();

        let pos = Arc::new(Mutex::new((500i32, 500i32)));
        let pos_srv = Arc::clone(&pos);
        let reqs = Arc::new(AtomicUsize::new(0));
        let reqs_srv = Arc::clone(&reqs);
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_srv_c = Arc::clone(&stop_srv);
        listener.set_nonblocking(true).unwrap();

        let srv = thread::spawn(move || {
            while !stop_srv_c.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut buf = [0u8; 64];
                        let _ = stream.read(&mut buf);
                        let (x, y) = *pos_srv.lock().unwrap();
                        let _ = stream.write_all(format!("{x}, {y}\n").as_bytes());
                        reqs_srv.fetch_add(1, Ordering::Release);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let tap = Arc::new(EmitMotionTap::new());
        let alerts = Arc::new(Mutex::new(Vec::<EmitAlert>::new()));
        let alerts_c = Arc::clone(&alerts);
        let sink: EmitAlertSink = Arc::new(move |a| {
            alerts_c.lock().unwrap().push(a);
        });

        let mut watcher = HyprlandDivergenceThread::spawn_with_interval(
            HyprlandIpcClient::with_socket_path(sock_path.clone()),
            Arc::clone(&tap),
            sink,
            Duration::from_millis(10),
        )
        .unwrap();

        let baseline_deadline = Instant::now() + Duration::from_secs(1);
        while reqs.load(Ordering::Acquire) < 1 && Instant::now() < baseline_deadline {
            thread::sleep(Duration::from_millis(5));
        }

        // Inject +30 and update cursorpos to match -> no alert.
        tap.record_motion(30, 0);
        *pos.lock().unwrap() = (530, 500);
        thread::sleep(Duration::from_millis(110));
        assert!(alerts.lock().unwrap().is_empty());

        // Move local cursor without any injection -> alert fires!
        *pos.lock().unwrap() = (560, 500);
        let deadline = Instant::now() + Duration::from_secs(2);
        while alerts.lock().unwrap().is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(*alerts.lock().unwrap(), vec![EmitAlert::LocalTakeover]);

        watcher.stop_and_join();
        stop_srv.store(true, Ordering::Release);
        let _ = srv.join();
        let _ = std::fs::remove_file(&sock_path);
    }

    #[test]
    fn divergence_thread_resets_baseline_on_wayland_topology_event() {
        use std::sync::Mutex;
        use std::sync::atomic::AtomicUsize;

        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let cmd_path =
            std::env::temp_dir().join(format!("omniput-hypr-cmd-{}-{n}.sock", std::process::id()));
        let _ = std::fs::remove_file(&cmd_path);

        let cmd_listener = UnixListener::bind(&cmd_path).unwrap();
        cmd_listener.set_nonblocking(true).unwrap();

        let pos = Arc::new(Mutex::new((1900i32, 500i32)));
        let pos_srv = Arc::clone(&pos);
        let reqs = Arc::new(AtomicUsize::new(0));
        let reqs_srv = Arc::clone(&reqs);
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_srv_c = Arc::clone(&stop_srv);

        let cmd_srv = thread::spawn(move || {
            while !stop_srv_c.load(Ordering::Acquire) {
                match cmd_listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut buf = [0u8; 64];
                        let _ = stream.read(&mut buf);
                        let (x, y) = *pos_srv.lock().unwrap();
                        let _ = stream.write_all(format!("{x}, {y}\n").as_bytes());
                        reqs_srv.fetch_add(1, Ordering::Release);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let (wl_client, mut wl_server) = UnixStream::pair().unwrap();
        let conn = Connection::from_socket(wl_client).unwrap();

        let (trigger_tx, trigger_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let pos_wl = Arc::clone(&pos);
        let wl_srv = thread::spawn(move || {
            let mut hdr = [0u8; 8];
            let mut body = Vec::new();
            let read_msg = |s: &mut UnixStream, h: &mut [u8; 8], b: &mut Vec<u8>| -> (u32, u32) {
                s.read_exact(h).unwrap();
                let obj_id = u32::from_ne_bytes(h[0..4].try_into().unwrap());
                let word = u32::from_ne_bytes(h[4..8].try_into().unwrap());
                let size = (word >> 16) as usize;
                let opcode = word & 0xffff;
                let blen = size.saturating_sub(8);
                b.resize(blen, 0);
                if blen > 0 {
                    s.read_exact(b).unwrap();
                }
                (obj_id, opcode)
            };

            let mut reg_id = 0u32;
            let mut out_id = 0u32;
            // Roundtrip 1: get_registry + sync -> emit wl_output global + callback.done
            loop {
                let (obj, op) = read_msg(&mut wl_server, &mut hdr, &mut body);
                if obj == 1 && op == 1 {
                    reg_id = u32::from_ne_bytes(body[0..4].try_into().unwrap());
                } else if obj == 1 && op == 0 {
                    let cb_id = u32::from_ne_bytes(body[0..4].try_into().unwrap());
                    let mut wire = Vec::with_capacity(48);
                    // wl_registry::global(name=1, interface="wl_output", version=4)
                    wire.extend_from_slice(&reg_id.to_ne_bytes());
                    wire.extend_from_slice(&(32u32 << 16).to_ne_bytes());
                    wire.extend_from_slice(&1u32.to_ne_bytes());
                    wire.extend_from_slice(&10u32.to_ne_bytes());
                    wire.extend_from_slice(b"wl_output\0\0\0");
                    wire.extend_from_slice(&4u32.to_ne_bytes());
                    // wl_callback::done
                    wire.extend_from_slice(&cb_id.to_ne_bytes());
                    wire.extend_from_slice(&(12u32 << 16).to_ne_bytes());
                    wire.extend_from_slice(&0u32.to_ne_bytes());
                    wl_server.write_all(&wire).unwrap();
                    break;
                }
            }

            // Roundtrip 2: registry.bind + sync -> emit initial wl_output::mode + done + callback.done
            loop {
                let (obj, op) = read_msg(&mut wl_server, &mut hdr, &mut body);
                if obj == reg_id && op == 0 && body.len() >= 4 {
                    let n = body.len();
                    out_id = u32::from_ne_bytes(body[n - 4..n].try_into().unwrap());
                } else if obj == 1 && op == 0 {
                    let cb_id = u32::from_ne_bytes(body[0..4].try_into().unwrap());
                    let mut wire = Vec::with_capacity(48);
                    wire.extend_from_slice(&out_id.to_ne_bytes());
                    wire.extend_from_slice(&((24u32 << 16) | 1u32).to_ne_bytes());
                    wire.extend_from_slice(&1u32.to_ne_bytes());
                    wire.extend_from_slice(&1920i32.to_ne_bytes());
                    wire.extend_from_slice(&1080i32.to_ne_bytes());
                    wire.extend_from_slice(&60000i32.to_ne_bytes());
                    wire.extend_from_slice(&out_id.to_ne_bytes());
                    wire.extend_from_slice(&((8u32 << 16) | 2u32).to_ne_bytes());
                    wire.extend_from_slice(&cb_id.to_ne_bytes());
                    wire.extend_from_slice(&(12u32 << 16).to_ne_bytes());
                    wire.extend_from_slice(&0u32.to_ne_bytes());
                    wl_server.write_all(&wire).unwrap();
                    break;
                }
            }

            // Wait for test trigger, then deliver a scale/geometry change on existing output.
            if trigger_rx.recv().is_ok() {
                let mut wire = Vec::with_capacity(24);
                // wl_output::scale(factor=2) + wl_output::done
                wire.extend_from_slice(&out_id.to_ne_bytes());
                wire.extend_from_slice(&((12u32 << 16) | 3u32).to_ne_bytes());
                wire.extend_from_slice(&2i32.to_ne_bytes());
                wire.extend_from_slice(&out_id.to_ne_bytes());
                wire.extend_from_slice(&((8u32 << 16) | 2u32).to_ne_bytes());
                wl_server.write_all(&wire).unwrap();
                *pos_wl.lock().unwrap() = (959, 500);
            }
            let _ = done_rx.recv();
        });

        let tap = Arc::new(EmitMotionTap::new());
        let alerts = Arc::new(Mutex::new(Vec::<EmitAlert>::new()));
        let alerts_c = Arc::clone(&alerts);
        let sink: EmitAlertSink = Arc::new(move |a| {
            alerts_c.lock().unwrap().push(a);
        });

        let mut watcher = HyprlandDivergenceThread::spawn_with_wayland_and_interval(
            HyprlandIpcClient::with_socket_path(cmd_path.clone()),
            Some(conn),
            Arc::clone(&tap),
            sink,
            Duration::from_millis(10),
        )
        .unwrap();

        let baseline_deadline = Instant::now() + Duration::from_secs(2);
        while reqs.load(Ordering::Acquire) < 1 && Instant::now() < baseline_deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(reqs.load(Ordering::Acquire) >= 1);

        // Trigger Wayland scale change clamping cursor 1900 -> 959 with zero injected motion.
        trigger_tx.send(()).unwrap();
        thread::sleep(Duration::from_millis(130));
        assert!(
            alerts.lock().unwrap().is_empty(),
            "Wayland output geometry/scale change must reset CursorDivergenceDetector baseline"
        );

        // After settle_grace expires, real unexplained local motion still triggers.
        *pos.lock().unwrap() = (990, 500);
        let deadline = Instant::now() + Duration::from_secs(2);
        while alerts.lock().unwrap().is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(*alerts.lock().unwrap(), vec![EmitAlert::LocalTakeover]);

        watcher.stop_and_join();
        let _ = done_tx.send(());
        let _ = wl_srv.join();
        stop_srv.store(true, Ordering::Release);
        let _ = cmd_srv.join();
        let _ = std::fs::remove_file(&cmd_path);
    }
}
