//! Dedicated pointer-environment and screen-layout reader for Wayland and
//! Hyprland, isolated onto its own background thread outside the input hot path.
//!
//! Notification strategy:
//! - On Hyprland, listens on `.socket2.sock` for `configreloaded`,
//!   `monitoradded`/`monitoraddedv2`, and `monitorremoved`/`monitorremovedv2`,
//!   with a reader-local fallback poll interval (`15 s` by default) to catch
//!   runtime `hyprctl keyword` tweaks or newly plugged mice that do not emit
//!   `configreloaded`.
//! - On non-Hyprland wlroots compositors (and as output fallback on Hyprland),
//!   watches `wl_registry`, `wl_output`, and `zxdg_output_v1` on a dedicated
//!   `EventQueue` without polling.

use std::io::{self, Read, Write};
use std::ops::ControlFlow;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use omniput_backend::{
    EnvironmentReaderWaker, OsPointerSettings, PointerEnvironment, PointerEnvironmentReader,
    ScreenOutput,
};
use rustix::event::{PollFd, PollFlags, Timespec};
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};

use crate::error::WaylandError;
use crate::hyprland::{HyprlandIpcClient, is_hyprland_env_event};
use crate::wayland_util::{OutputEntry, dispatch_nonblocking};

const DEFAULT_HYPRLAND_FALLBACK_POLL: Duration = Duration::from_secs(15);
const EVENT_SOCKET_RETRY_COOLDOWN: Duration = Duration::from_secs(2);
const MAX_EVENT_LINE_BUFFER: usize = 64 * 1024;

struct WakeState {
    stopped: AtomicBool,
    tx: Mutex<UnixStream>,
}

/// Thread-safe waker for [`WaylandPointerEnvironmentReader`].
#[derive(Clone)]
pub struct WaylandEnvWaker {
    state: Arc<WakeState>,
}

impl EnvironmentReaderWaker for WaylandEnvWaker {
    fn wake(&self) {
        self.state.stopped.store(true, Ordering::Release);
        if let Ok(mut tx) = self.state.tx.lock() {
            let _ = tx.write(&[1]);
        }
    }
}

struct EnvWaylandState {
    xdg_output_manager: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    outputs: Vec<OutputEntry>,
    dirty: bool,
}

struct WaylandOutputWatcher {
    _conn: Connection,
    queue: EventQueue<EnvWaylandState>,
    state: EnvWaylandState,
}

impl WaylandOutputWatcher {
    fn connect() -> Result<Self, WaylandError> {
        let conn = Connection::connect_to_env()?;
        let mut queue: EventQueue<EnvWaylandState> = conn.new_event_queue();
        let qh = queue.handle();
        let mut state = EnvWaylandState {
            xdg_output_manager: None,
            outputs: Vec::new(),
            dirty: false,
        };
        let _registry = conn.display().get_registry(&qh, ());
        queue.roundtrip(&mut state)?;
        queue.roundtrip(&mut state)?;
        state.dirty = false;
        Ok(Self {
            _conn: conn,
            queue,
            state,
        })
    }

    fn sync_nonblocking(&mut self) -> Result<bool, WaylandError> {
        dispatch_nonblocking(&mut self.queue, &mut self.state)?;
        Ok(std::mem::take(&mut self.state.dirty))
    }

    fn screen_outputs(&self) -> Vec<ScreenOutput> {
        self.state
            .outputs
            .iter()
            .enumerate()
            .filter(|(_, o)| o.geometry.width > 0 && o.geometry.height > 0)
            .map(|(idx, o)| {
                let scale = f64::from(o.scale.max(1));
                ScreenOutput {
                    name: o.name.clone().unwrap_or_else(|| format!("output-{}", o.id)),
                    x: o.geometry.x,
                    y: o.geometry.y,
                    width: o.geometry.width,
                    height: o.geometry.height,
                    scale,
                    dpi: (scale * 96.0).round() as u32,
                    primary: idx == 0,
                }
            })
            .collect()
    }
}

