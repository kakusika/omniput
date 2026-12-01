//! Shared synchronous Wayland `EventQueue` polling, `wl_shm` buffer
//! creation, and post-release edge re-trigger avoidance state machine.

use std::io::Write;
use std::os::unix::io::AsFd;
use std::time::{Duration, Instant};

use memfd::MemfdOptions;
use omniput_backend::Edge;
use rustix::event::{PollFd, PollFlags, Timespec};
use wayland_client::protocol::{wl_buffer, wl_shm, wl_shm_pool};
use wayland_client::{Dispatch, EventQueue, QueueHandle};

use crate::error::WaylandError;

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

/// Prevents immediately re-triggering the same edge strip after [`GrabRelease::release`].
///
/// Even when we nudge the cursor inward via `zwp_locked_pointer_v1::set_cursor_position_hint`,
/// compositors are allowed to ignore the hint or leave the pointer resting on the
/// 1-pixel edge strip when the grab surface unmaps.
///
/// The guard works in two phases:
/// 1. **Post-release grace window:** active from `release()` until both the
///    post-release `wl_display::sync` completes AND `cooldown` elapses. Any
///    `wl_pointer::enter` on the guarded strip during this window is suppressed
///    and latches `latched_until_leave = true`.
/// 2. **Leave-latch:** if the compositor kept the cursor on the strip, entries
///    remain suppressed until `wl_pointer::leave` fires on that strip (confirming
///    the user moved the cursor away from the edge). If no re-entry happened
///    during the grace window (because the cursor moved away), the guard expires
///    automatically so future edge hits work without requiring a spurious leave.
#[derive(Debug, Clone, Copy)]
pub struct RetriggerGuard {
    target: Option<StripKey>,
    sync_done: bool,
    deadline: Instant,
    latched_until_leave: bool,
}

impl RetriggerGuard {
    /// Arms the guard immediately on grab release.
    #[must_use]
    pub fn arm(target: Option<StripKey>, now: Instant, cooldown: Duration, has_sync: bool) -> Self {
        Self {
            target,
            sync_done: !has_sync,
            deadline: now + cooldown,
            latched_until_leave: false,
        }
    }

    /// Marks the post-release `wl_display::sync` callback as completed.
    pub fn mark_sync_done(&mut self) {
        self.sync_done = true;
    }

    /// Returns `true` if entering `strip` at `now` should be suppressed,
    /// returning `false` when the guard has expired or does not match `strip`.
    pub fn should_suppress_enter(&mut self, strip: StripKey, now: Instant) -> bool {
        let matches = self.target.is_none_or(|t| t == strip);
        if !matches {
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
        let matches = self.target.is_none_or(|t| t == strip);
        if matches && self.latched_until_leave {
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
        let mut guard = RetriggerGuard::arm(Some(strip), t0, Duration::from_millis(250), true);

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
        let mut guard = RetriggerGuard::arm(Some(strip), t0, Duration::from_millis(250), true);
        guard.mark_sync_done();
        assert!(!guard.is_expired(t0 + Duration::from_millis(100)));
        assert!(guard.is_expired(t0 + Duration::from_millis(250)));
        assert!(!guard.should_suppress_enter(strip, t0 + Duration::from_millis(250)));
    }
}
