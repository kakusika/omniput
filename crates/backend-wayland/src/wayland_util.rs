//! Shared synchronous Wayland `EventQueue` polling, `wl_shm` buffer
//! creation, and post-release edge re-trigger avoidance state machine.

use std::io::Write;
use std::os::unix::io::AsFd;
use std::time::{Duration, Instant};

use memfd::MemfdOptions;
use omniput_backend::Edge;
use rustix::event::{PollFd, PollFlags, Timespec};
use wayland_client::protocol::{wl_buffer, wl_output, wl_shm, wl_shm_pool};
use wayland_client::{Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1;

use crate::error::WaylandError;
use crate::math::OutputGeometry;

/// Synchronously dispatches `queue` until `has_output(state)` returns `true` or
/// `timeout` elapses.
///
/// Returns `Ok(true)` if `has_output(state)` became `true`, or `Ok(false)` on
/// timeout (including `timeout == Some(Duration::ZERO)` when no events are ready).
pub fn dispatch_until<S>(
    queue: &mut EventQueue<S>,
    state: &mut S,
    timeout: Option<Duration>,
    has_output: impl Fn(&S) -> bool,
) -> Result<bool, WaylandError> {
    queue.dispatch_pending(state)?;
    if has_output(state) {
        return Ok(true);
    }

    let deadline = timeout.map(|d| Instant::now() + d);

    loop {
        queue.flush()?;

        if let Some(guard) = queue.prepare_read() {
            let remaining = match deadline {
                None => None,
                Some(dl) => {
                    let rem = dl.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        drop(guard);
                        return Ok(false);
                    }
                    Some(rem)
                }
            };

            let ts = remaining.and_then(|d| Timespec::try_from(d).ok());
            let fd = guard.connection_fd();
            let mut fds = [PollFd::new(&fd, PollFlags::IN | PollFlags::ERR)];

            let ready = loop {
                match rustix::event::poll(&mut fds, ts.as_ref()) {
                    Ok(n) => break n > 0,
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(err) => {
                        drop(guard);
                        return Err(std::io::Error::from(err).into());
                    }
                }
            };

            if !ready {
                drop(guard);
                return Ok(false);
            }

            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(io_err))
                    if io_err.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(err) => return Err(err.into()),
            }
        }

        queue.dispatch_pending(state)?;
        if has_output(state) {
            return Ok(true);
        }

        if let Some(dl) = deadline
            && Instant::now() >= dl
        {
            return Ok(false);
        }
    }
}

/// Non-blockingly drains any ready events from the Wayland socket and
/// dispatches them.
pub fn dispatch_nonblocking<S>(
    queue: &mut EventQueue<S>,
    state: &mut S,
) -> Result<(), WaylandError> {
    queue.dispatch_pending(state)?;
    queue.flush()?;

    if let Some(guard) = queue.prepare_read() {
        let zero = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let fd = guard.connection_fd();
        let mut fds = [PollFd::new(&fd, PollFlags::IN | PollFlags::ERR)];
        let ready = loop {
            match rustix::event::poll(&mut fds, Some(&zero)) {
                Ok(n) => break n > 0,
                Err(rustix::io::Errno::INTR) => continue,
                Err(err) => {
                    drop(guard);
                    return Err(std::io::Error::from(err).into());
                }
            }
        };

        if !ready {
            drop(guard);
            return Ok(());
        }

        match guard.read() {
            Ok(_) => {}
            Err(wayland_client::backend::WaylandError::Io(io_err))
                if io_err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(err) => return Err(err.into()),
        }
        queue.dispatch_pending(state)?;
    }

    Ok(())
}