impl Drop for WaylandOutputWatcher {
    fn drop(&mut self) {
        for output in &self.state.outputs {
            output.destroy_proxies();
        }
        let _ = self.queue.flush();
    }
}

/// Synchronous Wayland / Hyprland [`PointerEnvironmentReader`].
///
/// Owns its own Wayland `EventQueue` and (when running under Hyprland)
/// `.socket.sock` / `.socket2.sock` connections, keeping all blocking Hyprland
/// IPC and socket I/O strictly on the core's dedicated environment thread.
pub struct WaylandPointerEnvironmentReader {
    hypr_cmd: Option<HyprlandIpcClient>,
    hypr_event_path: Option<PathBuf>,
    hypr_event_stream: Option<UnixStream>,
    hypr_event_buf: Vec<u8>,
    last_event_connect_attempt: Option<Instant>,
    wayland: Option<WaylandOutputWatcher>,
    wake_rx: UnixStream,
    wake_state: Arc<WakeState>,
    fallback_poll_interval: Duration,
}

impl WaylandPointerEnvironmentReader {
    /// Connects to the default Wayland display and (if running on Hyprland)
    /// resolves `.socket.sock` and `.socket2.sock` from the environment.
    pub fn connect() -> Result<Self, WaylandError> {
        let wayland = WaylandOutputWatcher::connect()?;
        let hypr_cmd = HyprlandIpcClient::from_env();
        let hypr_event_path = HyprlandIpcClient::event_socket_path_from_env();
        Self::new_inner(Some(wayland), hypr_cmd, hypr_event_path)
    }

    /// Creates a reader targeting explicit Hyprland command and event Unix
    /// socket paths without connecting to a Wayland display (for testing).
    pub fn with_hyprland_sockets(
        cmd_socket: PathBuf,
        event_socket: Option<PathBuf>,
    ) -> Result<Self, WaylandError> {
        Self::new_inner(
            None,
            Some(HyprlandIpcClient::with_socket_path(cmd_socket)),
            event_socket,
        )
    }

    /// Overrides the Hyprland fallback polling interval (primarily for tests).
    #[must_use]
    pub fn with_fallback_poll_interval(mut self, interval: Duration) -> Self {
        self.fallback_poll_interval = interval;
        self
    }

    fn new_inner(
        wayland: Option<WaylandOutputWatcher>,
        hypr_cmd: Option<HyprlandIpcClient>,
        hypr_event_path: Option<PathBuf>,
    ) -> Result<Self, WaylandError> {
        let (wake_rx, wake_tx) = UnixStream::pair()?;
        wake_rx.set_nonblocking(true)?;
        wake_tx.set_nonblocking(true)?;

        let hypr_event_stream = hypr_event_path
            .as_deref()
            .and_then(|p| connect_nonblocking_unix(p).ok());

        Ok(Self {
            hypr_cmd,
            hypr_event_path,
            hypr_event_stream,
            hypr_event_buf: Vec::with_capacity(512),
            last_event_connect_attempt: Some(Instant::now()),
            wayland,
            wake_rx,
            wake_state: Arc::new(WakeState {
                stopped: AtomicBool::new(false),
                tx: Mutex::new(wake_tx),
            }),
            fallback_poll_interval: DEFAULT_HYPRLAND_FALLBACK_POLL,
        })
    }

    fn maybe_reconnect_event_socket(&mut self) {
        if self.hypr_event_stream.is_some() {
            return;
        }
        let Some(path) = &self.hypr_event_path else {
            return;
        };
        let now = Instant::now();
        if let Some(prev) = self.last_event_connect_attempt
            && now.saturating_duration_since(prev) < EVENT_SOCKET_RETRY_COOLDOWN
        {
            return;
        }
        self.last_event_connect_attempt = Some(now);
        if let Ok(stream) = connect_nonblocking_unix(path) {
            self.hypr_event_stream = Some(stream);
            self.hypr_event_buf.clear();
        }
    }

