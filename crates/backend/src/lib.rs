//! `omniput-backend`: synchronous, allocation-free capture and emit traits.
//!
//! # Threading and Ownership Model
//!
//! Per `tmtroot/architecture.tmt`, input capture and injection run synchronously
//! on **dedicated OS threads** (never inside an async runtime):
//!
//! - **Single-thread ownership (`!Send` allowed):** Neither [`CaptureBackend`]
//!   nor [`EmitBackend`] requires `Send` or `Sync`. Platform backends (e.g.,
//!   Windows `SetWindowsHookEx` message loops or Wayland `EventQueue`s) are
//!   often thread-affine and should be constructed directly inside their
//!   dedicated thread.
//! - **Hot-path rules:** Per-event callbacks inside
//!   [`CaptureSession::dispatch_raw`] and [`EmitBackend::emit`] must never
//!   allocate on the heap, wait on the network, block on locks, or log/persist
//!   which keys the user presses.
//! - **Guaranteed grab release on drop:** [`CaptureBackend::grab`] returns a
//!   [`GrabGuard`] wrapping a [`CaptureSession`] that implements
//!   [`GrabRelease`]. Dropping [`GrabGuard`] unconditionally releases the
//!   exclusive grab — on normal return, on [`GuardVerdict::TriggerHome`], on
//!   I/O error, or during panic unwinding.
//! - **Guard before stages:** [`run_guarded`] structurally enforces that every
//!   raw [`Event`] passes through [`RawGuard::inspect_raw`] before any
//!   downstream remap stage or network sender sees it. If the Guard returns
//!   [`GuardVerdict::TriggerHome`], the triggering event is not forwarded, the
//!   loop exits immediately, and the [`GrabGuard`] is dropped.
//! - **Persistent virtual devices:** [`EmitBackend`] implementations must keep
//!   virtual keyboards/pointers alive across events and provide
//!   [`EmitBackend::release_all`] for focus loss, peer timeout, or OS
//!   privilege boundaries (such as Windows UIPI).

use std::ops::ControlFlow;
use std::time::{Duration, Instant};

use omniput_proto::Event;

/// Verdict returned by [`RawGuard::inspect_raw`] on each unremapped event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardVerdict {
    /// Event is not the emergency escape; forward it downstream.
    Pass,
    /// Emergency way-home gesture detected; abort capture and release grab immediately.
    TriggerHome,
}

/// Emergency escape detector evaluated on raw input before any remap stage.
pub trait RawGuard {
    /// Inspects a raw [`Event`] prior to any remapping.
    /// Must never block, allocate, or log key presses.
    fn inspect_raw(&mut self, event: Event) -> GuardVerdict;
}

/// Release hook for an active exclusive input grab.
pub trait GrabRelease {
    /// Releases the exclusive input grab.
    ///
    /// Called automatically by [`GrabGuard::drop`]. Implementations must be
    /// idempotent and must not panic.
    fn release(&mut self);
}

/// RAII guard owning an active input grab.
///
/// Dropping this guard always calls [`GrabRelease::release`].
#[must_use = "dropping a GrabGuard immediately releases the exclusive input grab"]
pub struct GrabGuard<R: GrabRelease> {
    inner: R,
}

impl<R: GrabRelease> GrabGuard<R> {
    /// Wraps an acquired grab session in an RAII release guard.
    pub fn new(inner: R) -> Self {
        Self { inner }
    }

    /// Provides mutable access to the underlying session while keeping the
    /// drop guard active.
    pub fn session_mut(&mut self) -> &mut R {
        &mut self.inner
    }
}

impl<R: GrabRelease> Drop for GrabGuard<R> {
    fn drop(&mut self) {
        self.inner.release();
    }
}

/// Active grabbed capture session owned by a dedicated capture thread.
pub trait CaptureSession: GrabRelease {
    type Error: std::error::Error + Send + Sync + 'static;

    /// Waits up to `timeout` for OS input and synchronously passes each raw
    /// [`Event`] to `on_raw` without per-event heap allocation.
    fn dispatch_raw(
        &mut self,
        timeout: Option<Duration>,
        on_raw: &mut dyn FnMut(Event) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, Self::Error>;
}

/// Synchronous input capture backend.
pub trait CaptureBackend {
    type Error: std::error::Error + Send + Sync + 'static;
    type Session<'a>: CaptureSession<Error = Self::Error>
    where
        Self: 'a;

    /// Acquires an exclusive input grab and returns a [`GrabGuard`] that
    /// guarantees release when dropped.
    fn grab(&mut self) -> Result<GrabGuard<Self::Session<'_>>, Self::Error>;
}

/// Synchronous input injection backend owned by a dedicated emit thread.
pub trait EmitBackend {
    type Error: std::error::Error + Send + Sync + 'static;

    /// Injects a single [`Event`] synchronously without per-event allocation.
    fn emit(&mut self, event: Event) -> Result<(), Self::Error>;

    /// Releases all currently held keys and pointer buttons.
    fn release_all(&mut self) -> Result<(), Self::Error>;
}

/// Reason [`run_guarded`] exited and released the grab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    /// [`RawGuard`] detected the emergency way-home gesture.
    EmergencyHome,
    /// Downstream event handler or tick callback requested stop.
    Stopped,
}