/// Creates a solid-color ARGB8888 `wl_buffer` backed by an anonymous `memfd`.
///
/// The temporary `wl_shm_pool` is destroyed immediately after creating the
/// buffer; Wayland guarantees the underlying buffer remains valid until
/// `wl_buffer::destroy`.
pub fn create_solid_shm_buffer<S>(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<S>,
    width: i32,
    height: i32,
    bgra_bytes: [u8; 4],
) -> Result<wl_buffer::WlBuffer, WaylandError>
where
    S: Dispatch<wl_shm_pool::WlShmPool, ()> + Dispatch<wl_buffer::WlBuffer, ()> + 'static,
{
    let w = width.max(1);
    let h = height.max(1);
    let stride = w.saturating_mul(4);
    let byte_len = usize::try_from(stride)
        .unwrap_or(4)
        .saturating_mul(usize::try_from(h).unwrap_or(1));

    let mfd = MemfdOptions::new()
        .create("omniput-shm")
        .map_err(|err| WaylandError::Io(std::io::Error::other(err)))?;

    let mut file = mfd.as_file();
    if bgra_bytes == [0, 0, 0, 0] {
        file.set_len(byte_len as u64)?;
    } else {
        let row: Vec<u8> = bgra_bytes
            .iter()
            .copied()
            .cycle()
            .take(stride as usize)
            .collect();
        for _ in 0..h {
            file.write_all(&row)?;
        }
    }

    let pool = shm.create_pool(file.as_fd(), byte_len as i32, qh, ());
    let buffer = pool.create_buffer(0, w, h, stride, wl_shm::Format::Argb8888, qh, ());
    pool.destroy();
    Ok(buffer)
}

/// Identifies a specific edge strip surface on an output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StripKey {
    pub output_id: u32,
    pub edge: Edge,
}

/// Shared logical output geometry tracker fed by `wl_output` and
/// `zxdg_output_v1` events.
pub struct OutputEntry {
    pub id: u32,
    pub wl_output: wl_output::WlOutput,
    pub xdg_output: Option<zxdg_output_v1::ZxdgOutputV1>,
    pub name: Option<String>,
    pub wl_x: i32,
    pub wl_y: i32,
    pub wl_pos_known: bool,
    pub mode_w: i32,
    pub mode_h: i32,
    pub scale: i32,
    pub transform_swaps_axes: bool,
    pub xdg_x: Option<i32>,
    pub xdg_y: Option<i32>,
    pub xdg_w: Option<i32>,
    pub xdg_h: Option<i32>,
    pub geometry: OutputGeometry,
}

impl OutputEntry {
    /// Creates a new output entry for `id`.
    #[must_use]
    pub fn new(
        id: u32,
        wl_output: wl_output::WlOutput,
        xdg_output: Option<zxdg_output_v1::ZxdgOutputV1>,
    ) -> Self {
        Self {
            id,
            wl_output,
            xdg_output,
            name: None,
            wl_x: 0,
            wl_y: 0,
            wl_pos_known: false,
            mode_w: 0,
            mode_h: 0,
            scale: 1,
            transform_swaps_axes: false,
            xdg_x: None,
            xdg_y: None,
            xdg_w: None,
            xdg_h: None,
            geometry: OutputGeometry {
                id,
                x: 0,
                y: 0,
                width: 0,
                height: 0,
                position_known: false,
            },
        }
    }

    /// Recomputes logical `geometry` from `zxdg_output_v1` (preferred) or `wl_output`.
    pub fn recompute_geometry(&mut self) {
        let (w, h) = if let (Some(xw), Some(xh)) = (self.xdg_w, self.xdg_h) {
            (xw, xh)
        } else {
            let scale = self.scale.max(1);
            let (raw_w, raw_h) = if self.transform_swaps_axes {
                (self.mode_h, self.mode_w)
            } else {
                (self.mode_w, self.mode_h)
            };
            (raw_w / scale, raw_h / scale)
        };

        let (x, y, pos_known) = if let (Some(xx), Some(xy)) = (self.xdg_x, self.xdg_y) {
            (xx, xy, true)
        } else {
            (self.wl_x, self.wl_y, self.wl_pos_known)
        };

        self.geometry = OutputGeometry {
            id: self.id,
            x,
            y,
            width: w,
            height: h,
            position_known: pos_known,
        };
    }