    fn drain_wake_pipe(&mut self) {
        let mut buf = [0u8; 64];
        loop {
            match self.wake_rx.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
    }

    fn read_hyprland_events(&mut self) -> bool {
        let Some(stream) = &mut self.hypr_event_stream else {
            return false;
        };
        let mut triggered = false;
        let mut eof_or_err = false;
        let mut buf = [0u8; 1024];

        loop {
            match stream.read(&mut buf) {
                Ok(0) => {
                    eof_or_err = true;
                    break;
                }
                Ok(n) => {
                    if self.hypr_event_buf.len().saturating_add(n) > MAX_EVENT_LINE_BUFFER {
                        self.hypr_event_buf.clear();
                    }
                    self.hypr_event_buf.extend_from_slice(&buf[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    eof_or_err = true;
                    break;
                }
            }
        }

        while let Some(pos) = self.hypr_event_buf.iter().position(|&b| b == b'\n') {
            let line = String::from_utf8_lossy(&self.hypr_event_buf[..pos]);
            if is_hyprland_env_event(&line) {
                triggered = true;
            }
            self.hypr_event_buf.drain(..=pos);
        }

        if eof_or_err {
            if !self.hypr_event_buf.is_empty() {
                let tail = String::from_utf8_lossy(&self.hypr_event_buf);
                if is_hyprland_env_event(&tail) {
                    triggered = true;
                }
                self.hypr_event_buf.clear();
            }
            self.hypr_event_stream = None;
        }

        triggered
    }
}

impl PointerEnvironmentReader for WaylandPointerEnvironmentReader {
    type Error = WaylandError;
    type Waker = WaylandEnvWaker;

    fn waker(&self) -> Self::Waker {
        WaylandEnvWaker {
            state: Arc::clone(&self.wake_state),
        }
    }

    fn read_environment(&mut self) -> PointerEnvironment {
        if let Some(w) = &mut self.wayland {
            let _ = w.sync_nonblocking();
        }
        let fallback_outputs = || -> Vec<ScreenOutput> {
            self.wayland
                .as_ref()
                .map_or_else(Vec::new, WaylandOutputWatcher::screen_outputs)
        };

        if let Some(client) = &self.hypr_cmd
            && let Ok(mut env) = client.read_pointer_environment()
        {
            if env.outputs.is_empty() {
                env.outputs = fallback_outputs();
            }
            return env;
        }

        PointerEnvironment {
            settings: OsPointerSettings {
                os: "wayland".to_string(),
                windows: None,
                hyprland: None,
            },
            outputs: fallback_outputs(),
        }
    }

    fn wait_for_change(&mut self) -> ControlFlow<()> {
        if self.wake_state.stopped.load(Ordering::Acquire) {
            return ControlFlow::Break(());
        }

        let deadline = self
            .hypr_cmd
            .as_ref()
            .map(|_| Instant::now() + self.fallback_poll_interval);

        loop {
            if self.wake_state.stopped.load(Ordering::Acquire) {
                return ControlFlow::Break(());
            }

            self.maybe_reconnect_event_socket();

            if let Some(w) = &mut self.wayland {
                if w.queue.dispatch_pending(&mut w.state).is_err() {
                    return ControlFlow::Break(());
                }
                let _ = w.queue.flush();
                if std::mem::take(&mut w.state.dirty) {
                    return ControlFlow::Continue(());
                }
            }

            let ts = match deadline {
                Some(dl) => {
                    let rem = dl.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return ControlFlow::Continue(());
                    }
                    Timespec::try_from(rem).ok()
                }
                None => None,
            };

            let wake_rx = &self.wake_rx;
            let hypr_stream = self.hypr_event_stream.as_ref();
            let wayland_guard = match self.wayland.as_mut() {
                Some(w) => match w.queue.prepare_read() {
                    Some(g) => Some(g),
                    None => continue,
                },
                None => None,
            };

            let wayland_fd = wayland_guard.as_ref().map(|g| g.connection_fd());
            let mut poll_fds: Vec<PollFd<'_>> = Vec::with_capacity(3);
            poll_fds.push(PollFd::new(wake_rx, PollFlags::IN));
            let hypr_idx = if let Some(stream) = hypr_stream {
                let idx = poll_fds.len();
                poll_fds.push(PollFd::new(
                    stream,
                    PollFlags::IN | PollFlags::ERR | PollFlags::HUP,
                ));
                Some(idx)
            } else {
                None
            };
            let wayland_idx = if let Some(fd) = &wayland_fd {
                let idx = poll_fds.len();
                poll_fds.push(PollFd::new(fd, PollFlags::IN | PollFlags::ERR));
                Some(idx)
            } else {
                None
            };

            let poll_res = loop {
                match rustix::event::poll(&mut poll_fds, ts.as_ref()) {
                    Ok(n) => break Ok(n),
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(err) => break Err(err),
                }
            };

            let wake_ready = !poll_fds[0].revents().is_empty();
            let hypr_ready = hypr_idx.is_some_and(|i| !poll_fds[i].revents().is_empty());
            let wayland_ready = wayland_idx.is_some_and(|i| !poll_fds[i].revents().is_empty());
            drop(poll_fds);

            match poll_res {
                Err(_) => {
                    drop(wayland_guard);
                    return ControlFlow::Break(());
                }
                Ok(0) => {
                    drop(wayland_guard);
                    return ControlFlow::Continue(());
                }
                Ok(_) => {}
            }

            let mut wayland_dirty = false;
            if let Some(guard) = wayland_guard {
                if wayland_ready {
                    match guard.read() {
                        Ok(_) => {}
                        Err(wayland_client::backend::WaylandError::Io(io_err))
                            if io_err.kind() == io::ErrorKind::WouldBlock => {}
                        Err(_) => {
                            if self.hypr_cmd.is_none() {
                                return ControlFlow::Break(());
                            }
                            self.wayland = None;
                        }
                    }
                    if let Some(w) = &mut self.wayland {
                        if w.queue.dispatch_pending(&mut w.state).is_err() {
                            if self.hypr_cmd.is_none() {
                                return ControlFlow::Break(());
                            }
                            self.wayland = None;
                        } else if std::mem::take(&mut w.state.dirty) {
                            wayland_dirty = true;
                        }
                    }
                } else {
                    drop(guard);
                }
            }

            if wake_ready {
                self.drain_wake_pipe();
                if self.wake_state.stopped.load(Ordering::Acquire) {
                    return ControlFlow::Break(());
                }
            }

            if hypr_ready && self.read_hyprland_events() {
                return ControlFlow::Continue(());
            }

            if wayland_dirty {
                return ControlFlow::Continue(());
            }
        }
    }
}

fn connect_nonblocking_unix(path: &std::path::Path) -> io::Result<UnixStream> {
    let stream = UnixStream::connect(path)?;
    stream.set_nonblocking(true)?;
    Ok(stream)
}

// ============================================================================
// Wayland protocol Dispatch implementations for EnvWaylandState
// ============================================================================

impl Dispatch<wl_registry::WlRegistry, ()> for EnvWaylandState {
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
                            output.xdg_output =
                                Some(mgr.get_xdg_output(&output.wl_output, qh, output.id));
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
                    state.dirty = true;
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(pos) = state.outputs.iter().position(|o| o.id == name) {
                    let removed = state.outputs.swap_remove(pos);
                    removed.destroy_proxies();
                    state.dirty = true;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for EnvWaylandState {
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
            state.dirty = true;
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for EnvWaylandState {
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
            state.dirty = true;
        }
    }
}

delegate_noop!(EnvWaylandState: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::thread;

    fn temp_sock(tag: &str) -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        std::env::temp_dir().join(format!(
            "omniput-env-test-{tag}-{}-{}.sock",
            std::process::id(),
            SEQ.fetch_add(1, AtomicOrdering::Relaxed)
        ))
    }

    #[test]
    fn hyprland_reader_wakes_on_relevant_socket2_events_and_shutdown() {
        let cmd_path = temp_sock("cmd");
        let evt_path = temp_sock("evt");
        let _ = std::fs::remove_file(&cmd_path);
        let _ = std::fs::remove_file(&evt_path);

        let cmd_listener = UnixListener::bind(&cmd_path).unwrap();
        let evt_listener = UnixListener::bind(&evt_path).unwrap();

        let sens = Arc::new(Mutex::new(-0.25f64));
        let sens_srv = Arc::clone(&sens);
        let stop_cmd = Arc::new(AtomicBool::new(false));
        let stop_cmd_srv = Arc::clone(&stop_cmd);
        let _ = cmd_listener.set_nonblocking(true);

        let cmd_srv = thread::spawn(move || {
            while !stop_cmd_srv.load(AtomicOrdering::Acquire) {
                match cmd_listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                        let mut buf = [0u8; 256];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = std::str::from_utf8(&buf[..n]).unwrap_or("");
                        let cur_sens = *sens_srv.lock().unwrap();
                        let reply = match req {
                            "j/getoption input:sensitivity" => format!(
                                r#"{{"option":"input:sensitivity","float":{cur_sens},"set":true}}"#
                            ),
                            "j/getoption input:accel_profile" => {
                                r#"{"option":"input:accel_profile","str":"flat","set":true}"#
                                    .to_string()
                            }
                            "j/devices" => r#"{"mice":[]}"#.to_string(),
                            "j/monitors" => {
                                r#"[{"id":0,"name":"DP-1","width":1920,"height":1080,"x":0,"y":0,"scale":1.0,"transform":0,"focused":true}]"#
                                    .to_string()
                            }
                            _ => "{}".to_string(),
                        };
                        let _ = stream.write_all(reply.as_bytes());
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let (evt_tx, evt_rx) = std::sync::mpsc::channel::<UnixStream>();
        let evt_srv = thread::spawn(move || {
            let (stream, _) = evt_listener.accept().unwrap();
            let _ = evt_tx.send(stream);
        });

        let mut reader = WaylandPointerEnvironmentReader::with_hyprland_sockets(
            cmd_path.clone(),
            Some(evt_path.clone()),
        )
        .unwrap()
        .with_fallback_poll_interval(Duration::from_secs(30));

        let mut evt_writer = evt_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        evt_srv.join().unwrap();

        let env1 = reader.read_environment();
        assert_eq!(
            env1.settings.hyprland.as_ref().unwrap().sensitivity,
            Some(-0.25)
        );

        let waker = reader.waker();

        // Update sensitivity, send irrelevant events first (must NOT wake), then `configreloaded>>`.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let reader_thread = thread::spawn(move || {
            let flow1 = reader.wait_for_change();
            assert!(flow1.is_continue());
            let env2 = reader.read_environment();
            let _ = done_tx.send(env2);
            let flow2 = reader.wait_for_change();
            assert!(flow2.is_break());
        });

        evt_writer
            .write_all(b"activewindow>>kitty,zsh\nworkspace>>2\n")
            .unwrap();
        evt_writer.flush().unwrap();
        assert!(
            done_rx.recv_timeout(Duration::from_millis(80)).is_err(),
            "unrelated socket2 events must not trigger environment re-read"
        );

        *sens.lock().unwrap() = 0.5;
        evt_writer.write_all(b"configreloaded>>\n").unwrap();
        evt_writer.flush().unwrap();

        let env2 = done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            env2.settings.hyprland.as_ref().unwrap().sensitivity,
            Some(0.5)
        );

        // Waker must unblock wait_for_change immediately for shutdown.
        waker.wake();
        reader_thread.join().unwrap();

        stop_cmd.store(true, AtomicOrdering::Release);
        cmd_srv.join().unwrap();
        let _ = std::fs::remove_file(&cmd_path);
        let _ = std::fs::remove_file(&evt_path);
    }
}