/// Runs a synchronous capture loop with the [`RawGuard`] positioned strictly
/// before `on_event`, guaranteeing the [`GrabGuard`] is released on exit or panic.
pub fn run_guarded<B, G, F>(
    backend: &mut B,
    guard: &mut G,
    mut next_timeout: impl FnMut(Instant) -> Option<Duration>,
    mut on_tick: impl FnMut(Instant) -> ControlFlow<()>,
    mut on_event: F,
) -> Result<ExitReason, B::Error>
where
    B: CaptureBackend,
    G: RawGuard,
    F: FnMut(Event) -> ControlFlow<()>,
{
    let mut grab = backend.grab()?;

    loop {
        let now = Instant::now();
        let timeout = next_timeout(now);
        let mut exit = None;

        let flow =
            grab.session_mut()
                .dispatch_raw(timeout, &mut |raw| match guard.inspect_raw(raw) {
                    GuardVerdict::TriggerHome => {
                        exit = Some(ExitReason::EmergencyHome);
                        ControlFlow::Break(())
                    }
                    GuardVerdict::Pass => match on_event(raw) {
                        ControlFlow::Continue(()) => ControlFlow::Continue(()),
                        ControlFlow::Break(()) => {
                            exit = Some(ExitReason::Stopped);
                            ControlFlow::Break(())
                        }
                    },
                })?;

        if let Some(reason) = exit {
            return Ok(reason);
        }
        if flow.is_break() {
            return Ok(ExitReason::Stopped);
        }
        if on_tick(Instant::now()).is_break() {
            return Ok(ExitReason::Stopped);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omniput_proto::{KeyCode, KeyState};
    use std::cell::Cell;
    use std::convert::Infallible;
    use std::rc::Rc;

    struct MockBackend {
        events: Vec<Event>,
        grabbed: Rc<Cell<bool>>,
        release_count: Rc<Cell<usize>>,
    }

    struct MockSession<'a> {
        events: &'a [Event],
        cursor: usize,
        grabbed: Rc<Cell<bool>>,
        release_count: Rc<Cell<usize>>,
    }

    impl GrabRelease for MockSession<'_> {
        fn release(&mut self) {
            self.grabbed.set(false);
            self.release_count.set(self.release_count.get() + 1);
        }
    }

    impl CaptureSession for MockSession<'_> {
        type Error = Infallible;

        fn dispatch_raw(
            &mut self,
            _timeout: Option<Duration>,
            on_raw: &mut dyn FnMut(Event) -> ControlFlow<()>,
        ) -> Result<ControlFlow<()>, Self::Error> {
            while self.cursor < self.events.len() {
                let ev = self.events[self.cursor];
                self.cursor += 1;
                if on_raw(ev).is_break() {
                    return Ok(ControlFlow::Break(()));
                }
            }
            Ok(ControlFlow::Break(()))
        }
    }

    impl CaptureBackend for MockBackend {
        type Error = Infallible;
        type Session<'a>
            = MockSession<'a>
        where
            Self: 'a;

        fn grab(&mut self) -> Result<GrabGuard<Self::Session<'_>>, Self::Error> {
            self.grabbed.set(true);
            Ok(GrabGuard::new(MockSession {
                events: &self.events,
                cursor: 0,
                grabbed: Rc::clone(&self.grabbed),
                release_count: Rc::clone(&self.release_count),
            }))
        }
    }

    struct HomeOnEscGuard;
    impl RawGuard for HomeOnEscGuard {
        fn inspect_raw(&mut self, event: Event) -> GuardVerdict {
            if matches!(
                event,
                Event::Key {
                    code: KeyCode::ESC,
                    state: KeyState::Press,
                }
            ) {
                GuardVerdict::TriggerHome
            } else {
                GuardVerdict::Pass
            }
        }
    }

    #[test]
    fn raw_guard_triggers_before_downstream_and_releases_grab_on_drop() {
        let grabbed = Rc::new(Cell::new(false));
        let release_count = Rc::new(Cell::new(0));

        let mut backend = MockBackend {
            events: vec![
                Event::Key {
                    code: KeyCode::A,
                    state: KeyState::Press,
                },
                Event::Key {
                    code: KeyCode::ESC,
                    state: KeyState::Press,
                },
                Event::Key {
                    code: KeyCode::B,
                    state: KeyState::Press,
                },
            ],
            grabbed: Rc::clone(&grabbed),
            release_count: Rc::clone(&release_count),
        };

        let mut forwarded = Vec::new();
        let mut guard = HomeOnEscGuard;
        let reason = run_guarded(
            &mut backend,
            &mut guard,
            |_| None,
            |_| ControlFlow::Continue(()),
            |ev| {
                assert!(grabbed.get(), "grab must remain active during dispatch");
                forwarded.push(ev);
                ControlFlow::Continue(())
            },
        )
        .unwrap();

        assert_eq!(reason, ExitReason::EmergencyHome);
        assert!(!grabbed.get());
        assert_eq!(release_count.get(), 1);
        // Only `A` passed through; `ESC` (trigger) and `B` (after trigger) were never forwarded.
        assert_eq!(
            forwarded,
            vec![Event::Key {
                code: KeyCode::A,
                state: KeyState::Press,
            }]
        );
    }

    #[test]
    fn grab_is_released_even_if_downstream_panics() {
        let grabbed = Rc::new(Cell::new(false));
        let release_count = Rc::new(Cell::new(0));

        let mut backend = MockBackend {
            events: vec![Event::Key {
                code: KeyCode::A,
                state: KeyState::Press,
            }],
            grabbed: Rc::clone(&grabbed),
            release_count: Rc::clone(&release_count),
        };

        let mut guard = HomeOnEscGuard;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = run_guarded(
                &mut backend,
                &mut guard,
                |_| None,
                |_| ControlFlow::Continue(()),
                |_| panic!("downstream panic"),
            );
        }));

        assert!(result.is_err());
        assert!(!grabbed.get());
        assert_eq!(release_count.get(), 1);
    }
}