    /// Applies a `wl_output::Event`, returning `true` if `geometry` changed.
    pub fn apply_wl_event(&mut self, event: wl_output::Event) -> bool {
        match event {
            wl_output::Event::Geometry {
                x, y, transform, ..
            } => {
                self.wl_x = x;
                self.wl_y = y;
                self.wl_pos_known = true;
                self.transform_swaps_axes = matches!(
                    transform,
                    WEnum::Value(
                        wl_output::Transform::_90
                            | wl_output::Transform::_270
                            | wl_output::Transform::Flipped90
                            | wl_output::Transform::Flipped270
                    )
                );
                false
            }
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } => {
                if let WEnum::Value(mode_flags) = flags
                    && mode_flags.contains(wl_output::Mode::Current)
                {
                    self.mode_w = width;
                    self.mode_h = height;
                }
                false
            }
            wl_output::Event::Scale { factor } => {
                self.scale = factor;
                false
            }
            wl_output::Event::Name { name } => {
                if self.name.is_none() {
                    self.name = Some(name);
                }
                false
            }
            wl_output::Event::Done => {
                let prev = self.geometry;
                self.recompute_geometry();
                self.geometry != prev
            }
            _ => false,
        }
    }

    /// Applies a `zxdg_output_v1::Event`, returning `true` if `geometry` changed.
    pub fn apply_xdg_event(&mut self, event: zxdg_output_v1::Event) -> bool {
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                self.xdg_x = Some(x);
                self.xdg_y = Some(y);
                false
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                self.xdg_w = Some(width);
                self.xdg_h = Some(height);
                false
            }
            zxdg_output_v1::Event::Name { name } => {
                self.name = Some(name);
                false
            }
            zxdg_output_v1::Event::Done => {
                let prev = self.geometry;
                self.recompute_geometry();
                self.geometry != prev
            }
            _ => false,
        }
    }

    /// Releases Wayland output proxies.
    pub fn destroy_proxies(&self) {
        if let Some(xdg) = &self.xdg_output {
            xdg.destroy();
        }
        if self.wl_output.version() >= 3 {
            self.wl_output.release();
        }
    }
}

/// Scope of a [`RetriggerGuard`] suppression rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardTarget {
    /// Suppress any strip.
    Any,
    /// Suppress any strip along `Edge`.
    Edge(Edge),
    /// Suppress only the specific `(output_id, edge)` strip.
    Strip(StripKey),
}

impl GuardTarget {
    fn matches(self, strip: StripKey) -> bool {
        match self {
            Self::Any => true,
            Self::Edge(edge) => strip.edge == edge,
            Self::Strip(key) => key == strip,
        }
    }
}

/// Prevents immediately re-triggering an edge strip after grab release or
/// controlled-mode entry/exit.
///
/// Even when we nudge the cursor inward via `zwp_locked_pointer_v1::set_cursor_position_hint`,
/// compositors are allowed to ignore the hint or leave the pointer resting on the
/// 1-pixel edge strip when the grab surface unmaps (or when placing the virtual
/// pointer on an edge on entry).
///
/// The guard works in two phases:
/// 1. **Grace window:** active from arming until both any post-release
///    `wl_display::sync` completes AND `cooldown` elapses. Any `wl_pointer::enter`
///    matching `target` during this window is suppressed and latches
///    `latched_until_leave = true`.
/// 2. **Leave-latch:** if the cursor rests on the strip, entries remain
///    suppressed until `wl_pointer::leave` fires on that strip (confirming
///    the cursor moved away from the edge). If no re-entry happened during the
///    grace window (because the cursor moved away), the guard expires
///    automatically so future edge hits work without requiring a spurious leave.
#[derive(Debug, Clone, Copy)]
pub struct RetriggerGuard {
    target: GuardTarget,
    sync_done: bool,
    deadline: Instant,
    latched_until_leave: bool,
}

impl RetriggerGuard {
    /// Arms the guard immediately on grab release or controlled transition.
    #[must_use]
    pub fn arm(
        target: GuardTarget,
        now: Instant,
        cooldown: Duration,
        has_sync: bool,
        latched_until_leave: bool,
    ) -> Self {
        Self {
            target,
            sync_done: !has_sync,
            deadline: now + cooldown,
            latched_until_leave,
        }
    }

