//! Shared synchronous Wayland `EventQueue` polling, `wl_shm` buffer
//! creation, and post-release `wl_display::sync` ordering barrier.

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

/// Post-release Wayland ordering barrier backed by `wl_display::sync`.
///
/// On grab release, omniput sends on one Wayland connection in FIFO order:
/// `set_cursor_position_hint -> destroy lock -> destroy grab surface -> restore strips -> wl_display::sync(seq)`.
/// Strip enters arriving before the matching `wl_callback::done(seq)` belong to
/// the pre-barrier state and are ignored; once `wl_callback::done(seq)` arrives,
/// the compositor has processed the hint and restored the strips with the cursor
/// already off every strip, so the first `wl_pointer::enter` on any strip
/// triggers immediately with no time threshold or latch-until-leave.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PostReleaseBarrier {
    pending_seq: Option<u64>,
}

impl PostReleaseBarrier {
    /// Creates an inactive barrier.
    #[must_use]
    pub const fn new() -> Self {
        Self { pending_seq: None }
    }

    /// Arms the barrier for post-release `wl_display::sync` sequence `seq`.
    pub fn arm(&mut self, seq: u64) {
        self.pending_seq = Some(seq);
    }

    /// Clears any active barrier (e.g. when a new grab suppresses all strips).
    pub fn clear(&mut self) {
        self.pending_seq = None;
    }

    /// Returns `true` if strip enters should be ignored while waiting for the
    /// post-release `wl_display::sync` callback.
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.pending_seq.is_some()
    }

    /// Records completion of `wl_display::sync` sequence `seq`.
    ///
    /// Returns `true` if `seq` matched the active barrier and lifted it;
    /// stale callbacks from earlier releases are ignored.
    pub fn on_sync_done(&mut self, seq: u64) -> bool {
        if self.pending_seq == Some(seq) {
            self.pending_seq = None;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn post_release_barrier_ignores_only_until_matching_sync_done() {
        let mut barrier = PostReleaseBarrier::new();
        assert!(!barrier.is_active());

        barrier.arm(1);
        assert!(barrier.is_active());

        // Stale sync sequence does not lift the barrier.
        assert!(!barrier.on_sync_done(0));
        assert!(barrier.is_active());

        // Matching sync callback lifts the barrier immediately.
        assert!(barrier.on_sync_done(1));
        assert!(!barrier.is_active());

        // Subsequent arm/clear cycles track only the latest sequence.
        barrier.arm(2);
        barrier.arm(3);
        assert!(!barrier.on_sync_done(2));
        assert!(barrier.is_active());
        assert!(barrier.on_sync_done(3));
        assert!(!barrier.is_active());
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