    /// Marks the post-release `wl_display::sync` callback as completed.
    pub fn mark_sync_done(&mut self) {
        self.sync_done = true;
    }

    /// Returns `true` if entering `strip` at `now` should be suppressed,
    /// returning `false` when the guard has expired or does not match `strip`.
    pub fn should_suppress_enter(&mut self, strip: StripKey, now: Instant) -> bool {
        if !self.target.matches(strip) {
            return false;
        }
        if self.latched_until_leave {
            return true;
        }
        if !self.sync_done || now < self.deadline {
            self.latched_until_leave = true;
            return true;
        }
        false
    }

    /// Notifies the guard that `wl_pointer::leave` occurred on `strip`.
    pub fn on_leave(&mut self, strip: StripKey) -> bool {
        if self.target.matches(strip) && self.latched_until_leave {
            self.latched_until_leave = false;
            return true;
        }
        false
    }

    /// Returns `true` if the guard is no longer needed and can be cleared.
    #[must_use]
    pub fn is_expired(&self, now: Instant) -> bool {
        self.sync_done && !self.latched_until_leave && now >= self.deadline
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retrigger_guard_latches_immediate_reenter_until_leave() {
        let t0 = Instant::now();
        let strip = StripKey {
            output_id: 1,
            edge: Edge::Right,
        };
        let mut guard = RetriggerGuard::arm(
            GuardTarget::Strip(strip),
            t0,
            Duration::from_millis(250),
            true,
            false,
        );

        // Immediate enter before sync & cooldown is suppressed and latches.
        assert!(guard.should_suppress_enter(strip, t0 + Duration::from_millis(5)));
        guard.mark_sync_done();

        // Still suppressed even after cooldown because cursor never left the strip.
        assert!(guard.should_suppress_enter(strip, t0 + Duration::from_secs(5)));
        assert!(!guard.is_expired(t0 + Duration::from_secs(5)));

        // Leaving the strip clears the latch; subsequent intentional entry triggers.
        assert!(guard.on_leave(strip));
        assert!(guard.is_expired(t0 + Duration::from_secs(5)));
        assert!(!guard.should_suppress_enter(strip, t0 + Duration::from_secs(5)));
    }

    #[test]
    fn retrigger_guard_expires_automatically_when_cursor_nudged_away() {
        let t0 = Instant::now();
        let strip = StripKey {
            output_id: 1,
            edge: Edge::Right,
        };
        let mut guard = RetriggerGuard::arm(
            GuardTarget::Edge(Edge::Right),
            t0,
            Duration::from_millis(250),
            true,
            false,
        );
        guard.mark_sync_done();
        assert!(!guard.is_expired(t0 + Duration::from_millis(100)));
        assert!(guard.is_expired(t0 + Duration::from_millis(250)));
        assert!(!guard.should_suppress_enter(strip, t0 + Duration::from_millis(250)));

        // Non-matching edge is never suppressed.
        let other = StripKey {
            output_id: 1,
            edge: Edge::Top,
        };
        assert!(!guard.should_suppress_enter(other, t0 + Duration::from_millis(5)));
    }

    #[test]
    fn dispatch_until_returns_fatal_error_immediately_on_socket_disconnect() {
        use omniput_backend::BackendError;
        use std::os::unix::net::UnixStream;

        let (sock_a, sock_b) = UnixStream::pair().unwrap();
        let conn = wayland_client::Connection::from_socket(sock_a).unwrap();
        let mut queue: EventQueue<()> = conn.new_event_queue();
        drop(sock_b);

        let started = Instant::now();
        let err = dispatch_until(&mut queue, &mut (), Some(Duration::from_secs(5)), |_| false)
            .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "socket disconnect should return immediately without spinning or waiting for timeout"
        );
        assert!(
            err.is_fatal(),
            "Wayland socket disconnect must classify as Fatal, got: {err}"
        );
    }
}
